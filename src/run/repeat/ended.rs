//! A worker that dies or loses the API leaves its claim open. Close it on the next pass.

use std::time::Duration;

use tracing::Instrument;

use super::{Config, History, Lane, Pass, SHIP, history};
use crate::api::types::StateView;
use crate::error::Error;
use crate::id::{Id, same};
use crate::spawn::leftovers;
use crate::work::Held;
use crate::work::ended::{self, Closed};

impl Pass<'_> {
    pub(super) async fn close_ended(
        &mut self,
        epoch: &Id,
        lineage: &str,
        claims: &history::History,
    ) {
        for (lane, launch, card) in self.history.claimed_starts(claims) {
            let Some((_, generation)) = claims.working(launch.as_str()) else {
                continue;
            };
            if self.interrupt.wait(Duration::ZERO).await {
                return;
            }
            let start = (lane, launch, card);
            let closed = close(
                self.history,
                self.config,
                (epoch, lineage),
                start,
                *generation,
            )
            .instrument(tracing::info_span!("ended", lane, card, %launch))
            .await;
            match closed {
                Ok(None) => {}
                Ok(Some(Closed::Sent(route))) => tracing::info!(
                    lane, card, %launch,
                    "cm run: sent the {route} a worker for {card} saved before it ended"
                ),
                Ok(Some(Closed::Released(reason))) => {
                    tracing::info!(lane, card, %launch, "cm run: released {card}: {reason}")
                }
                Err(error) => {
                    tracing::info!(
                        lane, card, %launch,
                        "cm run: cannot close the claim an ended worker left on {card}: {error}"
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

/// Closes the start's claim if its worker has ended here and the claim is still open.
async fn close(
    history: &History,
    config: Result<&Config, &Error>,
    (epoch, lineage): (&Id, &str),
    (lane, launch, card): (&str, &Id, &str),
    generation: u64,
) -> Result<Option<Closed>, Error> {
    // Held until the API answers, so no other loop here closes the same claim.
    let locks = history.lock_logs(lane, launch)?;
    if locks.is_empty() {
        return Ok(None);
    }
    // Its watcher ends only its harness's group.
    let left = leftovers::end_launch(launch.as_str());
    if left.any() {
        tracing::info!(lane, card, %launch, "cm run: launch {launch}, card {card}: {left}");
    }
    // The worker may have reported since the events were read, and they give no claim id.
    let view = history::standing(epoch, card).await?;
    let StateView::ClaimView(open) = view.detail.standing else {
        return Ok(None);
    };
    if view.lineage != lineage
        || open.generation != generation
        || !same(&open.launch, launch.as_str())
    {
        return Ok(None);
    }
    let claim = open
        .claim
        .ok_or_else(|| Error::Input("the API did not give the claim's id".to_owned()))?;
    let dir = if same(lane, SHIP) {
        None
    } else {
        // Without the folder there may be a report nobody has looked for.
        let root = config
            .map_err(|error| Error::Input(error.to_string()))?
            .runner
            .lane(lane)
            .and_then(Lane::worktrees)
            .ok_or_else(|| Error::Input(format!("no worktrees in settings for {lane}")))?;
        Some(root.join(launch.as_str()))
    };
    let held = Held::Bare {
        epoch: epoch.clone(),
        lane: lane.parse().map_err(Error::Input)?,
        claim,
        launch: Some(launch.clone()),
        card_kind: None,
    };
    ended::close(&held, dir.as_deref()).await.map(Some)
}
