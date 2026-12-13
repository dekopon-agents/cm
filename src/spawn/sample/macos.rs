use std::io;

use super::{Counters, Sample, in_group, member_read_failed};

const MAX_ENTRIES: usize = 16_384;

// Both libproc lists return a byte count and can silently truncate. Grow
// only a full buffer, and count an inconclusive sample as a failed read.
#[allow(unsafe_code, reason = "disambiguate libproc's zero return using errno")]
fn list<T: Copy>(
    name: &str,
    empty: T,
    mut read: impl FnMut(*mut libc::c_void, libc::c_int) -> libc::c_int,
) -> io::Result<Vec<T>> {
    let mut entries = vec![empty; 32];
    loop {
        let capacity = size_of_val(entries.as_slice()) as libc::c_int;
        // SAFETY: errno belongs to this thread. libproc returns zero for
        // both an empty list and a failed read.
        let bytes = unsafe {
            let errno = libc::__error();
            *errno = 0;
            let bytes = read(entries.as_mut_ptr().cast(), capacity);
            if bytes < 0 || (bytes == 0 && *errno != 0) {
                return Err(io::Error::last_os_error());
            }
            bytes
        };
        if bytes > capacity || !(bytes as usize).is_multiple_of(size_of::<T>()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid libproc {name} list size: {bytes}"),
            ));
        }
        if bytes < capacity {
            entries.truncate(bytes as usize / size_of::<T>());
            return Ok(entries);
        }
        if entries.len() == MAX_ENTRIES {
            return Err(io::Error::other(format!(
                "libproc {name} list filled the sample buffer"
            )));
        }
        entries.resize(entries.len() * 2, empty);
    }
}

#[allow(unsafe_code, reason = "read process group membership using libproc")]
pub(super) fn group(group: libc::pid_t) -> io::Result<Sample> {
    const PROC_PGRP_ONLY: u32 = 2;
    let pids = list("group PID", 0 as libc::pid_t, |buffer, size| {
        // SAFETY: list provides size bytes of writable pid_t storage.
        unsafe { libc::proc_listpids(PROC_PGRP_ONLY, group as u32, buffer, size) }
    })?;
    let mut sample = Sample::default();
    if pids.is_empty() {
        return Ok(sample);
    }
    let timebase = timebase()?;
    for pid in pids {
        if pid <= 0 {
            continue;
        }
        match member(pid, timebase) {
            Ok((start, counters)) if in_group(pid, group)? => {
                sample.0.insert((pid, start), counters);
            }
            Ok(_) => {}
            Err(cause) => member_read_failed(pid, group, cause)?,
        }
    }
    Ok(sample)
}

#[allow(unsafe_code, reason = "read one process's usage using libproc")]
fn member(pid: libc::pid_t, (numer, denom): (u128, u128)) -> io::Result<(u64, Counters)> {
    // SAFETY: The usage struct is plain C data. The flavor tells libproc
    // to write the v4 layout into this correctly sized, aligned storage.
    let mut usage: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    if unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut usage).cast()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: PROC_PIDTASKINFO fills this plain C record. Check the
    // returned length before using the counters.
    let mut task: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
    let bytes =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut task).cast(), size) };
    if bytes <= 0 {
        return Err(io::Error::last_os_error());
    }
    if bytes != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid libproc task info size",
        ));
    }
    let cpu_ticks = u128::from(usage.ri_user_time) + u128::from(usage.ri_system_time);
    Ok((
        usage.ri_proc_start_abstime,
        Counters {
            cpu_ns: cpu_ticks * numer / denom,
            disk_read: usage.ri_diskio_bytesread,
            disk_written: usage.ri_diskio_byteswritten,
            // A pack file grows in the page cache before it reaches disk.
            written: usage.ri_logical_writes,
            reads: Reads {
                offsets: read_offsets(pid)?,
                calls: task.pti_syscalls_unix as u32,
                switches: task.pti_csw as u32,
                system_ns: u128::from(task.pti_total_system) * numer / denom,
            },
        },
    ))
}

type ReadOffsets = std::collections::BTreeMap<(i32, u32, u64), u64>;

#[derive(Debug, Default)]
pub(super) struct Reads {
    pub(super) offsets: ReadOffsets,
    calls: u32,
    switches: u32,
    system_ns: u128,
}

impl Reads {
    pub(super) fn changed_since(&self, before: &Self) -> bool {
        // Readers can seek backwards. Compare each descriptor separately so
        // closing or rewinding one cannot cancel another reader's progress.
        if self
            .offsets
            .iter()
            .any(|(file, &offset)| offset != before.offsets.get(file).copied().unwrap_or_default())
        {
            return true;
        }

        // Darwin has no logical read counter. An entire cached open/read/close
        // can fall between samples. Estimate such bursts only after allowing
        // one wait per context switch. Cheap calls (e.g. polling the CPU
        // clock) can otherwise renew the window forever below 5% CPU.
        // The cost threshold is a heuristic: expensive non-file calls can
        // look like reads and very cheap reads can go unnoticed.
        const OPEN_READ_CLOSE: u32 = 3;
        const MIN_KERNEL_NS_PER_CALL: u128 = 3_000;
        let calls = self.calls.wrapping_sub(before.calls);
        let switches = self.switches.wrapping_sub(before.switches);
        calls.saturating_sub(switches) >= OPEN_READ_CLOSE
            && self.system_ns.saturating_sub(before.system_ns)
                >= u128::from(calls) * MIN_KERNEL_NS_PER_CALL
    }
}

// sys/proc_info.h's vnode_fdinfo: proc_fileinfo followed by vnode_info.
// libc exposes the latter, but not the enclosing record.
#[repr(C)]
struct VnodeFdInfo {
    openflags: u32,
    status: u32,
    offset: libc::off_t,
    kind: i32,
    guardflags: u32,
    vnode: libc::vnode_info,
}

#[allow(unsafe_code, reason = "sample open file positions with libproc")]
fn read_offsets(pid: libc::pid_t) -> io::Result<ReadOffsets> {
    let empty = libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    };
    let fds = list("descriptor", empty, |buffer, size| {
        // SAFETY: list provides size bytes of writable proc_fdinfo storage.
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buffer, size) }
    })?;
    let mut offsets = ReadOffsets::new();
    for fd in fds {
        if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
            continue;
        }
        const PROC_PIDFDVNODEINFO: i32 = 1;
        const FREAD: u32 = 1;
        let mut info = std::mem::MaybeUninit::<VnodeFdInfo>::uninit();
        let size = size_of::<VnodeFdInfo>() as libc::c_int;
        // SAFETY: the flavor matches the writable buffer's layout and size.
        let bytes = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDVNODEINFO,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if bytes <= 0 {
            let cause = io::Error::last_os_error();
            // The descriptor may have closed or been reused as a non-vnode.
            if matches!(cause.raw_os_error(), Some(libc::EBADF | libc::ENOTSUP)) {
                continue;
            }
            return Err(cause);
        }
        if bytes != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid libproc vnode record size",
            ));
        }
        // SAFETY: libproc returned the full record.
        let info = unsafe { info.assume_init() };
        let stat = info.vnode.vi_stat;
        if info.openflags & FREAD != 0
            && stat.vst_mode & libc::S_IFMT == libc::S_IFREG
            && info.offset >= 0
        {
            offsets.insert((fd.proc_fd, stat.vst_dev, stat.vst_ino), info.offset as u64);
        }
    }
    Ok(offsets)
}

#[allow(
    unsafe_code,
    deprecated,
    reason = "use the existing libc binding to the Mach timebase API"
)]
fn timebase() -> io::Result<(u128, u128)> {
    let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: info is writable storage for the result.
    let status = unsafe { libc::mach_timebase_info(&raw mut info) };
    if status != 0 || info.numer == 0 || info.denom == 0 {
        return Err(io::Error::other(format!(
            "could not read Mach timebase (status {status})"
        )));
    }
    Ok((u128::from(info.numer), u128::from(info.denom)))
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    use super::*;

    #[test]
    fn a_read_position_can_move_back_to_zero() {
        let mut reads = Reads::default();
        let file = (3, 1, 10);
        reads.offsets.insert(file, 0);
        assert!(!reads.changed_since(&Reads::default()));
        let mut previous = Reads::default();
        previous.offsets.insert(file, 8192);
        assert!(reads.changed_since(&previous));
        assert!(!previous.changed_since(&previous));
        assert!(!Reads::default().changed_since(&previous));
    }

    #[test]
    fn a_cached_read_estimate_excludes_waits_and_cheap_calls() {
        let before = Reads {
            calls: u32::MAX - 1,
            switches: u32::MAX,
            system_ns: 100,
            ..Reads::default()
        };
        let burst = |calls, switches, ns| {
            Reads {
                calls: before.calls.wrapping_add(calls),
                switches: before.switches.wrapping_add(switches),
                system_ns: before.system_ns + ns,
                ..Reads::default()
            }
            .changed_since(&before)
        };
        assert!(!burst(0, 0, 0));
        assert!(!burst(4, 4, 100_000));
        assert!(!burst(3, 1, 100_000));
        assert!(!burst(4, 1, 11_999));
        assert!(burst(4, 1, 12_000));
        assert!(burst(4, 1, 12_001));
    }

    #[test]
    fn libproc_lists_retry_full_buffers_and_reject_truncation() {
        let read = |count: usize| {
            let bytes = (count * size_of::<i32>()) as i32;
            list("fixture", 0i32, |_, size| bytes.min(size))
        };
        for count in [0, 32, MAX_ENTRIES - 1] {
            assert_eq!(read(count).unwrap().len(), count);
        }
        for count in [MAX_ENTRIES, MAX_ENTRIES + 1] {
            assert!(read(count).unwrap_err().to_string().contains("filled"));
        }
        assert!(list("fixture", 0i32, |_, _| 1).is_err());
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "seed stale errno before a successful empty list"
    )]
    fn pid_listing_distinguishes_an_empty_list_from_a_failed_read() {
        const TEST: &str = "spawn::sample::platform::tests::pid_listing_distinguishes_an_empty_list_from_a_failed_read";
        const DENIED: &str = "CM_TEST_DENIED_LISTPIDS";
        if std::env::var_os(DENIED).is_some() {
            let error = group(std::process::id() as libc::pid_t).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EPERM));
            return;
        }

        // SAFETY: __error points to this thread's writable errno.
        unsafe { *libc::__error() = libc::ENOMEM };
        assert!(group(-1).unwrap().0.is_empty());

        let out = Command::new("/usr/bin/sandbox-exec")
            .args([
                "-p",
                "(version 1)(allow default)(deny process-info-listpids)",
            ])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", TEST])
            .env(DENIED, "1")
            .process_group(0)
            .output()
            .unwrap();
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{out:?}"
        );
    }
}
