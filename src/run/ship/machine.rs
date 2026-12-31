//! A request for a machine is recorded before any forge write. A later pass can
//! send an interrupted request, but only against the same completed attempt.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use super::Step;
use super::forge::{self, Latest};
use super::{End, Flow, Halt, Missed, Pass};
use crate::api::types::{CardView, RoleView, StateView, StateWord};
use crate::error::Error;
use crate::id::same;

const PREFIX: &str = "waiting for a machine: ";

#[derive(Deserialize, Serialize)]
pub(super) struct Request {
    head: String,
    tries: u64,
    runs: BTreeMap<String, u64>,
    checks: Vec<Check>,
}

#[derive(Deserialize, Serialize)]
struct Check {
    name: String,
    run: String,
    job: String,
    behind: Vec<String>,
}

impl Request {
    fn read(text: &str) -> Option<Self> {
        let data = text.strip_prefix(PREFIX)?;
        match crate::strict::from_slice(data.as_bytes()) {
            Ok(request) => Some(request),
            Err(error) => {
                tracing::warn!("cannot read ship's machine request: {error}");
                None
            }
        }
    }

    fn names(&self) -> String {
        self.checks
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(super) fn stale_runs(&self, checks: &[forge::Check]) -> BTreeMap<String, u64> {
        checks
            .iter()
            .filter(|c| matches!(c.bucket.as_str(), "fail" | "cancel"))
            .filter_map(|check| {
                let (run, job) = check.ids()?;
                let attempt = *self.runs.get(run)?;
                self.checks
                    .iter()
                    .any(|c| c.run == run && c.job == job)
                    .then(|| (run.to_owned(), attempt))
            })
            .collect()
    }

    pub(super) fn outstanding(&self) -> BTreeSet<&str> {
        self.checks.iter().map(|c| c.name.as_str()).collect()
    }
}

/// A ship gate's wait for a machine.
pub(crate) struct MachineWait {
    /// The names of the checks that wait.
    pub(crate) checks: String,
    /// Seconds since 1970, when its first note says.
    pub(crate) since: Option<u64>,
    tries: u64,
}

impl fmt::Display for MachineWait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = (self.since).map_or_else(|| "an unknown time".to_owned(), crate::run::stamp);
        write!(
            f,
            "waiting for a machine since {at}: {}, asked for {} times",
            self.checks, self.tries
        )
    }
}

/// A release leaves the note last. A result, a new head or a closed gate ends
/// the wait. Keep the first note's timestamp through retries and takeovers.
pub(crate) fn machine_wait(card: &CardView) -> Option<MachineWait> {
    if !same(&card.line.lane, crate::run::SHIP)
        || !matches!(card.detail.role, RoleView::AfterView(_))
        || !matches!(card.line.state, StateWord::Planned | StateWord::Working)
        || matches!(
            card.detail.standing,
            StateView::JudgedView(_) | StateView::ForcedView(_)
        )
    {
        return None;
    }
    let mut notes = card.detail.notes.iter().rev();
    let last = notes.next()?;
    let request = Request::read(&last.note)?;
    let mut since = last.at;
    for note in notes {
        let Some(earlier) = Request::read(&note.note) else {
            break;
        };
        if earlier.head != request.head {
            break;
        }
        since = note.at;
    }
    Some(MachineWait {
        checks: request.names(),
        since,
        tries: request.tries,
    })
}

impl Pass<'_> {
    pub(super) fn machine(&self) -> Option<Request> {
        Request::read(self.notes.last()?).filter(|r| r.head == self.head())
    }

    pub(super) async fn request_machine(
        &mut self,
        missed: &[Missed],
        runs: BTreeMap<String, u64>,
    ) -> Result<Flow, Halt> {
        let request = Request {
            head: self.head().to_owned(),
            tries: self.machine().map_or(1, |r| r.tries.saturating_add(1)),
            runs,
            checks: missed
                .iter()
                .map(|m| Check {
                    name: m.name.clone(),
                    run: m.run.clone(),
                    job: m.job.clone(),
                    behind: m.jobs.iter().map(|j| j.name.clone()).collect(),
                })
                .collect(),
        };
        let data = serde_json::to_string(&request)
            .map_err(|error| Error::Input(format!("cannot write machine request: {error}")))?;
        self.note(format!("{PREFIX}{data}")).await?;
        self.refusals.clear();
        for run in request.runs.keys() {
            self.send_request(run)?;
        }
        Ok(Flow::Wait)
    }

    fn send_request(&mut self, run: &str) -> Result<(), Halt> {
        if let Err(why) = self.write(|f| f.rerun(run))? {
            eprintln!("cm run: ship: the re-run of run {run} failed: {why}");
            self.refusals.insert(run.to_owned(), why);
        } else {
            self.refusals.remove(run);
        }
        Ok(())
    }

    /// The checks still name old jobs. An advanced attempt, even a completed
    /// one, must be judged by its new jobs before we can request another.
    pub(super) async fn resume(&mut self, stale: BTreeMap<String, u64>) -> Result<Flow, Halt> {
        for (run, attempt) in stale {
            let current = self.patient(Step::Run, |f| f.run(&run)).await?;
            if current.status == "completed" && current.attempt == attempt {
                self.send_request(&run)?;
            }
        }
        Ok(Flow::Wait)
    }

    /// Step 8 has ruled out a queue entry. Give the claim back without spending
    /// an attempt only if there is evidence that the newest request started.
    pub(super) fn at_deadline(&self, request: &Request) -> Result<Option<End>, Halt> {
        let mut waiting = false;
        for (run, attempt) in &request.runs {
            self.check_cancelled()?;
            let current = self.forge.run(run)?;
            if current.status != "completed" {
                waiting = true;
            } else if current.attempt <= *attempt {
                let mut why =
                    format!("two hours ran out and the re-run of run {run} never started");
                if let Some(refusal) = self.refusals.get(run) {
                    why.push_str(&format!(": {refusal}"));
                }
                return Ok(Some(End::Ask(why)));
            } else {
                self.check_cancelled()?;
                let jobs = self.forge.jobs(run)?;
                for check in request.checks.iter().filter(|c| c.run == *run) {
                    match jobs.latest(&check.name, self.summary) {
                        Latest::Passed => {}
                        Latest::Unassigned => waiting = true,
                        Latest::Other => return Ok(None),
                    }
                }
            }
        }
        Ok(waiting.then(|| {
            End::Waiting(format!(
                "waiting for a machine for {} on {}",
                request.names(),
                request.head
            ))
        }))
    }
}
