//! A worker that dies leaves processes running, and one that dies or loses the API leaves its
//! claim open. The next pass ends the processes and closes the claim.

use std::time::Duration;

use tracing::Instrument;

use super::{Config, History, Pass, SHIP, adjudicate, history};
use crate::error::Error;
use crate::file_lock::FileLock;
use crate::id::{Id, same};
use crate::run::setup::{LogLock, log_path};
use crate::setup;
use crate::spawn::leftovers;
use crate::work::Held;
use crate::work::ended::{self, Closed};

impl Pass<'_> {
    /// A dead worker's watcher ends only its harness's group. This ends the rest, whatever
    /// became of its claim.
    pub(in crate::run) fn end_leftovers(&self) {
        let launches = leftovers::launches().unwrap_or_else(|error| {
            tracing::info!("cm run: cannot look for what ended agents left running: {error}");
            Default::default()
        });
        for (launch, runs) in launches {
            match self.ended(&launch) {
                Ok(Some((card, _locks))) => {
                    for (mark, dir) in runs {
                        let left = leftovers::end_run(mark, dir);
                        if left.any() {
                            tracing::info!(
                                card, %launch,
                                "cm run: launch {launch}, card {card}: {left}"
                            );
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::info!(
                    %launch,
                    "cm run: cannot tell whether the agent for launch {launch} has ended: {error}"
                ),
            }
        }
    }

    /// The card of a launch whose worker has ended here, and its logs' locks, which keep other
    /// loops off it. A launch with no log here may still run on another machine.
    fn ended(&self, launch: &str) -> Result<Option<(String, Vec<FileLock>)>, Error> {
        if let Some((lane, id)) = self.history.started(launch) {
            let locks = self.history.lock_logs(lane, id, LogLock::Exclusive)?;
            let card = self.history.target(&launch.to_ascii_lowercase());
            return Ok((!locks.is_empty())
                .then(|| (card.unwrap_or_else(|| "not recorded".to_owned()), locks)));
        }
        let Ok(config) = self.config else {
            return Ok(None);
        };
        let ended = adjudicate::ended(&config.folders, launch)?;
        Ok(ended.map(|(card, lock)| (card, vec![lock])))
    }

    pub(super) async fn close_ended(&mut self, epoch: &Id, claims: &history::History) {
        for (lane, launch, card) in self.history.claimed_starts(claims) {
            let Some(key) = claims.working(launch.as_str()) else {
                continue;
            };
            if self.settled.contains(launch.as_str()) {
                continue;
            }
            if self.interrupt.wait(Duration::ZERO).await {
                return;
            }
            let closed = close(
                self.history,
                self.config,
                epoch,
                (lane, launch, key),
                self.settled,
            )
            .instrument(tracing::info_span!("ended", lane, card, %launch))
            .await;
            match closed {
                Ok(None) => {}
                Ok(Some(Closed::Sent(route))) => tracing::info!(
                    lane, card, %launch,
                    "cm run: sent the {route} an agent for {card} saved before it ended"
                ),
                Ok(Some(Closed::Released(reason))) => {
                    tracing::info!(lane, card, %launch, "cm run: released {card}: {reason}")
                }
                Err(error) => {
                    tracing::info!(
                        lane, card, %launch,
                        "cm run: cannot close the claim an ended agent left on {card}: {error}"
                    );
                    // A silent API must not hold up starts once for each worker.
                    if error.retried() {
                        return;
                    }
                }
            }
        }
    }
}

/// Closes the start's claim if its worker has ended here and the claim is still open. Loops with
/// settings in different folders find each other's logs, and only the one whose folder has the
/// worker's knows where to look for a report it saved. The others leave the claim to that one.
async fn close(
    history: &History,
    config: Result<&Config, &Error>,
    epoch: &Id,
    (lane, launch, key): (&str, &Id, &history::Claim),
    settled: &mut history::Settled,
) -> Result<Option<Closed>, Error> {
    // Held until the API answers, so no other loop here closes the same claim.
    let locks = history.lock_logs(lane, launch, LogLock::Exclusive)?;
    if locks.is_empty() {
        return Ok(None);
    }
    // The worker may have reported since the events were read, and they give no claim id.
    let history::Standing::Open(open, _) = settled.check(epoch, launch.as_str(), key).await? else {
        return Ok(None);
    };
    let claim = open
        .claim
        .ok_or_else(|| Error::Input("the API did not give the claim's id".to_owned()))?;
    let files = if same(lane, SHIP) {
        None
    } else {
        // Without the folder there may be a report nobody has looked for.
        let config = config.map_err(|error| Error::Input(error.to_string()))?;
        let logs = config.folders.logs(lane);
        let log = log_path(&logs, launch);
        if !log.try_exists().map_err(|error| Error::io(&log, error))? {
            tracing::debug!(
                "cm run: another loop started this agent: no {}",
                log.display()
            );
            return Ok(None);
        }
        Some(ended::Files {
            dir: config.folders.worktrees(lane).join(launch.as_str()),
            refusal: setup::refusal(&setup::path(&logs, launch)),
        })
    };
    let held = Held::Bare {
        epoch: epoch.clone(),
        lane: lane.parse().map_err(Error::Input)?,
        claim,
        launch: Some(launch.clone()),
        card_kind: None,
    };
    ended::close(&held, files).await.map(Some)
}
