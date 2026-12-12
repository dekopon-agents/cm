use std::io;

use super::{Counters, Detail, Sample, in_group, member_read_failed};

#[allow(unsafe_code, reason = "read process group membership using libproc")]
pub(super) fn group(group: libc::pid_t, detail: Detail) -> io::Result<Sample> {
    // libproc returns the number of bytes written. Retry a full buffer,
    // since a truncated membership list can miss the one active member.
    const PROC_PGRP_ONLY: u32 = 2;
    const MAX_PIDS: usize = 16_384;
    let mut pids = vec![0; 32];
    loop {
        let capacity = std::mem::size_of_val(pids.as_slice());
        // SAFETY: errno belongs to this thread and pids has capacity bytes
        // of writable pid_t storage, well below c_int::MAX.
        let bytes = unsafe {
            let errno = libc::__error();
            *errno = 0;
            let bytes = libc::proc_listpids(
                PROC_PGRP_ONLY,
                group as u32,
                pids.as_mut_ptr().cast(),
                capacity as libc::c_int,
            );
            // libproc uses zero for both an empty list and a failed read.
            if bytes < 0 || (bytes == 0 && *errno != 0) {
                return Err(io::Error::last_os_error());
            }
            bytes as usize
        };
        if bytes > capacity || !bytes.is_multiple_of(size_of::<libc::pid_t>()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid libproc PID list size",
            ));
        }
        if bytes < capacity {
            pids.truncate(bytes / size_of::<libc::pid_t>());
            break;
        }
        if pids.len() == MAX_PIDS {
            return Err(io::Error::other(
                "libproc group PID list filled the sample buffer",
            ));
        }
        pids.resize(pids.len() * 2, 0);
    }

    let mut sample = Sample::default();
    if pids.is_empty() {
        return Ok(sample);
    }
    let timebase = timebase()?;
    for pid in pids {
        if pid <= 0 {
            continue;
        }
        match member(pid, detail, timebase) {
            Ok((start, counters)) if in_group(pid, group)? => {
                sample.0.insert((pid, start), counters);
            }
            Ok(_) => {}
            Err(cause) => member_read_failed(pid, group, cause)?,
        }
    }
    Ok(sample)
}

#[allow(
    unsafe_code,
    reason = "read one process's usage and task info using libproc"
)]
fn member(
    pid: libc::pid_t,
    detail: Detail,
    (numer, denom): (u128, u128),
) -> io::Result<(u64, Counters)> {
    // SAFETY: The usage struct is plain C data. The flavor tells libproc
    // to write the v4 layout into this correctly sized, aligned storage.
    let mut usage: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    if unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut usage).cast()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut runnable = false;
    if detail == Detail::Scheduling {
        // SAFETY: proc_taskinfo is plain C data. Pass the size and pointer
        // of the layout expected by this flavor.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
        let bytes = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut info).cast(), size)
        };
        if bytes <= 0 {
            return Err(io::Error::last_os_error());
        }
        if bytes != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid libproc task info size",
            ));
        }
        runnable = info.pti_numrunning > 0;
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
            runnable,
            ..Counters::default()
        },
    ))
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
    #[allow(
        unsafe_code,
        reason = "seed stale errno before a successful empty list"
    )]
    fn pid_listing_distinguishes_an_empty_list_from_a_failed_read() {
        const TEST: &str = "spawn::sample::platform::tests::pid_listing_distinguishes_an_empty_list_from_a_failed_read";
        const DENIED: &str = "CM_TEST_DENIED_LISTPIDS";
        if std::env::var_os(DENIED).is_some() {
            let error = group(std::process::id() as libc::pid_t, Detail::Counters).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EPERM));
            return;
        }

        // SAFETY: __error points to this thread's writable errno.
        unsafe { *libc::__error() = libc::ENOMEM };
        assert!(group(-1, Detail::Counters).unwrap().0.is_empty());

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
