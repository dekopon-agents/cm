//! Starts cm's tools, supervised harnesses and detached workers.

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use crate::error::Error;
use crate::spend::Meter;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Local,
    Network,
    Probe,
    Gauge,
}

impl Class {
    fn bound(self) -> Duration {
        Duration::from_secs(match self {
            Self::Local => 60,
            Self::Network => 600,
            Self::Probe => 10,
            Self::Gauge => 30,
        })
    }
}

pub(crate) enum Mode<'a> {
    Run {
        class: Class,
        shorter: Option<Duration>,
        stdin: Option<&'a [u8]>,
    },
}

impl Mode<'_> {
    pub(crate) fn run(class: Class) -> Self {
        Self::Run {
            class,
            shorter: None,
            stdin: None,
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Spec {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, Option<OsString>)>,
    dir: Option<PathBuf>,
}

#[allow(
    clippy::disallowed_methods,
    reason = "construct and start commands here"
)]
impl Spec {
    pub(crate) fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            dir: None,
        }
    }

    pub(crate) fn arg(&mut self, arg: impl Into<OsString>) -> &mut Self {
        self.args.push(arg.into());
        self
    }

    pub(crate) fn args(
        &mut self,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> &mut Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub(crate) fn env(
        &mut self,
        key: impl Into<OsString>,
        value: impl Into<OsString>,
    ) -> &mut Self {
        self.env.push((key.into(), Some(value.into())));
        self
    }

    pub(crate) fn env_remove(&mut self, key: impl Into<OsString>) -> &mut Self {
        self.env.push((key.into(), None));
        self
    }

    pub(crate) fn current_dir(&mut self, dir: impl Into<PathBuf>) -> &mut Self {
        self.dir = Some(dir.into());
        self
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        if let Some(dir) = &self.dir {
            command.current_dir(dir);
        }
        for (key, value) in &self.env {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        command
    }

    /// `shown` is the caller's command and arguments, with any credentials omitted.
    pub(crate) fn start(&self, shown: &str, mode: Mode<'_>) -> Result<Output, Failure> {
        let Mode::Run {
            class,
            shorter,
            stdin,
        } = mode;
        let bound = class.bound();
        let effective = shorter.map_or(bound, |shorter| shorter.min(bound));
        let limit = Limit::Run { class, effective };
        let mut command = self.command();
        command
            .process_group(0)
            .stdin(if stdin.is_some_and(|bytes| !bytes.is_empty()) {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let began = Instant::now();
        let mut child = command.spawn().map_err(|cause| Failure::CouldNotStart {
            command: shown.to_owned(),
            cause,
        })?;
        run(&mut child, shown, limit, stdin, began)
    }

    /// The loop may exit while the worker runs. Tokio reaps the child if the loop is still alive.
    pub(crate) fn detached(&self, out: File, err: File) -> io::Result<()> {
        let mut command = self.command();
        command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err);
        let mut command = tokio::process::Command::from(command);
        drop(command.spawn()?);
        Ok(())
    }

    pub(crate) fn supervised(
        &self,
        shown: &str,
        run: Option<&crate::spend::Run>,
    ) -> Result<Supervised, Error> {
        let (watch, group) =
            Watcher::start().map_err(|cause| tool_error("the process group's watcher", cause))?;
        let (child, recorder) = if let Some(run) = run {
            crate::spend::Run::prepare()?;
            let (child, control) = Recorder::start(run, self, &watch, group)
                .map_err(|cause| tool_error(shown, cause))?;
            (child, Some(control))
        } else {
            let mut command = self.command();
            command.stdin(Stdio::piped()).stdout(Stdio::piped());
            watch
                .arm(&mut command, group)
                .and_then(|()| command.spawn())
                .map(|child| (child, None))
                .map_err(|cause| tool_error(shown, cause))?
        };
        Ok(Supervised {
            child,
            recorder,
            watch,
            group,
        })
    }
}

// Keep "cm" out of the shell's entire command line, including $0 and this
// script, so a pkill -f targeting cm leaves the watcher alive. The shell
// holds the group leader's stdin open on fd 2. It sweeps at EOF unless cm
// sends an acknowledgement after cleaning up. A group signal can race with
// fork, and Linux can report success signalling a zombie-only group.
const WATCH_GROUP: &str = r#"
set +e
trap '' HUP INT TERM
printf R || exit 1
if IFS= read -r action && [ "$action" = done ]; then
    exit 0
fi
attempt=0
while [ "$attempt" -lt 64 ]; do
    kill -s KILL -- "-$1" 2>/dev/null
    members=$(/bin/ps -axo pgid=,stat=) || exit "$?"
    /usr/bin/awk -v group="$1" '$1 == group && $2 !~ /^Z/ { exit 1 }' <<EOF
$members
EOF
    case $? in
        0) exit 0 ;;
        1) attempt=$((attempt + 1)) ;;
        *) exit "$?" ;;
    esac
done
exit 1
"#;

struct Watcher {
    child: Child,
    // cm owns the leader, so the PGID stays reserved if the watcher dies.
    leader: Option<Child>,
}

impl Watcher {
    #[allow(
        clippy::disallowed_methods,
        reason = "start the group leader and watcher"
    )]
    fn start() -> io::Result<(Self, ProcessGroup)> {
        let mut leader = Spec::new("/bin/cat")
            .command()
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let group = ProcessGroup(leader.id() as libc::pid_t);
        let watcher = leader
            .stdin
            .take()
            .ok_or(io::ErrorKind::BrokenPipe.into())
            .and_then(|hold| {
                Spec::new("/bin/sh")
                    .args(["-c", WATCH_GROUP, "group-watcher"])
                    .arg(group.0.to_string())
                    .env("LC_ALL", "C")
                    .command()
                    .process_group(0)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(hold)
                    .spawn()
            });
        let child = match watcher {
            Ok(child) => child,
            Err(cause) => {
                if let Err(reap) = reap_before(&mut leader, Instant::now() + REAP) {
                    eprintln!("cm work: reaping the process group leader: {reap}");
                }
                return Err(cause);
            }
        };
        let mut watch = Self {
            child,
            leader: Some(leader),
        };
        let ready = watch
            .child
            .stdout
            .as_mut()
            .ok_or(io::ErrorKind::BrokenPipe)?;
        let mut marker = [0];
        ready.read_exact(&mut marker)?;
        if marker != *b"R" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "watcher readiness",
            ));
        }
        Ok((watch, group))
    }

    #[allow(
        unsafe_code,
        reason = "authorize exec after joining the watched process group"
    )]
    fn arm(&self, command: &mut Command, group: ProcessGroup) -> io::Result<()> {
        let hold = self.child.stdin.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        let hold = hold.as_raw_fd();
        let owner = std::process::id() as libc::pid_t;
        // SAFETY: std sets the process group before this hook. `hold` is open during
        // spawn and close and getppid are async-signal-safe. The forked copy must close
        // its writer so the watcher's read can see cm die even before exec.
        unsafe {
            command.process_group(group.0).pre_exec(move || {
                if libc::close(hold) == -1 {
                    return Err(io::Error::last_os_error());
                }
                // The watcher may already have swept the group before this child joined.
                // Authorize only while cm is still the parent. After this check, the
                // watcher can reach the child in the group even while exec is pending.
                if libc::getppid() != owner {
                    return Err(io::Error::from_raw_os_error(libc::ECANCELED));
                }
                Ok(())
            });
        }
        Ok(())
    }
    fn shutdown(&mut self) -> io::Result<()> {
        let Some(mut leader) = self.leader.take() else {
            return Ok(());
        };
        // Keep the leader and any started harness unreaped while signalling.
        // The watcher stays armed if cm dies during the sweep or it fails.
        let group = ProcessGroup(leader.id() as libc::pid_t);
        let swept = group.sweep(Instant::now() + REAP);
        if let Err(cause) = &swept {
            eprintln!("cm work: cleaning up the process group: {cause}");
        }
        if let Some(mut hold) = self.child.stdin.take()
            && swept.is_ok()
            && let Err(cause) = hold.write_all(b"done\n")
            && cause.kind() != io::ErrorKind::BrokenPipe
        {
            eprintln!("cm work: acknowledging process group cleanup: {cause}");
        }
        let watched = reap_before(&mut self.child, Instant::now() + REAP).and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!("ended with {status}")))
            }
        });
        if let Err(cause) = &watched {
            eprintln!("cm work: process group watcher: {cause}");
            if cause.kind() == io::ErrorKind::TimedOut
                && let Err(cause) = self
                    .child
                    .kill()
                    .and_then(|()| reap_before(&mut self.child, Instant::now() + REAP))
            {
                eprintln!("cm work: stopping the process group watcher: {cause}");
            }
        }
        let reaped = reap_before(&mut leader, Instant::now() + REAP);
        if let Err(cause) = &reaped {
            eprintln!("cm work: reaping the process group leader: {cause}");
        }
        swept.or(watched).and(reaped.map(drop))
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        if let Err(cause) = self.shutdown() {
            eprintln!("cm work: cleaning up the process group: {cause}");
        }
    }
}

fn reap_before(child: &mut Child, until: Instant) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(TICK.min(left));
    }
}

/// The recorder is the harness's parent. It holds the watcher's pipe until
/// spawn returns, so losing work cannot sweep a child between fork and exec.
/// Work still owns the group, sets the deadline and handles the API report.
struct Recorder {
    control: UnixStream,
    pending: Vec<u8>,
}

enum Notice {
    Exited(ExitStatus),
    Flushed,
}

impl Recorder {
    #[allow(
        unsafe_code,
        clippy::disallowed_methods,
        reason = "pass two private descriptors to the supervisor across exec"
    )]
    fn start(
        run: &crate::spend::Run,
        spec: &Spec,
        watch: &Watcher,
        group: ProcessGroup,
    ) -> io::Result<(Child, Self)> {
        let (mut control, peer) = UnixStream::pair()?;
        let hold = watch
            .child
            .stdin
            .as_ref()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .as_raw_fd();
        let socket = peer.as_raw_fd();
        let mut command = Spec::new(std::env::current_exe()?)
            .args(["record-spend", &socket.to_string(), &hold.to_string()])
            .command();
        command
            .arg0("spend-recorder")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        // SAFETY: both descriptors are live through spawn. Only the forked
        // copy clears CLOEXEC, using async-signal-safe fcntl.
        unsafe {
            command.pre_exec(move || {
                for fd in [socket, hold] {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut header = serde_json::to_vec(&(run, spec, group.0, std::process::id()))?;
        header.push(b'\n');
        let mut child = command.spawn()?;
        drop(peer);
        // A positive acknowledgment is sent only after a successful spawn.
        let started = control.write_all(&header).and_then(|()| {
            let mut ack = [0];
            control.read_exact(&mut ack)?;
            if ack != *b"S" {
                let mut reason = String::new();
                control.read_to_string(&mut reason)?;
                return Err(io::Error::other(reason));
            }
            control.set_nonblocking(true)
        });
        if let Err(e) = started {
            drop(control);
            if let Err(cause) = reap_before(&mut child, Instant::now() + REAP) {
                eprintln!("cm work: reaping spend recorder: {cause}");
            }
            return Err(e);
        }
        Ok((
            child,
            Self {
                control,
                pending: Vec::new(),
            },
        ))
    }

    // Exit can race with a flush. Read at most one message and keep partial
    // statuses across polls without blocking the lease check.
    fn notice(&mut self) -> io::Result<Option<Notice>> {
        let mut buf = [0; 5];
        let available = &mut buf[self.pending.len()..];
        match self.control.read(available) {
            Ok(0) => return Err(io::ErrorKind::BrokenPipe.into()),
            Ok(n) => self.pending.extend_from_slice(&available[..n]),
            Err(e) if pending(&e) => return Ok(None),
            Err(e) => return Err(e),
        }
        let notice = match self.pending.as_slice() {
            b"F" => Notice::Flushed,
            [b'E', a, b, c, d] => {
                Notice::Exited(ExitStatus::from_raw(i32::from_ne_bytes([*a, *b, *c, *d])))
            }
            [b'E', ..] => return Ok(None),
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "harness status")),
        };
        self.pending.clear();
        Ok(Some(notice))
    }

    // Make the existing pre-TERM snapshot include bytes still in the first pipe.
    fn flush(
        &mut self,
        stdout: &mut HarnessPipe,
        output: &mut impl FnMut(HarnessOutput<'_>),
    ) -> io::Result<()> {
        self.control.write_all(b"F")?;
        let until = Instant::now() + REAP;
        loop {
            if let Some(Notice::Flushed) = self.notice()? {
                return Ok(());
            }
            if Instant::now() >= until {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if stdout.forward(usize::MAX, output) == 0 {
                std::thread::sleep(TICK);
            }
        }
    }

    // Send the worker's actual pre-TERM reading, even if the flush timed
    // out. A delayed recorder can then drain and echo grace output without
    // using it for the record. Null is an authoritative reading too.
    fn resume(&mut self, snapshot: Option<Meter>) -> io::Result<()> {
        let mut message = serde_json::to_vec(&snapshot)?;
        message.push(b'\n');
        self.control.write_all(&message)
    }

    fn end(&self) {
        if let Err(e) = self.control.shutdown(std::net::Shutdown::Write) {
            eprintln!("cm work: closing spend recorder: {e}");
        }
    }
}

/// Duplicate the inherited descriptor with CLOEXEC before launching the harness.
/// The arguments to the internal command might also come from a terminal.
#[allow(
    unsafe_code,
    reason = "take a checked duplicate of a private inherited descriptor"
)]
fn inherited(fd: i32) -> io::Result<OwnedFd> {
    if fd < 3 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: fcntl validates the descriptor and returns a fresh owned copy.
    // Close the original in this private child so the harness cannot inherit it.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags == -1 {
            return Err(io::Error::last_os_error());
        }
        // Descriptors opened by the runtime are not ours to close.
        if flags & libc::FD_CLOEXEC != 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let copy = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
        if copy == -1 {
            return Err(io::Error::last_os_error());
        }
        let copy = OwnedFd::from_raw_fd(copy);
        if libc::close(fd) == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(copy)
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "confirm exec in the surviving supervisor"
)]
pub(crate) fn relay(
    socket: i32,
    hold: i32,
    drain: Duration,
    mut observe: impl FnMut(HarnessOutput<'_>),
) -> Result<Option<(crate::spend::Run, u64)>, Error> {
    let mut relay = || -> io::Result<_> {
        let control = UnixStream::from(inherited(socket)?);
        let hold = inherited(hold)?;
        let mut reader = io::BufReader::new(&control);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let (run, spec, group, owner): (crate::spend::Run, Spec, i32, u32) =
            serde_json::from_str(&line)?;
        if std::os::unix::process::parent_id() != owner {
            return Ok(None);
        }
        let result = spec
            .command()
            .process_group(group)
            .stdout(Stdio::piped())
            .spawn();
        drop(hold);
        let mut child = match result {
            Ok(child) => child,
            Err(cause) => {
                (&control).write_all(format!("X{cause}").as_bytes())?;
                return Ok(None);
            }
        };
        if let Err(e) = (&control).write_all(b"S") {
            // The owner may already be dead. The harness did start, so
            // drain its pipe and publish even if nobody receives the reply.
            eprintln!("cm work: confirming harness launch: {e}");
        }
        let ended_at = match relay_started(&mut child, reader, drain, &mut observe) {
            Ok(ended_at) => ended_at,
            Err(cause) => {
                eprintln!("cm work: relaying harness output: {cause}");
                crate::tokens::now()
            }
        };
        if let Err(e) = reap_before(&mut child, Instant::now() + REAP) {
            eprintln!("cm work: reaping the harness: {e}");
        }
        Ok(Some((run, ended_at)))
    };
    relay().map_err(|cause| tool_error("recording spend", cause))
}

fn relay_started(
    child: &mut Child,
    mut reader: io::BufReader<&UnixStream>,
    drain: Duration,
    observe: &mut impl FnMut(HarnessOutput<'_>),
) -> io::Result<u64> {
    let mut control = *reader.get_ref();
    let input = File::from(OwnedFd::from(
        child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?,
    ));
    nonblocking(input.as_fd())?;
    control.set_nonblocking(true)?;
    let mut input = HarnessPipe(Some(input));
    let mut echo = Some(File::from(io::stdout().as_fd().try_clone_to_owned()?));
    let mut forward = |event: HarnessOutput<'_>| {
        if let HarnessOutput::Bytes(bytes) = &event
            && let Some(out) = &mut echo
            && let Err(e) = out.write_all(bytes)
        {
            if e.kind() != io::ErrorKind::BrokenPipe {
                eprintln!("cm work: echoing harness output: {e}");
            }
            echo = None;
        }
        observe(event);
    };
    let mut exited = false;
    loop {
        let mut action = [0];
        match reader.read(&mut action) {
            Ok(0) => break,
            Ok(_) if action == *b"F" => {
                match input.queued() {
                    Ok(queued) => input.forward_queued(queued, &mut forward),
                    Err(e) => eprintln!("cm work: checking recorder input at cutoff: {e}"),
                }
                // Wait for the worker to snapshot the echo pipe before
                // forwarding any bytes beyond the cutoff.
                control.set_nonblocking(false)?;
                if let Err(e) = control.write_all(b"F") {
                    // A timed-out owner can leave a snapshot behind even
                    // if it no longer has a reader for the acknowledgment.
                    eprintln!("cm work: acknowledging cutoff: {e}");
                }
                let mut line = String::new();
                if reader.read_line(&mut line)? == 0 {
                    break;
                }
                let snapshot = serde_json::from_str(&line)?;
                forward(HarnessOutput::Frozen(snapshot));
                control.set_nonblocking(true)?;
            }
            Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "spend control")),
            Err(e) if pending(&e) => {}
            Err(e) => {
                eprintln!("cm work: reading spend recorder control: {e}");
                break;
            }
        }
        if !exited && let Some(status) = child.try_wait()? {
            exited = true;
            let mut message = [b'E'; 5];
            message[1..].copy_from_slice(&status.into_raw().to_ne_bytes());
            if let Err(e) = control.write_all(&message) {
                eprintln!("cm work: reporting harness exit: {e}");
                break;
            }
        }
        if input.forward(usize::MAX, &mut forward) == 0 {
            std::thread::sleep(HARNESS_TICK);
        }
    }
    // A descendant outside the group can hold stdout past the end of the run.
    let ended_at = crate::tokens::now();
    input.drain(Instant::now() + drain, false, &mut forward);
    Ok(ended_at)
}

pub(crate) struct Supervised {
    recorder: Option<Recorder>,
    child: Child,
    watch: Watcher,
    group: ProcessGroup,
}

pub(crate) enum Ran {
    Exited(ExitStatus),
    Cut { cutoff: u64, program: String },
}

pub(crate) enum HarnessOutput<'a> {
    Bytes(&'a [u8]),
    Cutoff(&'a mut Option<Meter>),
    Frozen(Option<Meter>),
}

const HARNESS_TICK: Duration = Duration::from_millis(20);

impl Supervised {
    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// A visible command exit wins over a coincident cutoff. Once cut, the watcher
    /// stays armed through the grace even if the command exits before its descendants.
    pub(crate) fn wait(
        self,
        shown: &str,
        cutoff: Option<u64>,
        drain: Duration,
        mut output: impl FnMut(HarnessOutput<'_>),
    ) -> Result<(Ran, Instant), Error> {
        let Self {
            mut child,
            mut watch,
            mut recorder,
            group,
        } = self;
        let mut stdout = HarnessPipe(
            child
                .stdout
                .take()
                .map(|pipe| File::from(OwnedFd::from(pipe))),
        );
        // Lease tests can advance to the cutoff once their workers are ready.
        #[cfg(debug_assertions)]
        let trigger = std::env::var_os("CM_TEST_LEASE_CUTOFF").map(PathBuf::from);
        let observed = (|| {
            if let Some(pipe) = stdout.0.as_ref() {
                nonblocking(pipe.as_fd())?;
            }
            loop {
                let status = match &mut recorder {
                    Some(recorder) => match recorder.notice() {
                        Ok(Some(Notice::Exited(status))) => Some(status),
                        Ok(None | Some(Notice::Flushed)) => None,
                        Err(e) => {
                            eprintln!("cm work: reading harness status: {e}");
                            // The recorder died. Sweep the group and save what
                            // reached work through the echo pipe.
                            Some(reap_before(&mut child, Instant::now() + REAP)?)
                        }
                    },
                    None => peek(&child)?,
                };
                if let Some(status) = status {
                    break Ok(Ran::Exited(status));
                }
                if let Some(cutoff) = cutoff {
                    let reached = crate::tokens::now() >= cutoff;
                    #[cfg(debug_assertions)]
                    let reached = reached
                        || match &trigger {
                            Some(path) => path.try_exists()?,
                            None => false,
                        };
                    if reached {
                        break Ok(Ran::Cut {
                            cutoff,
                            program: shown.to_owned(),
                        });
                    }
                }
                if stdout.forward(usize::MAX, &mut output) == 0 {
                    std::thread::sleep(HARNESS_TICK);
                }
            }
        })();
        if matches!(observed, Ok(Ran::Cut { .. })) {
            if let Some(recorder) = &mut recorder
                && let Err(e) = recorder.flush(&mut stdout, &mut output)
            {
                eprintln!("cm work: flushing worker output at cutoff: {e}");
            }
            // Include data already written but still buffered in the pipe. TERM
            // can add output immediately, so sample before signalling and freeze
            // the usage after forwarding exactly that many bytes.
            let queued = match stdout.queued() {
                Ok(queued) => queued,
                Err(cause) => {
                    eprintln!("cm work: checking stdout at cutoff: {cause}");
                    0
                }
            };
            stdout.forward_queued(queued, &mut output);
            let mut snapshot = None;
            output(HarnessOutput::Cutoff(&mut snapshot));
            if let Some(recorder) = &mut recorder
                && let Err(e) = recorder.resume(snapshot)
            {
                eprintln!("cm work: resuming worker output after cutoff: {e}");
            }
            if let Err(cause) = group.signal(Signal::Term)
                && cause.raw_os_error() != Some(libc::ESRCH)
            {
                let signal = Signal::Term;
                eprintln!("cm work: {}", CleanupError::SentSignal { signal, cause });
            }
            let grace_end = Instant::now() + GRACE;
            stdout.drain(grace_end, true, &mut output);
        }
        let cleanup = watch.shutdown();
        if let Err(cause) = &cleanup {
            eprintln!("cm work: cleaning up the process group: {cause}");
            if let Err(cause) = child.kill() {
                eprintln!("cm work: stopping the harness: {cause}");
            }
        }
        if let Some(recorder) = &recorder {
            recorder.end();
        }
        let drain_end = Instant::now() + drain;
        stdout.drain(drain_end, false, &mut output);
        let reaped = reap_before(&mut child, Instant::now() + REAP).or_else(|e| {
            eprintln!("cm work: reaping supervisor: {e}");
            child.kill().and_then(|()| child.wait())
        });
        match observed {
            Ok(ran) => {
                reaped.map_err(|cause| tool_error(shown, cause))?;
                cleanup.map_err(|cause| tool_error(shown, cause))?;
                Ok((ran, drain_end))
            }
            Err(cause) => {
                if let Err(reap) = reaped {
                    eprintln!("cm work: {}", CleanupError::Reaping(reap));
                }
                Err(tool_error(shown, cause))
            }
        }
    }
}

struct HarnessPipe(Option<File>);

impl HarnessPipe {
    #[allow(unsafe_code, reason = "snapshot the stdout pipe at the lease cutoff")]
    fn queued(&self) -> io::Result<usize> {
        let Some(pipe) = self.0.as_ref() else {
            return Ok(0);
        };
        let mut bytes: libc::c_int = 0;
        // SAFETY: FIONREAD takes an int pointer and the borrowed pipe is open.
        if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &raw mut bytes) } == -1 {
            return Err(io::Error::last_os_error());
        }
        usize::try_from(bytes).map_err(|cause| io::Error::new(io::ErrorKind::InvalidData, cause))
    }

    fn forward_queued(&mut self, mut left: usize, output: &mut impl FnMut(HarnessOutput<'_>)) {
        while left > 0 {
            let count = self.forward(left, output);
            if count == 0 {
                break;
            }
            left -= count;
        }
    }

    fn forward(&mut self, limit: usize, output: &mut impl FnMut(HarnessOutput<'_>)) -> usize {
        let Some(pipe) = self.0.as_mut() else {
            return 0;
        };
        let mut buffer = [0; 8192];
        let limit = limit.min(buffer.len());
        loop {
            match pipe.read(&mut buffer[..limit]) {
                Ok(0) => self.0 = None,
                Ok(count) => {
                    output(HarnessOutput::Bytes(&buffer[..count]));
                    return count;
                }
                Err(cause) if cause.kind() == io::ErrorKind::Interrupted => continue,
                Err(cause) if cause.kind() == io::ErrorKind::WouldBlock => {}
                Err(cause) => {
                    eprintln!("cm work: reading the worker's stdout: {cause}");
                    self.0 = None;
                }
            }
            return 0;
        }
    }

    fn drain(&mut self, until: Instant, hold: bool, output: &mut impl FnMut(HarnessOutput<'_>)) {
        while (hold || self.0.is_some())
            && let Some(left) = until.checked_duration_since(Instant::now())
        {
            if self.forward(usize::MAX, output) == 0 {
                std::thread::sleep(left.min(HARNESS_TICK));
            }
        }
    }
}

fn tool_error(shown: &str, cause: io::Error) -> Error {
    Error::Tool {
        command: shown.to_owned(),
        why: cause.to_string(),
    }
}

fn run(
    child: &mut Child,
    shown: &str,
    limit: Limit,
    stdin: Option<&[u8]>,
    began: Instant,
) -> Result<Output, Failure> {
    let Limit::Run { effective, .. } = limit;
    let end = if effective.is_zero() {
        Ok(Collected::TimedOut {
            status: None,
            stderr: Vec::new(),
        })
    } else {
        collect(child, stdin.unwrap_or_default(), began + effective)
    };
    match end {
        Ok(Collected::Complete(mut output, broken)) => {
            // waitid already saw the exit. Reap now that there will be no signal.
            output.status = child
                .wait()
                .map_err(|cause| failed(child, shown, Step::Waiting, cause))?;
            if let Some(cause) = broken.filter(|_| output.status.success()) {
                return Err(Failure::Broke {
                    command: shown.to_owned(),
                    step: Step::WritingStdin,
                    cause,
                    cleanup: Vec::new(),
                });
            }
            Ok(output)
        }
        Ok(Collected::TimedOut { status, stderr }) => Err(Failure::TimedOut {
            command: shown.to_owned(),
            limit,
            status,
            stderr,
            cleanup: end_group(child),
        }),
        Err((step, cause)) => Err(failed(child, shown, step, cause)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    WritingStdin,
    Waiting,
    ReadingStdout,
    ReadingStderr,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::WritingStdin => "writing stdin",
            Self::Waiting => "waiting",
            Self::ReadingStdout => "reading stdout",
            Self::ReadingStderr => "reading stderr",
        })
    }
}

#[derive(Debug)]
pub(crate) enum Limit {
    Run { class: Class, effective: Duration },
}

#[derive(Debug)]
pub(crate) enum Failure {
    CouldNotStart {
        command: String,
        cause: io::Error,
    },
    Broke {
        command: String,
        step: Step,
        cause: io::Error,
        cleanup: Vec<CleanupError>,
    },
    TimedOut {
        command: String,
        limit: Limit,
        status: Option<ExitStatus>,
        stderr: Vec<u8>,
        cleanup: Vec<CleanupError>,
    },
}

impl Failure {
    fn command(&self) -> &str {
        match self {
            Self::CouldNotStart { command, .. }
            | Self::Broke { command, .. }
            | Self::TimedOut { command, .. } => command,
        }
    }

    pub(crate) fn probe_reason(&self, program: &str) -> String {
        match self {
            Self::TimedOut {
                limit:
                    Limit::Run {
                        class: Class::Probe,
                        effective,
                    },
                cleanup,
                ..
            } => {
                let mut why = format!(
                    "{program} gave no answer in {} seconds",
                    effective.as_secs()
                );
                for error in cleanup {
                    why.push_str(&format!("; {error}"));
                }
                why
            }
            _ => format!("{program}: {self}"),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cleanup = match self {
            Self::CouldNotStart { cause, .. } => return write!(f, "could not start: {cause}"),
            Self::Broke {
                step,
                cause,
                cleanup,
                ..
            } => {
                write!(f, "{step}: {cause}")?;
                cleanup
            }
            Self::TimedOut {
                limit: Limit::Run { class, effective },
                status,
                cleanup,
                ..
            } => {
                write!(f, "timed out after {effective:?} ({class:?})")?;
                match status {
                    Some(status) => write!(f, "; child exited with {status}")?,
                    None => f.write_str("; child exit not seen at the deadline")?,
                }
                cleanup
            }
        };
        for error in cleanup {
            write!(f, "; {error}")?;
        }
        Ok(())
    }
}

impl From<Failure> for crate::error::Error {
    fn from(error: Failure) -> Self {
        Self::Tool {
            command: error.command().to_owned(),
            why: error.to_string(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum CleanupError {
    CheckedGroup { signal: Signal, cause: io::Error },
    SentSignal { signal: Signal, cause: io::Error },
    Reaping(io::Error),
}

impl fmt::Display for CleanupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CheckedGroup { signal, cause } => {
                write!(f, "checking group before {signal:?}: {cause}")
            }
            Self::SentSignal { signal, cause } => write!(f, "sending {signal:?} to group: {cause}"),
            Self::Reaping(cause) => write!(f, "reaping child: {cause}"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Signal {
    Term,
    Kill,
}

const TICK: Duration = Duration::from_millis(2);
const GRACE: Duration = Duration::from_secs(5);
const REAP: Duration = Duration::from_secs(1);

enum Collected {
    Complete(Output, Option<io::Error>),
    TimedOut {
        status: Option<ExitStatus>,
        stderr: Vec<u8>,
    },
}

fn collect(
    child: &mut Child,
    mut input: &[u8],
    deadline: Instant,
) -> Result<Collected, (Step, io::Error)> {
    for (pipe, step) in [
        (child.stdin.as_ref().map(AsFd::as_fd), Step::WritingStdin),
        (child.stdout.as_ref().map(AsFd::as_fd), Step::ReadingStdout),
        (child.stderr.as_ref().map(AsFd::as_fd), Step::ReadingStderr),
    ] {
        if let Some(pipe) = pipe {
            nonblocking(pipe).map_err(|e| (step, e))?;
        }
    }
    let mut broken = None;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    loop {
        // One nonblocking operation per pipe, so sustained traffic on one pipe cannot
        // starve the others or keep this loop from checking the deadline.
        // Keep this exit observation for both completion and a timeout without reaping.
        let status = peek(child).map_err(|e| (Step::Waiting, e))?;
        let mut progress = false;
        if let Some(pipe) = &mut child.stdin {
            match pipe.write(input) {
                Ok(0) => return Err((Step::WritingStdin, io::ErrorKind::WriteZero.into())),
                Ok(n) => {
                    input = &input[n..];
                    progress = true;
                }
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => broken = Some(e),
                Err(e) if pending(&e) => {}
                Err(e) => return Err((Step::WritingStdin, e)),
            }
            if input.is_empty() || broken.is_some() {
                child.stdin = None;
            }
        }
        progress |= read(&mut child.stdout, &mut stdout).map_err(|e| (Step::ReadingStdout, e))?;
        progress |= read(&mut child.stderr, &mut stderr).map_err(|e| (Step::ReadingStderr, e))?;
        if let Some(status) = status
            && child.stdin.is_none()
            && child.stdout.is_none()
            && child.stderr.is_none()
        {
            return Ok(Collected::Complete(
                Output {
                    status,
                    stdout,
                    stderr,
                },
                broken,
            ));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Collected::TimedOut { status, stderr });
        }
        if !progress {
            std::thread::sleep(TICK.min(left));
        }
    }
}

fn pending(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

fn read(pipe: &mut Option<impl Read>, out: &mut Vec<u8>) -> io::Result<bool> {
    let Some(reader) = pipe else { return Ok(false) };
    let mut bytes = [0; 16 * 1024];
    match reader.read(&mut bytes) {
        Ok(0) => *pipe = None,
        Ok(n) => out.extend_from_slice(&bytes[..n]),
        Err(e) if pending(&e) => return Ok(false),
        Err(e) => return Err(e),
    }
    Ok(true)
}

fn failed(child: &mut Child, command: &str, step: Step, cause: io::Error) -> Failure {
    let cleanup = if step == Step::Waiting && cause.raw_os_error() == Some(libc::ECHILD) {
        Vec::new()
    } else {
        end_group(child)
    };
    Failure::Broke {
        command: command.to_owned(),
        step,
        cause,
        cleanup,
    }
}

fn end_group(child: &mut Child) -> Vec<CleanupError> {
    let mut errors = Vec::new();
    if signal_owned_group(child, Signal::Term, &mut errors) {
        std::thread::sleep(GRACE);
        if signal_owned_group(child, Signal::Kill, &mut errors) {
            let until = Instant::now() + REAP;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Err(e) => {
                        errors.push(CleanupError::Reaping(e));
                        break;
                    }
                    Ok(None) => {}
                }
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(TICK.min(left));
            }
        }
    }
    errors
}

/// The leader's unreaped PID reserves the group ID. Even if it is already a zombie,
/// signal its group before reaping it. SIGCHLD is reset before cm starts any child.
fn signal_owned_group(child: &Child, signal: Signal, errors: &mut Vec<CleanupError>) -> bool {
    if let Err(cause) = peek(child) {
        let owned = cause.raw_os_error() != Some(libc::ECHILD);
        errors.push(CleanupError::CheckedGroup { signal, cause });
        if !owned {
            return false;
        }
    }
    if let Err(cause) = signal_group(child, signal)
        && cause.raw_os_error() != Some(libc::ESRCH)
    {
        errors.push(CleanupError::SentSignal { signal, cause });
    }
    true
}

/// An inherited SIG_IGN lets the kernel reap children before cm can signal their groups.
#[allow(unsafe_code, reason = "set the startup SIGCHLD disposition")]
pub(crate) fn reset_sigchld() -> io::Result<()> {
    // SAFETY: SIG_DFL is a valid disposition for SIGCHLD. Main calls this before the runtime.
    let previous = unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    match previous {
        libc::SIG_ERR => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

#[allow(unsafe_code, reason = "set nonblocking I/O on the parent's pipe ends")]
fn nonblocking(pipe: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: The borrowed descriptor is open. F_GETFL needs no third argument and
    // F_SETFL takes an int. The child's pipe end is a separate open file description.
    unsafe {
        let flags = libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL);
        if flags == -1
            || libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == -1
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[allow(
    unsafe_code,
    reason = "observe an exit while keeping the leader unreaped"
)]
fn peek(child: &Child) -> io::Result<Option<ExitStatus>> {
    // SAFETY: siginfo_t is plain C data, zeroed so si_pid is zero if no status is
    // written. waitid has writable storage for the whole record. With WEXITED and
    // a nonzero si_pid the record contains an exit or termination status.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        ) == -1
        {
            return Err(io::Error::last_os_error());
        }
        if info.si_pid() == 0 {
            return Ok(None);
        }
        let status = info.si_status();
        let raw = match info.si_code {
            libc::CLD_EXITED => status << 8,
            libc::CLD_DUMPED => status | 0x80,
            _ => status,
        };
        Ok(Some(ExitStatus::from_raw(raw)))
    }
}

fn signal_group(child: &Child, signal: Signal) -> io::Result<()> {
    // The caller still holds the leader, so this group ID cannot be reused.
    ProcessGroup(child.id() as libc::pid_t).signal(signal)
}

#[derive(Clone, Copy)]
struct ProcessGroup(libc::pid_t);

impl ProcessGroup {
    #[allow(unsafe_code, reason = "signal every member of an owned process group")]
    fn signal(self, signal: Signal) -> io::Result<()> {
        let number = match signal {
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
        };
        // SAFETY: The group ID is a positive leader PID reserved by its parent.
        if unsafe { libc::kill(-self.0, number) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn sweep(self, until: Instant) -> io::Result<()> {
        // A KILL can race with a member forking. Keep the leader unreaped
        // to reserve this ID while sweeping from outside the group.
        loop {
            match self.signal(Signal::Kill) {
                Ok(()) => {}
                Err(cause) if cause.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
                // macOS returns EPERM for a zombie-only group as well as for
                // a process we cannot signal. Check before dropping the PGID.
                #[cfg(target_os = "macos")]
                Err(cause) if cause.raw_os_error() == Some(libc::EPERM) => {
                    if !self.has_live_members()? {
                        return Ok(());
                    }
                    // A fork may have appeared between the signal and the
                    // snapshot. If the retry still fails, preserve its cause.
                    match self.signal(Signal::Kill) {
                        Ok(()) => {}
                        Err(cause) if cause.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
                        Err(cause) if cause.raw_os_error() == Some(libc::EPERM) => {
                            return if self.has_live_members()? {
                                Err(cause)
                            } else {
                                Ok(())
                            };
                        }
                        Err(cause) => return Err(cause),
                    }
                }
                Err(cause) => return Err(cause),
            }
            // Linux can still deliver a group signal to zombies, including our
            // unreaped leader. Wait for live members only.
            #[cfg(target_os = "linux")]
            if !self.has_live_members()? {
                return Ok(());
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "live processes remained after group KILL",
                ));
            }
            std::thread::sleep(TICK.min(left));
        }
    }

    #[cfg(target_os = "macos")]
    #[allow(
        unsafe_code,
        reason = "verify a macOS group contains no live member after EPERM"
    )]
    fn has_live_members(self) -> io::Result<bool> {
        let mut capacity = 32;
        loop {
            let size = libc::c_int::try_from(capacity * size_of::<libc::pid_t>())
                .map_err(|cause| io::Error::new(io::ErrorKind::InvalidData, cause))?;
            let mut pids = vec![0; capacity];
            // SAFETY: The buffer holds `size` bytes. cm still owns the unreaped
            // group leader, which is included even if it is a zombie.
            let count = unsafe { libc::proc_listpgrppids(self.0, pids.as_mut_ptr().cast(), size) };
            if count <= 0 {
                return Err(io::Error::last_os_error());
            }
            for pid in pids.into_iter().take(count as usize) {
                let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
                let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
                // SAFETY: The buffer can hold one proc_bsdinfo. A zero arg asks
                // for live processes only. A full return initializes the buffer.
                let read = unsafe {
                    libc::proc_pidinfo(
                        pid,
                        libc::PROC_PIDTBSDINFO,
                        0,
                        info.as_mut_ptr().cast(),
                        size,
                    )
                };
                if read == size {
                    // SAFETY: proc_pidinfo wrote the full record. Check the PGID
                    // in case a PID was reused after taking the snapshot.
                    if unsafe { info.assume_init() }.pbi_pgid == self.0 as u32 {
                        return Ok(true);
                    }
                    continue;
                }
                let cause = io::Error::last_os_error();
                if cause.raw_os_error() != Some(libc::ESRCH) {
                    return Err(cause);
                }
            }
            if (count as usize) < capacity {
                return Ok(false);
            }
            capacity *= 2;
        }
    }

    #[cfg(target_os = "linux")]
    fn has_live_members(self) -> io::Result<bool> {
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            if !entry
                .file_name()
                .as_encoded_bytes()
                .iter()
                .all(u8::is_ascii_digit)
            {
                continue;
            }
            let stat = match std::fs::read(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(cause) if cause.kind() == io::ErrorKind::NotFound => continue,
                Err(cause) => return Err(cause),
            };
            // The process name may contain spaces or parentheses. After its last
            // closing parenthesis, stat contains state, parent PID and group ID.
            let Some(fields) = stat.rsplit(|byte| *byte == b')').next() else {
                continue;
            };
            let mut fields = fields.split(|byte| *byte == b' ').skip(1);
            let state = fields.next();
            let group = fields
                .nth(1)
                .and_then(|bytes| std::str::from_utf8(bytes).ok());
            if !matches!(state, Some(b"Z" | b"X"))
                && group.and_then(|group| group.parse::<libc::pid_t>().ok()) == Some(self.0)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;
