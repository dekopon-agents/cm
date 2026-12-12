use std::io;

use super::{Counters, Sample, in_group};

pub(super) const CPU_UNIT: &str = "ns";

#[allow(
    unsafe_code,
    reason = "read process group membership and counters using libproc"
)]
pub(super) fn group(group: libc::pid_t) -> io::Result<Sample> {
    // libproc returns the number of bytes written. Retry a full buffer,
    // since a truncated membership list can miss the one active member.
    const PROC_PGRP_ONLY: u32 = 2;
    const MAX_PIDS: usize = 16_384;
    let mut pids = vec![0; 32];
    loop {
        let capacity = std::mem::size_of_val(pids.as_slice());
        // SAFETY: pids has capacity bytes of writable pid_t storage. The
        // maximum buffer size is well below c_int::MAX.
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_PGRP_ONLY,
                group as u32,
                pids.as_mut_ptr().cast(),
                capacity as libc::c_int,
            )
        };
        if bytes < 0 {
            return Err(io::Error::last_os_error());
        }
        let bytes = bytes as usize;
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
    for pid in pids {
        if pid <= 0 {
            continue;
        }
        // SAFETY: The usage struct is plain C data. The flavor tells libproc
        // to write the v2 layout into this correctly sized, aligned storage.
        let mut usage: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
        if unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, (&raw mut usage).cast()) } != 0
        {
            let error = io::Error::last_os_error();
            if !in_group(pid, group)? {
                continue;
            }
            return Err(error);
        }
        if in_group(pid, group)? {
            sample.0.insert(
                (pid, usage.ri_proc_start_abstime),
                Counters {
                    cpu: usage.ri_user_time.saturating_add(usage.ri_system_time),
                    disk_read: usage.ri_diskio_bytesread,
                    disk_written: usage.ri_diskio_byteswritten,
                    ..Counters::default()
                },
            );
        }
    }
    Ok(sample)
}
