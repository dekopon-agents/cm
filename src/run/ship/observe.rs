//! A hint can bring one scheduled pull read forward. Only the ordinary step
//! sees that pull, including on an early wake that still finds work pending.
use super::{Failed, Halt, Instant, Pass, forge::Hint};

pub(super) struct Schedule {
    start: Instant,
    armed: Option<Arm>,
    advanced: Option<Instant>,
}

struct Arm {
    entry: String,
    at: Instant,
    reads: u8,
}

impl Schedule {
    pub(super) fn new(start: Instant) -> Self {
        Self {
            start,
            armed: None,
            advanced: None,
        }
    }

    pub(super) fn armed(&mut self, entry: String, at: Instant) {
        self.armed = Some(Arm {
            entry,
            at,
            reads: 0,
        });
        self.advanced = None;
    }

    pub(super) fn queued(&mut self, entry: &str) -> Option<Hint> {
        let arm = self.armed.as_mut().filter(|arm| arm.entry == entry)?;
        // Even a slow forge gets the first three ordinary observations.
        arm.reads = arm.reads.saturating_add(1);
        (arm.reads == 3).then_some(Hint::Merge)
    }

    pub(super) async fn observe(
        &mut self,
        pass: &Pass<'_>,
        hint: Option<Hint>,
    ) -> Result<bool, Halt> {
        let minute = pass.minute;
        let now = pass.now();
        // An early pull replaces the one at 'due', even if its answer is stale.
        let from = self.advanced.take().map_or(now, |due| due.max(now));
        let due = from + minute;
        let quarter = minute / 4;
        if due < pass.deadline
            && let Some(hint) = hint
        {
            for part in 1..=3 {
                let at = match hint {
                    Hint::Checks
                        if pass.retry().is_none()
                            && pass.machine().is_none()
                            && pass.queue().arming().is_none() =>
                    {
                        let at = from + quarter * part;
                        if at < self.start + minute * 6 || at >= self.start + minute * 10 {
                            continue;
                        }
                        at
                    }
                    Hint::Checks => break,
                    Hint::Merge => {
                        let Some(arm) = self.armed.take() else { break };
                        let at = arm.at + minute * 3 + minute / 2;
                        if at >= due || at <= now {
                            break;
                        }
                        at
                    }
                };
                if !pass.poll.borrow().available() || at <= pass.now() {
                    break;
                }
                pass.wait_until(at).await;
                pass.check_cancelled()?;
                if pass.now() >= due {
                    break;
                }
                let result = pass
                    .poll
                    .borrow_mut()
                    .hint(&pass.forge, &pass.reviewed, hint);
                pass.check_cancelled()?;
                match result {
                    Ok(true) => {
                        self.advanced = Some(due);
                        return Ok(pass.now() < pass.deadline);
                    }
                    Ok(false) => {}
                    Err(Failed::Other(why)) => {
                        pass.poll.borrow_mut().stop(&why);
                        break;
                    }
                    Err(auth) => return Err(auth.into()),
                }
            }
        }
        pass.next_read(due).await
    }
}

impl Pass<'_> {
    pub(super) async fn next_read(&self, due: Instant) -> Result<bool, Halt> {
        let delay = self.poll.borrow_mut().delay();
        let now = self.now();
        let retry = now + delay.min(self.deadline.saturating_duration_since(now));
        let at = due.max(retry);
        // Throttling and a stale hint can both put the next read over a minute away.
        while self.now() + self.minute < at && !self.minute.is_zero() {
            if !self.wait().await {
                return Ok(false);
            }
            self.check_cancelled()?;
        }
        Ok(self.wait_until(at).await)
    }

    pub(super) async fn wait_until(&self, at: Instant) -> bool {
        let at = at.min(self.deadline);
        #[cfg(debug_assertions)]
        if let Some(clock) = &self.stepped {
            clock.set(at.max(clock.get()));
            if std::env::var("CM_TEST_SHIP_STEP").as_deref() == Ok("trace") {
                let elapsed = (self.minute * super::MINUTES)
                    .saturating_sub(self.deadline.saturating_duration_since(clock.get()));
                eprintln!("ship test clock {}", elapsed.as_secs());
            }
            return clock.get() < self.deadline;
        }
        tokio::time::sleep_until(at.into()).await;
        Instant::now() < self.deadline
    }
}
