//! A hint can bring starts forward. Only a timer or a worker exit moves the
//! next full pass. In particular a start just before that pass still gets its
//! ten seconds, without delaying registration or a release.

use std::time::{Duration, Instant};

use super::{Interrupt, image};
use crate::api::{self, types};
use crate::error::Error;
use crate::id::Id;
use crate::plan::{call, with};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::run) enum Turn {
    Full,
    Dispatch,
    Maintenance,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Wake {
    Timer,
    Exit,
    Hint,
}

pub(super) struct Schedule {
    every: Duration,
    minimum: Duration,
    full: Instant,
    dispatch: Instant,
    wake: Wake,
}

impl Schedule {
    pub(super) fn new(every: Duration, minimum: Duration) -> Self {
        let now = Instant::now();
        Self {
            every,
            minimum,
            full: now,
            dispatch: now,
            wake: Wake::Timer,
        }
    }

    pub(super) fn begin(&mut self, now: Instant, ended: bool, draining: bool) -> Turn {
        if ended {
            self.wake = Wake::Exit;
        }
        let due = now.duration_since(self.full) >= self.every;
        if due && now.duration_since(self.dispatch) < self.minimum && !draining {
            self.full = now;
            // This covers the maintenance due on an exit too. Dispatch
            // any pending wake just once, when the floor expires.
            if self.wake == Wake::Exit {
                self.wake = Wake::Hint;
            }
            return Turn::Maintenance;
        }
        self.dispatch = now;
        let wake = std::mem::replace(&mut self.wake, Wake::Timer);
        if wake == Wake::Hint && !due && !draining {
            Turn::Dispatch
        } else {
            self.full = now;
            Turn::Full
        }
    }

    pub(super) fn until_pass(&self) -> Duration {
        self.every.saturating_sub(self.full.elapsed())
    }

    pub(super) fn floor(&self) -> Duration {
        self.minimum.saturating_sub(self.dispatch.elapsed())
    }

    pub(super) async fn idle(
        &mut self,
        interrupt: &mut Interrupt,
        epoch: &Id,
        cursor: Option<&Cursor>,
    ) {
        if self.wake == Wake::Timer && !self.until_pass().is_zero() {
            tokio::select! {
                biased;
                wake = image::idle(interrupt, self.until_pass()) => self.wake = wake,
                () = listen(epoch, cursor), if !interrupt.draining() => self.wake = Wake::Hint,
            }
        }
        // Reap at the start of the pass too. An exit during this wait upgrades
        // a hint to a full pass, even if the hint arrived first.
        if !interrupt.draining() {
            interrupt.rest(self.floor().min(self.until_pass())).await;
        }
    }
}

pub(super) struct Cursor {
    lineage: String,
    after: u64,
}

impl Cursor {
    // Only ordinary pages update history. The tail after demand sees
    // intervening claims, but must not hide an opening from the idle wait.
    pub(super) async fn before_demand(
        epoch: &Id,
        saved: &mut Option<types::Events>,
    ) -> Option<Self> {
        match crate::run::read_events(epoch, saved).await {
            Ok(log) => Some(Self {
                lineage: log.lineage.clone(),
                after: crate::run::last_seq(log),
            }),
            Err(error) => {
                tracing::warn!("cm run: reading events before demand: {error}");
                None
            }
        }
    }

    async fn wait(&self, epoch: &Id) -> Result<(), Error> {
        let read = with(epoch, "read")?;
        loop {
            let began = tokio::time::Instant::now();
            if call!(
                read,
                wait_for_events,
                epoch.as_str(),
                self.after,
                &self.lineage
            )? {
                return Ok(());
            }
            // False also means server shutdown. Never retry faster than
            // the route's normal timeout.
            tokio::time::sleep_until(began + Duration::from_secs(50)).await;
        }
    }
}

// The idle select owns this read. Dropping it cancels the request and all
// retries. On failure leave the timer and child listener alone.
async fn listen(epoch: &Id, cursor: Option<&Cursor>) {
    if let Some(cursor) = cursor {
        match cursor.wait(epoch).await {
            Ok(()) => return,
            Err(error) => tracing::warn!("cm run: waiting for events: {error}"),
        }
    }
    std::future::pending().await
}
