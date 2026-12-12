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
    cpu: u64,
    disk_read: u64,
    disk_written: u64,
    read: u64,
    written: u64,
}

impl Sample {
    pub(super) fn group(group: libc::pid_t) -> io::Result<Self> {
        platform::group(group)
    }

    pub(super) fn progressed(&self, previous: &Self) -> bool {
        // Match the PID and its start time. An exiting process must not mask
        // activity in another member, and a new member is itself activity.
        self.0.iter().any(|(id, now)| {
            previous.0.get(id).is_none_or(|before| {
                now.cpu > before.cpu
                    || now.disk_read > before.disk_read
                    || now.disk_written > before.disk_written
                    || now.read > before.read
                    || now.written > before.written
            })
        })
    }
}

impl fmt::Display for Sample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut totals = Counters::default();
        for member in self.0.values() {
            totals.cpu = totals.cpu.saturating_add(member.cpu);
            totals.disk_read = totals.disk_read.saturating_add(member.disk_read);
            totals.disk_written = totals.disk_written.saturating_add(member.disk_written);
            totals.read = totals.read.saturating_add(member.read);
            totals.written = totals.written.saturating_add(member.written);
        }
        write!(
            f,
            "{} group members, CPU {} {}, disk read {} B, disk written {} B",
            self.0.len(),
            totals.cpu,
            platform::CPU_UNIT,
            totals.disk_read,
            totals.disk_written,
        )?;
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
