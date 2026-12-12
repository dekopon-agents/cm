use std::fs;
use std::io;
use std::path::Path;

use super::{Counters, Sample, in_group};

pub(super) const CPU_UNIT: &str = "ticks";

pub(super) fn group(group: libc::pid_t) -> io::Result<Sample> {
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
        match member(&entry.path()) {
            Ok((actual, start, counters)) if actual == group => {
                sample.0.insert((pid, start), counters);
            }
            Ok(_) => {} // The listed PID left the group or was recycled.
            Err(e) if e.kind() == io::ErrorKind::NotFound && !in_group(pid, group)? => {}
            Err(e) => return Err(e),
        }
    }
    Ok(sample)
}

fn member(dir: &Path) -> io::Result<(libc::pid_t, u64, Counters)> {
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
    counters.cpu = stat.cpu;
    Ok((stat.group, stat.start, counters))
}

struct Stat {
    group: libc::pid_t,
    start: u64,
    cpu: u64,
    exited: bool,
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
    let exited = matches!(fields.next().ok_or_else(bad_stat)?, "Z" | "X" | "x");
    let group = parse(fields.nth(1), bad_stat)?;
    let user: u64 = parse(fields.nth(8), bad_stat)?;
    let system = parse(fields.next(), bad_stat)?;
    let start = parse(fields.nth(6), bad_stat)?;
    Ok(Stat {
        group,
        start,
        cpu: user.saturating_add(system),
        exited,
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
    use std::time::Duration;

    use super::*;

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
        let before = Sample::group(child.id() as libc::pid_t).unwrap();
        socket.write_all(b"x").unwrap();
        socket.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"x");
        let after = Sample::group(child.id() as libc::pid_t).unwrap();
        drop(socket);
        assert!(child.wait().unwrap().success());

        let before = before.0.values().next().unwrap();
        let after = after.0.values().next().unwrap();
        assert!(after.read > before.read);
        assert!(after.written > before.written);
    }
}
