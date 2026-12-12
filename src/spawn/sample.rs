//! OS counters for the members of one process group.

use std::collections::BTreeMap;
use std::time::Duration;
use std::{fmt, io};

#[cfg_attr(target_os = "linux", path = "sample/linux.rs")]
#[cfg_attr(target_os = "macos", path = "sample/macos.rs")]
mod platform;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Detail {
    Counters,
    Scheduling,
}

#[derive(Debug, Default)]
pub(super) struct Sample(BTreeMap<(libc::pid_t, u64), Counters>);

#[derive(Debug, Default)]
struct Counters {
    cpu_ns: u128,
    disk_read: u64,
    disk_written: u64,
    read: u64,
    written: u64,
    runnable: bool,
}

impl Sample {
    pub(super) fn group(group: libc::pid_t, detail: Detail) -> io::Result<Self> {
        platform::group(group, detail)
    }

    pub(super) fn progressed(&self, previous: &Self, elapsed: Duration) -> bool {
        // Match the PID and its start time. An exiting process must not mask
        // activity in another member, and a new member is itself activity.
        let mut cpu_ns = 0;
        for (id, now) in &self.0 {
            let Some(before) = previous.0.get(id) else {
                return true;
            };
            if now.runnable
                || now.disk_read > before.disk_read
                || now.disk_written > before.disk_written
                || now.read > before.read
                || now.written > before.written
            {
                return true;
            }
            cpu_ns += now.cpu_ns.saturating_sub(before.cpu_ns);
        }
        // Count work totaling at least 5% of one core over the observed
        // interval. A waiting subprocess that periodically polls can use
        // some CPU without making progress.
        const CPU_PROGRESS_PERCENT: u128 = 5;
        cpu_ns > 0 && cpu_ns * 100 >= elapsed.as_nanos() * CPU_PROGRESS_PERCENT
    }
}

impl fmt::Display for Sample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut totals = Counters::default();
        let mut runnable = 0;
        for member in self.0.values() {
            totals.cpu_ns += member.cpu_ns;
            totals.disk_read = totals.disk_read.saturating_add(member.disk_read);
            totals.disk_written = totals.disk_written.saturating_add(member.disk_written);
            totals.read = totals.read.saturating_add(member.read);
            totals.written = totals.written.saturating_add(member.written);
            runnable += usize::from(member.runnable);
        }
        write!(
            f,
            "{} group members, CPU {} ns, disk read {} B, disk written {} B",
            self.0.len(),
            totals.cpu_ns,
            totals.disk_read,
            totals.disk_written,
        )?;
        if runnable > 0 {
            write!(f, ", {runnable} runnable")?;
        }
        if cfg!(target_os = "linux") {
            write!(
                f,
                ", I/O read {} B, I/O written {} B",
                totals.read, totals.written
            )?;
        }
        Ok(())
    }
}

#[allow(unsafe_code, reason = "look up a listed PID's current group")]
fn in_group(pid: libc::pid_t, group: libc::pid_t) -> io::Result<bool> {
    // SAFETY: getpgid takes a PID and has no pointer arguments.
    let actual = unsafe { libc::getpgid(pid) };
    if actual != -1 {
        return Ok(actual == group);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(false);
    }
    Err(error)
}

fn member_read_failed(pid: libc::pid_t, group: libc::pid_t, cause: io::Error) -> io::Result<()> {
    match in_group(pid, group) {
        Ok(false) => Ok(()),
        Ok(true) => Err(cause),
        Err(check) => Err(io::Error::other(format!(
            "{cause}; could not recheck group membership: {check}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spawn::{SAMPLE_EVERY, Stall, Timing};
    use std::time::Instant;

    #[test]
    fn a_partial_interval_does_not_count_an_idle_wake_as_progress() {
        let sample = |cpu_ns| {
            Sample(BTreeMap::from([(
                (1, 0),
                Counters {
                    cpu_ns,
                    ..Counters::default()
                },
            )]))
        };
        let now = Instant::now();
        let timing = Timing {
            stall: Duration::from_secs(1),
            ceiling: Duration::from_secs(10),
            sample_every: SAMPLE_EVERY,
        };
        let mut stall = Stall::Sampling {
            idle_since: now - timing.stall,
            next_sample: now + SAMPLE_EVERY,
            last: Some((now - Duration::from_millis(5), sample(0))),
        };
        assert!(
            stall
                .sample(timing, false, || Ok(sample(8_000_000)))
                .unwrap()
                <= now
        );
    }

    #[test]
    fn cpu_progress_uses_the_groups_combined_share_of_elapsed_time() {
        let sample = |a, b| {
            Sample(BTreeMap::from([
                (
                    (1, 0),
                    Counters {
                        cpu_ns: a,
                        ..Counters::default()
                    },
                ),
                (
                    (2, 0),
                    Counters {
                        cpu_ns: b,
                        ..Counters::default()
                    },
                ),
            ]))
        };
        let previous = sample(0, 0);
        let elapsed = Duration::from_millis(250);
        assert!(!sample(6_250_000, 6_249_999).progressed(&previous, elapsed));
        assert!(sample(6_250_000, 6_250_000).progressed(&previous, elapsed));
        assert!(sample(6_250_000, 6_250_001).progressed(&previous, elapsed));
        assert!(!sample(0, 0).progressed(&previous, elapsed));
        assert!(!sample(6_250_000, 6_250_000).progressed(&previous, elapsed * 2));
    }
}
