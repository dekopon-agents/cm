use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use super::{Counters, Detail, Sample, in_group, member_read_failed};

pub(super) fn group(group: libc::pid_t, detail: Detail) -> io::Result<Sample> {
    retry_permission_denied(|| read_group(group, |pid, dir| member(pid, dir, detail)))
}

fn retry_permission_denied(mut read: impl FnMut() -> io::Result<Sample>) -> io::Result<Sample> {
    match read() {
        Err(cause) if cause.kind() == io::ErrorKind::PermissionDenied => {
            // Reading /proc/pid/io can be denied while a member is in exec.
            // Retry the entire sample once, regardless of the group size.
            std::thread::sleep(Duration::from_millis(1));
            read().map_err(|retry| {
                io::Error::other(format!(
                    "{cause}; retrying the process group sample: {retry}"
                ))
            })
        }
        result => result,
    }
}

fn read_group(
    group: libc::pid_t,
    mut read: impl FnMut(libc::pid_t, &Path) -> io::Result<(libc::pid_t, u64, Counters)>,
) -> io::Result<Sample> {
    let procfs = Path::new("/proc");
    if fs::read_link(procfs.join("self"))? != Path::new(&std::process::id().to_string()) {
        return Err(io::Error::other(
            "/proc belongs to a different PID namespace",
        ));
    }
    let mut sample = Sample::default();
    for entry in fs::read_dir(procfs)? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<libc::pid_t>() else {
            continue;
        };
        if pid <= 0 || !in_group(pid, group)? {
            continue;
        }
        match read(pid, &entry.path()) {
            Ok((actual, start, counters)) if actual == group => {
                sample.0.insert((pid, start), counters);
            }
            Ok(_) => {} // The listed PID left the group or was recycled.
            // An open /proc file can report ESRCH at read time after its
            // process exits. The process CPU clock can vanish too.
            Err(cause) => member_read_failed(pid, group, cause)?,
        }
    }
    Ok(sample)
}

fn member(
    pid: libc::pid_t,
    dir: &Path,
    detail: Detail,
) -> io::Result<(libc::pid_t, u64, Counters)> {
    let mut stat = read_stat(dir)?;
    let mut counters = Counters::default();
    if !stat.exited {
        match fs::read_to_string(dir.join("io")) {
            Ok(io) => counters = io_counters(&io)?,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                // An exit between the two reads can make io inaccessible to
                // us. Confirm the exit in stat before treating it as normal.
                stat = read_stat(dir)?;
                if !stat.exited {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    counters.cpu_ns = cpu_time(pid)?;
    counters.runnable = detail == Detail::Scheduling && stat.runnable;
    Ok((stat.group, stat.start, counters))
}

#[allow(unsafe_code, reason = "read a process CPU clock with POSIX clock APIs")]
fn cpu_time(pid: libc::pid_t) -> io::Result<u128> {
    // Clock time has finer resolution than /proc/pid/stat ticks, even for
    // a shortened stall window that closes before a whole tick can elapse.
    let mut clock = 0;
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: The two out-parameters are correctly typed writable storage.
    let status = unsafe { libc::clock_getcpuclockid(pid, &raw mut clock) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    if unsafe { libc::clock_gettime(clock, &raw mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(time.tv_sec as u128 * 1_000_000_000 + time.tv_nsec as u128)
}

struct Stat {
    group: libc::pid_t,
    start: u64,
    exited: bool,
    runnable: bool,
}

fn read_stat(dir: &Path) -> io::Result<Stat> {
    // comm can contain spaces, parentheses and non-UTF-8 bytes. Everything
    // after its final ')' is ASCII. The indices below start at stat field 3.
    let stat = fs::read(dir.join("stat"))?;
    let end = stat
        .iter()
        .rposition(|byte| *byte == b')')
        .ok_or_else(bad_stat)?;
    let tail = std::str::from_utf8(&stat[end + 1..]).map_err(io::Error::other)?;
    let mut fields = tail.split_ascii_whitespace();
    let state = fields.next().ok_or_else(bad_stat)?;
    let group = parse(fields.nth(1), bad_stat)?;
    let start = parse(fields.nth(16), bad_stat)?;
    Ok(Stat {
        group,
        start,
        exited: matches!(state, "Z" | "X" | "x"),
        runnable: state == "R",
    })
}

fn io_counters(io: &str) -> io::Result<Counters> {
    let bytes = |key: &str| {
        let value = io.lines().find_map(|line| line.strip_prefix(key));
        parse(value.map(str::trim), || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid /proc/pid/io field {key}"),
            )
        })
    };
    Ok(Counters {
        disk_read: bytes("read_bytes:")?,
        disk_written: bytes("write_bytes:")?,
        // These count logical I/O, including read/write on pipes and sockets.
        read: bytes("rchar:")?,
        written: bytes("wchar:")?,
        ..Counters::default()
    })
}

fn bad_stat() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid /proc/pid/stat")
}

fn parse<T: std::str::FromStr<Err = std::num::ParseIntError>>(
    value: Option<&str>,
    error: impl FnOnce() -> io::Error,
) -> io::Result<T> {
    value
        .ok_or_else(error)?
        .parse()
        .map_err(|cause| io::Error::new(io::ErrorKind::InvalidData, cause))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn a_permission_denied_sample_is_retried_once() {
        for recovers in [true, false] {
            let mut calls = 0;
            let result = retry_permission_denied(|| {
                calls += 1;
                if calls == 1 {
                    Err(io::Error::from_raw_os_error(libc::EACCES))
                } else if recovers {
                    Ok(Sample::default())
                } else {
                    Err(io::Error::from_raw_os_error(libc::EPERM))
                }
            });
            assert_eq!(calls, 2);
            if recovers {
                assert!(result.is_ok());
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(&format!("os error {}", libc::EACCES)));
                assert!(error.contains(&format!("os error {}", libc::EPERM)));
            }
        }
    }

    #[test]
    fn a_proc_file_opened_before_reaping_can_report_esrch() {
        let mut child = Command::new("sleep")
            .arg("5")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let live_error = read_group(pid, |_, _| Err(io::Error::from_raw_os_error(libc::ESRCH)));
        let after_exit = read_group(pid, |_, dir| {
            let mut stat = fs::File::open(dir.join("stat")).unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
            let error = stat.read_to_end(&mut Vec::new()).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
            Err(error)
        });

        assert_eq!(live_error.unwrap_err().raw_os_error(), Some(libc::ESRCH));
        assert!(after_exit.unwrap().0.is_empty());
    }

    #[test]
    fn logical_io_counts_socket_traffic_outside_the_managed_pipes() {
        let (mut socket, child_socket) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut child = Command::new("perl")
            .args([
                "-e",
                r#"alarm 5; syswrite STDOUT, "r"; sysread STDIN, my $byte, 1 or exit 1;
                   syswrite STDOUT, $byte; sysread STDIN, $byte, 1;"#,
            ])
            .process_group(0)
            .stdin(Stdio::from(OwnedFd::from(
                child_socket.try_clone().unwrap(),
            )))
            .stdout(Stdio::from(OwnedFd::from(child_socket)))
            .spawn()
            .unwrap();
        let mut reply = [0];
        socket.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"r");
        let before = Sample::group(child.id() as libc::pid_t, Detail::Counters).unwrap();
        socket.write_all(b"x").unwrap();
        socket.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"x");
        let after = Sample::group(child.id() as libc::pid_t, Detail::Counters).unwrap();
        drop(socket);
        assert!(child.wait().unwrap().success());

        let before = before.0.values().next().unwrap();
        let after = after.0.values().next().unwrap();
        assert!(after.read > before.read);
        assert!(after.written > before.written);
    }
}
