//! A start has a turn only for the pass that selected it. A ship owns its
//! step until the call returns, even between passes or across a loop restart.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{SHIP, setup::worker_running};
use crate::error::Error;
use crate::id::same;
use crate::{setup, tokens};

/// Step the observation clock in debug replays without changing leases,
/// polling intervals or retry deadlines.
pub(crate) fn now() -> u64 {
    #[cfg(debug_assertions)]
    if let Some(clock) = std::env::var_os("CM_TEST_BLOCKED_CLOCK") {
        match setup::read::<u64>(Path::new(&clock)) {
            Ok(Some((_, at))) => return at,
            Ok(None) => {}
            Err(error) => super::logging::diagnostic!("cm: observation clock: {error}"),
        }
    }
    tokens::now()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    pub lineage: String,
    pub card: String,
    pub lane: String,
    /// Last claim, if any. Rejected launch ids do not advance this clock.
    pub generation: u64,
    pub since: u64,
}

impl Start {
    pub(crate) fn same_attempt(&self, other: &Self) -> bool {
        self.lineage == other.lineage
            && same(&self.card, &other.card)
            && same(&self.lane, &other.lane)
            && self.generation == other.generation
    }

    pub(super) fn resume(&mut self, previous: &[Self]) {
        if let Some(old) = previous.iter().find(|old| self.same_attempt(old)) {
            // Preserve spelling too. Watch remembers the whole cause.
            self.clone_from(old);
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ship {
    pub lineage: String,
    pub card: String,
    pub generation: u64,
    pub launch: String,
    pub(super) log: PathBuf,
}

impl Ship {
    fn closed(&self) -> PathBuf {
        self.log.with_extension("setup.closed")
    }

    // A card read can prove the lease ended without an event. Keep that
    // observation with the launch, shared by every loop that finds its log.
    // It says nothing about start budgets or whether to stop the worker.
    pub(super) fn retire(&self) {
        if let Err(error) = setup::write(&self.closed(), &self.lineage) {
            super::logging::diagnostic!("cm run: cannot retire ship observation: {error}");
        }
    }

    pub(super) fn current(&self) -> bool {
        match setup::read::<String>(&self.closed()) {
            Ok(Some((_, lineage))) => lineage != self.lineage,
            Ok(None) => true,
            Err(error) => {
                super::logging::diagnostic!("cm run: cannot check ship observation: {error}");
                false
            }
        }
    }

    /// The loop joins launches to open claims. Check the log again at the
    /// poll, since a killed worker can leave its last step behind.
    pub(crate) fn blocked(&self) -> Result<Option<Progress>, Error> {
        if !worker_running(&self.log, SHIP, &self.launch) || !self.current() {
            return Ok(None);
        }
        let status = self.log.with_extension("setup.json");
        Ok(setup::read(&path(&status))?.map(|(_, progress)| progress))
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Step {
    Start,
    MainTip,
    Pull,
    EarlierPull,
    Rules,
    Checks,
    Jobs,
    Run,
    Status,
    VerifyMerge,
    BlockingRun,
    Workflows,
    VerifyLanding,
    CheckVerdict,
    ShipVerdict,
}

impl Step {
    // Forge stderr can contain private details and change with every retry.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Start => "could not record an eligible start",
            Self::MainTip => "cannot read the tip of main",
            Self::Pull => "cannot read the pull request",
            Self::EarlierPull => "cannot read an earlier pull request",
            Self::Rules => "cannot read the branch rules",
            Self::Checks => "cannot read the checks",
            Self::Jobs => "cannot read the jobs",
            Self::Run => "cannot read the workflow run",
            Self::Status => "checks passed, cannot post the ship status",
            Self::VerifyMerge => "cannot verify the merge",
            Self::BlockingRun => "cannot read active workflows on main",
            Self::Workflows => "cannot read workflows on the landing",
            Self::VerifyLanding => "cannot confirm the landing on main",
            Self::CheckVerdict => "checks passed, awaiting the verdict receipt",
            Self::ShipVerdict => "landing verified, awaiting the verdict receipt",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Progress {
    pub step: Step,
    pub expected_head: String,
    pub since: u64,
}

fn path(status: &Path) -> PathBuf {
    status.with_extension("step")
}

/// A retry loop or verdict delivery owns the observation. Dropping its
/// future on cancellation also retires the step.
pub(super) struct Active(PathBuf);

impl Active {
    pub(super) fn begin(status: Option<&Path>, head: &str, step: Step) -> Option<Self> {
        let status = status?;
        let progress = Progress {
            step,
            expected_head: head.to_owned(),
            since: now(),
        };
        if let Err(error) = setup::write(&path(status), &progress) {
            super::logging::diagnostic!("cm run: cannot record ship step: {error}");
            return None;
        }
        Some(Self(status.to_owned()))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        clear(&self.0);
    }
}

pub(super) fn clear(status: &Path) {
    let path = path(status);
    if let Err(error) = std::fs::remove_file(&path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        super::logging::diagnostic!("cm run: cannot clear {}: {error}", path.display());
    }
}
