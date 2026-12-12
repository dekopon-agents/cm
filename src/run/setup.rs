//! Consecutive setup outcomes belong to each lane, across passes of this loop.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use tokio::process::Child;

use crate::setup::{self, Outcome};

const HOLD: u32 = 3;
const ALERT: u32 = 10;
const MAX_WAIT: Duration = Duration::from_secs(10 * 60);

pub(super) enum Launch {
    Worker { child: Child, status: PathBuf },
    Finished { at: SystemTime, outcome: Outcome },
}

impl Launch {
    fn poll(self) -> Poll {
        match self {
            Self::Finished { at, outcome } => Poll::Outcome(at, outcome),
            Self::Worker { mut child, status } => {
                // Check for exit first so an outcome published just before exit
                // can still be read. Exiting before setup leaves no observation.
                let exited = match child.try_wait() {
                    Ok(exit) => exit.is_some(),
                    Err(error) => {
                        eprintln!(
                            "cm run: {}: cannot check cm work: {error}",
                            status.display()
                        );
                        true
                    }
                };
                match setup::read(&status) {
                    Ok(Some((at, outcome))) => Poll::Outcome(at, outcome),
                    Ok(None) if !exited => Poll::Pending(Self::Worker { child, status }),
                    Ok(None) => Poll::Done,
                    Err(error) => {
                        eprintln!("cm run: cannot read worktree setup: {error}");
                        Poll::Done
                    }
                }
            }
        }
    }
}

enum Poll {
    Pending(Launch),
    Done,
    Outcome(SystemTime, Outcome),
}

#[derive(Default)]
pub(super) struct Lanes {
    waiting: Vec<(String, Launch)>,
    failing: BTreeMap<String, Streak>,
}

struct Streak {
    count: u32,
    reason: String,
    retry_at: Instant,
}

impl Streak {
    fn wait(count: u32, every: Duration) -> Duration {
        if count < HOLD {
            return Duration::ZERO;
        }
        let passes = 1 << (count - HOLD).min(10);
        every.saturating_mul(passes).min(MAX_WAIT)
    }
}

pub(super) enum Starts {
    Open,
    Hold,
    Retry,
}

impl Lanes {
    pub(super) fn launched(&mut self, lane: &str, launch: Launch) {
        self.waiting.push((lane.to_owned(), launch));
    }

    pub(super) fn begin(&mut self, now: Instant, every: Duration) {
        let mut finished = Vec::new();
        for (lane, launch) in std::mem::take(&mut self.waiting) {
            match launch.poll() {
                Poll::Pending(launch) => self.waiting.push((lane, launch)),
                Poll::Done => {}
                Poll::Outcome(at, outcome) => finished.push((at, lane, outcome)),
            }
        }
        finished.sort_by_key(|(at, ..)| *at);
        for (_, lane, outcome) in finished {
            if let Some(alert) = self.observe(lane, now, every, outcome) {
                eprintln!("{alert}");
            }
        }
        for (lane, streak) in self.failing.iter().filter(|(_, s)| s.count >= HOLD) {
            eprintln!(
                "cm run: hold: {lane}: setup failing ({} in a row): {}",
                streak.count, streak.reason
            );
        }
    }

    fn observe(
        &mut self,
        lane: String,
        now: Instant,
        every: Duration,
        outcome: Outcome,
    ) -> Option<String> {
        match outcome {
            Outcome::Ready => {
                self.failing.remove(&lane);
                None
            }
            Outcome::Failed { reason, .. } => {
                let count = self
                    .failing
                    .get(&lane)
                    .map_or(1, |s| s.count.saturating_add(1));
                let alert = (count == ALERT).then(|| {
                    format!("cm run: {lane}: {ALERT} consecutive worktree setup failures: {reason}")
                });
                self.failing.insert(
                    lane,
                    Streak {
                        count,
                        reason,
                        retry_at: now + Streak::wait(count, every),
                    },
                );
                alert
            }
        }
    }

    pub(super) fn starts(&self, lane: &str, now: Instant) -> Starts {
        match self.failing.get(lane) {
            Some(streak) if streak.count >= HOLD => {
                if now < streak.retry_at || self.waiting.iter().any(|(name, _)| name == lane) {
                    Starts::Hold
                } else {
                    Starts::Retry
                }
            }
            _ => Starts::Open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::Stage;

    fn fail(reason: &str) -> Outcome {
        Outcome::Failed {
            stage: Stage::AfterClaim,
            reason: reason.to_owned(),
        }
    }

    #[test]
    fn a_setup_streak_backs_off_at_three_and_notifies_once_at_ten() {
        let mut lanes = Lanes::default();
        let every = Duration::from_secs(60);
        let mut now = Instant::now();
        let waits = [0, 0, 60, 120, 240, 480, 600, 600, 600, 600, 600];
        for (index, seconds) in waits.into_iter().enumerate() {
            let reason = format!("failure {}", index + 1);
            let alert = lanes.observe("build".to_owned(), now, every, fail(&reason));
            assert_eq!(
                alert.as_deref(),
                (index + 1 == 10)
                    .then_some("cm run: build: 10 consecutive worktree setup failures: failure 10")
            );
            assert!(matches!(lanes.starts("review", now), Starts::Open));
            if seconds == 0 {
                assert!(matches!(lanes.starts("build", now), Starts::Open));
            } else {
                let retry_at = now + Duration::from_secs(seconds);
                for pass in (0..seconds).step_by(60) {
                    assert!(matches!(
                        lanes.starts("build", now + Duration::from_secs(pass)),
                        Starts::Hold
                    ));
                }
                assert!(matches!(lanes.starts("build", retry_at), Starts::Retry));
                now = retry_at;
            }
        }
        lanes.observe("build".to_owned(), now, every, Outcome::Ready);
        assert!(matches!(lanes.starts("build", now), Starts::Open));
        lanes.observe("build".to_owned(), now, every, fail("new failure"));
        assert!(matches!(lanes.starts("build", now), Starts::Open));
    }

    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "simulate a worker exiting before setup"
    )]
    async fn a_worker_that_exits_without_setup_leaves_the_retry_eligible() {
        let mut lanes = Lanes::default();
        let every = Duration::from_secs(1);
        let began = Instant::now();
        for _ in 0..3 {
            lanes.observe("build".to_owned(), began, every, fail("clone failed"));
        }
        let dir = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "kill -9 $$"])
            .spawn()
            .unwrap();
        assert!(!child.wait().await.unwrap().success());
        let retry = began + every;
        lanes.launched(
            "build",
            Launch::Worker {
                child,
                status: dir.path().join("unwritten"),
            },
        );
        assert!(matches!(lanes.starts("build", retry), Starts::Hold));
        lanes.begin(retry, every);
        assert!(matches!(lanes.starts("build", retry), Starts::Retry));
    }
}
