//! OS counters for the members of one process group.

use std::collections::BTreeMap;
use std::{fmt, io};

#[cfg_attr(target_os = "linux", path = "sample/linux.rs")]
#[cfg_attr(target_os = "macos", path = "sample/macos.rs")]
mod platform;

#[derive(Debug, Default)]
pub(super) struct Sample(BTreeMap<(libc::pid_t, u64), Counters>);

#[derive(Debug, Default)]
struct Counters {
    cpu_ns: u128,
    disk_read: u64,
    disk_written: u64,
    #[cfg(target_os = "linux")]
    read: u64,
    written: u64,
    #[cfg(target_os = "macos")]
    offsets: platform::ReadOffsets,
}

#[derive(Default)]
pub(super) struct Activity {
    pub(super) cpu_ns: u128,
    pub(super) immediate: bool,
}

impl Sample {
    pub(super) fn group(group: libc::pid_t) -> io::Result<Self> {
        platform::group(group)
    }

    pub(super) fn activity(&self, previous: &Self) -> Activity {
        // Match the PID and its start time. An exiting process must not mask
        // activity in another member, and a new member is itself activity.
        let mut activity = Activity::default();
        for (id, now) in &self.0 {
            let Some(before) = previous.0.get(id) else {
                activity.immediate = true;
                continue;
            };
            activity.immediate |= now.disk_read > before.disk_read
                || now.disk_written > before.disk_written
                || now.written > before.written;
            #[cfg(target_os = "linux")]
            {
                activity.immediate |= now.read > before.read;
            }
            #[cfg(target_os = "macos")]
            {
                activity.immediate |= now.offsets.iter().any(|(file, &offset)| {
                    offset > before.offsets.get(file).copied().unwrap_or_default()
                });
            }
            activity.cpu_ns += now.cpu_ns.saturating_sub(before.cpu_ns);
        }
        activity
    }
}

impl fmt::Display for Sample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut totals = Counters::default();
        let mut read = 0u64;
        for member in self.0.values() {
            totals.cpu_ns += member.cpu_ns;
            totals.disk_read = totals.disk_read.saturating_add(member.disk_read);
            totals.disk_written = totals.disk_written.saturating_add(member.disk_written);
            #[cfg(target_os = "linux")]
            {
                read = read.saturating_add(member.read);
            }
            #[cfg(target_os = "macos")]
            for &offset in member.offsets.values() {
                read = read.saturating_add(offset);
            }
            totals.written = totals.written.saturating_add(member.written);
        }
        write!(
            f,
            "{} group members, CPU {} ns, disk read {} B, disk written {} B",
            self.0.len(),
            totals.cpu_ns,
            totals.disk_read,
            totals.disk_written,
        )?;
        if cfg!(target_os = "linux") {
            write!(f, ", I/O read {} B, I/O written {} B", read, totals.written)?;
        } else {
            write!(
                f,
                ", read offsets {} B, logical writes {} B",
                read, totals.written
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

    #[test]
    fn a_read_or_a_new_member_is_immediate_progress() {
        let sample = |start, disk_read| {
            Sample(BTreeMap::from([(
                (1, start),
                Counters {
                    disk_read,
                    ..Counters::default()
                },
            )]))
        };
        let before = sample(1, 1);
        assert!(!before.activity(&before).immediate);
        assert!(sample(1, 2).activity(&before).immediate);
        assert!(sample(2, 0).activity(&before).immediate);
        assert!(!Sample::default().activity(&before).immediate);
    }

    #[test]
    fn cpu_activity_combines_member_deltas() {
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
        let activity = sample(7_000_000, 6_500_000).activity(&sample(750_000, 250_000));
        assert_eq!(activity.cpu_ns, 12_500_000);
        assert!(!activity.immediate);
    }
}
