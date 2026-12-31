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
    maintenance: Instant,
    dispatch: Instant,
    exit: bool,
    requested: bool,
}

impl Schedule {
    pub(super) fn new(every: Duration, minimum: Duration) -> Self {
        let now = Instant::now();
        Self {
            every,
            minimum,
            maintenance: now,
            dispatch: now,
            exit: false,
            requested: false,
        }
    }

    pub(super) fn request_dispatch(&mut self) {
        self.requested = true;
    }

    pub(super) fn begin(&mut self, now: Instant, ended: bool, draining: bool) -> Turn {
        self.exit |= ended;
        let due = now.duration_since(self.maintenance) >= self.interval();
        // An exit reaped at the boundary also belongs to this turn. If only
        // one duty can run, leave the other on its own clock.
        if due && !draining && now.duration_since(self.dispatch) < self.minimum {
            self.maintenance = now;
            self.requested |= ended;
            self.exit = false;
            return Turn::Maintenance;
        }
        self.dispatch = now;
        let requested = std::mem::take(&mut self.requested);
        if requested && !due && !draining {
            Turn::Dispatch
        } else {
            self.maintenance = now;
            self.exit = false;
            Turn::Full
        }
    }

    fn interval(&self) -> Duration {
        if self.exit { self.minimum } else { self.every }
    }

    pub(super) fn until_pass(&self) -> Duration {
        self.interval().saturating_sub(self.maintenance.elapsed())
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
        loop {
            let mut left = self.until_pass();
            if self.requested {
                left = left.min(self.floor());
            }
            if left.is_zero() {
                return;
            }
            if self.exit {
                // Both duties already know about this exit. Reap any others
                // together at the start of the turn.
                interrupt.rest(left).await;
                return;
            }
            let wake = tokio::select! {
                biased;
                wake = image::idle(interrupt, left) => wake,
                () = listen(epoch, cursor), if !self.requested && !interrupt.draining() => Wake::Hint,
            };
            match wake {
                Wake::Timer => return,
                Wake::Exit => self.exit = true,
                Wake::Hint => {}
            }
            self.request_dispatch();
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
        // This optional read must not spend the retry budget of a start.
        let page = crate::run::events_page(epoch, saved.as_ref());
        match tokio::time::timeout(Duration::from_secs(5), page).await {
            Ok(Ok(page)) => {
                let log = crate::run::append_events(saved, page);
                Some(Self {
                    lineage: log.lineage.clone(),
                    after: crate::run::last_seq(log),
                })
            }
            Err(error) => {
                tracing::warn!("cm run: reading events before demand: {error}");
                None
            }
            Ok(Err(error)) => {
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
