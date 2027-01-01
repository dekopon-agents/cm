//! A hint can bring starts forward. Only a timer or a worker exit moves the
//! next full pass. In particular a start just before that pass still gets its
//! ten seconds, without delaying registration or a release.

use std::time::{Duration, Instant};

use opentelemetry::trace::FutureExt;
use tokio::task::JoinSet;
use tracing::Instrument;

use super::{Interrupt, Scope, image};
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
    exit_pending: bool,
    dispatch_pending: bool,
}

impl Schedule {
    pub(super) fn new(every: Duration, minimum: Duration) -> Self {
        let now = Instant::now();
        Self {
            every,
            minimum,
            maintenance: now,
            dispatch: now,
            exit_pending: false,
            dispatch_pending: false,
        }
    }

    pub(super) fn request_dispatch(&mut self) {
        self.dispatch_pending = true;
    }

    pub(super) fn begin(&mut self, now: Instant, ended: bool, draining: bool) -> Turn {
        self.exit_pending |= ended;
        let due = now.duration_since(self.maintenance) >= self.interval();
        // An exit reaped at the boundary also belongs to this turn. If only
        // one duty can run, leave the other on its own clock.
        if due && !draining && now.duration_since(self.dispatch) < self.minimum {
            self.maintenance = now;
            self.dispatch_pending |= ended;
            self.exit_pending = false;
            return Turn::Maintenance;
        }
        self.dispatch = now;
        let requested = std::mem::take(&mut self.dispatch_pending);
        if requested && !due && !draining {
            Turn::Dispatch
        } else {
            self.maintenance = now;
            self.exit_pending = false;
            Turn::Full
        }
    }

    fn interval(&self) -> Duration {
        if self.exit_pending {
            self.minimum
        } else {
            self.every
        }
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
        mut hint: impl Future<Output = ()> + Unpin,
    ) {
        loop {
            let mut left = self.until_pass();
            if self.dispatch_pending {
                left = left.min(self.floor());
            }
            if left.is_zero() {
                return;
            }
            if self.exit_pending {
                // Both duties already know about this exit. Reap any others
                // together at the start of the turn.
                interrupt.rest(left).await;
                return;
            }
            let wake = tokio::select! {
                biased;
                wake = image::idle(interrupt, left) => wake,
                () = &mut hint, if !self.dispatch_pending && !interrupt.draining() => Wake::Hint,
            };
            match wake {
                Wake::Timer => return,
                Wake::Exit => self.exit_pending = true,
                Wake::Hint => {}
            }
            self.request_dispatch();
        }
    }
}

#[derive(Clone)]
pub(super) struct Cursor {
    lineage: String,
    after: u64,
}

impl Cursor {
    // Only ordinary pages update history. The tail after demand sees
    // intervening claims, but must not hide an opening from the idle wait.
    pub(super) async fn before_demand(
        epoch: &Id,
        scope: &Scope,
        saved: &mut Option<types::Events>,
    ) -> Option<Self> {
        // Give the standing loop's full history one normal request. Only
        // the required read after demand gets retries.
        let page = crate::run::events_page(epoch, saved.as_ref());
        let read = if matches!(scope, Scope::Standing) && saved.is_none() {
            page.await
        } else {
            tokio::time::timeout(Duration::from_secs(5), page)
                .await
                .map_err(|error| Error::Unreachable(error.to_string()))
                .and_then(|page| page)
        };
        match read {
            Ok(page) => {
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

// Keep polling the connection while the loop publishes a completed round.
// Join cancellation before the command flushes the last API spans.
pub(super) async fn listen(
    epoch: &Id,
    cursor: Option<&Cursor>,
    read: &mut JoinSet<Result<(), Error>>,
) {
    if let Some(cursor) = cursor {
        let epoch = epoch.clone();
        let cursor = cursor.clone();
        read.spawn(
            async move { cursor.wait(&epoch).await }
                .with_current_context()
                .in_current_span(),
        );
        match read.join_next().await {
            Some(Ok(Ok(()))) => return,
            Some(Ok(Err(error))) => tracing::warn!("cm run: waiting for events: {error}"),
            Some(Err(error)) => tracing::warn!("cm run: event wait stopped: {error}"),
            None => {}
        }
    }
    std::future::pending().await
}
