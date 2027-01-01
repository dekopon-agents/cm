//! Starts cm's tools, supervised harnesses and detached workers.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::error::Error;

pub(crate) mod leftovers;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Local,
    Network,
    Probe,
    /// Several reads share the time left in one probe.
    Until(Instant),
    Gauge,
}

impl Class {
    fn bound(self) -> Duration {
        Duration::from_secs(match self {
            Self::Local => 60,
            Self::Network => 600,
            Self::Probe => 10,
            Self::Until(end) => return end.saturating_duration_since(Instant::now()),
            #[cfg(debug_assertions)]
            Self::Gauge if std::env::var_os("CM_TEST_SHORT_GAUGE").is_some() => 2,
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

#[derive(Clone, Copy)]
pub(crate) enum BaseEnv {
    Inherit,
    Empty,
}

#[derive(Clone)]
pub(crate) struct Spec {
    program: OsString,
    args: Vec<OsString>,
    base: BaseEnv,
    env: Vec<(OsString, Option<OsString>)>,
    dir: Option<PathBuf>,
    quiet_stderr: bool,
}

#[allow(
    clippy::disallowed_methods,
    reason = "construct and start commands here"
)]
impl Spec {
    pub(crate) fn new(program: impl Into<OsString>) -> Self {
        Self::with_env(program, BaseEnv::Inherit)
    }

    pub(crate) fn with_env(program: impl Into<OsString>, base: BaseEnv) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            base,
            env: Vec::new(),
            dir: None,
            quiet_stderr: false,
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

    pub(crate) fn silence_stderr(&mut self) {
        self.quiet_stderr = true;
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        if self.quiet_stderr {
            command.stderr(Stdio::null());
        }
        if let Some(dir) = &self.dir {
            command.current_dir(dir);
        }
        if matches!(self.base, BaseEnv::Empty) {
            command.env_clear();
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
        self.start_until(shown, mode, &AtomicBool::new(false))
    }

    pub(crate) fn start_until(
        &self,
        shown: &str,
        mode: Mode<'_>,
        cancelled: &AtomicBool,
    ) -> Result<Output, Failure> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(Failure::CouldNotStart {
                command: shown.to_owned(),
                cause: io::ErrorKind::Interrupted.into(),
            });
        }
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
        let mut child = Tool::start(command).map_err(|cause| Failure::CouldNotStart {
            command: shown.to_owned(),
            cause,
        })?;
        run(&mut child.0, shown, limit, stdin, began, cancelled)
    }

    pub(crate) fn exec(&self) -> io::Error {
        self.command().exec()
    }

    /// The loop may exit while the worker runs. Leave its status for reap_detached:
    /// dropping a Tokio child would let the runtime reap it before the loop sees the exit.
    pub(crate) fn detached(&self, out: File, err: File) -> io::Result<u32> {
        let mut command = self.command();
        command.stdin(Stdio::null()).stdout(out).stderr(err);
        Ok(spawn_detached(command)?.id())
    }

    /// A long-lived interactive program. Keep stdin open even with no caller's tty.
    /// The group watcher also owns cleanup if cm itself is killed.
    pub(crate) fn terminal(&self) -> io::Result<Terminal> {
        let (master, slave) = terminal_pair()?;
        let (watch, group) = Watcher::start(self.base)?;
        let mut command = self.command();
        command
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        watch.arm(&mut command, group)?;
        let child = command.spawn()?;
        Ok(Terminal {
            master,
            child,
            watch,
            group,
        })
    }

    /// With a `run`, what the command leaves running in any group ends when it does.
    pub(crate) fn supervised(
        &mut self,
        shown: &str,
        run: Option<leftovers::Run>,
        authorize: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Supervised, Error> {
        let (watch, group) = Watcher::start(self.base)
            .map_err(|cause| tool_error("the process group's watcher", cause))?;
        if let Some(run) = &run {
            run.mark(self);
        }
        let mut command = self.command();
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        watch
            .arm(&mut command, group)
            .map_err(|cause| tool_error(shown, cause))?;
        authorize()?;
        let child = command.spawn().map_err(|cause| tool_error(shown, cause))?;
        Ok(Supervised {
            child,
            watch,
            group,
            left: run.map(|run| leftovers::Watch::new(run, group)),
        })
    }
}

/// A terminal interrupt between fork and setpgid belongs to the loop alone.
#[allow(
    unsafe_code,
    clippy::disallowed_methods,
    reason = "protect the detached worker until it leaves the loop's group"
)]
fn spawn_detached(mut command: Command) -> io::Result<Child> {
    // Block only on the spawning thread so the child inherits the block from
    // birth. The loop still receives its SIGINT, at latest when we restore.
    // SAFETY: Both sets have storage for a sigset_t. The child hook runs after
    // std sets the process group and uses only async-signal-safe operations.
    unsafe {
        let mut interrupt = std::mem::zeroed();
        let mut previous = std::mem::zeroed();
        if libc::sigemptyset(&mut interrupt) == -1
            || libc::sigaddset(&mut interrupt, libc::SIGINT) == -1
        {
            return Err(io::Error::last_os_error());
        }
        let error = libc::pthread_sigmask(libc::SIG_BLOCK, &interrupt, &mut previous);
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        let restore = move || {
            let error = libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
            match error {
                0 => Ok(()),
                _ => Err(io::Error::from_raw_os_error(error)),
            }
        };
        command.process_group(0).pre_exec(move || {
            // Ignoring SIGINT discards a pending group interrupt. Undo the
            // ignore before unblocking because SIG_IGN survives exec.
            if libc::signal(libc::SIGINT, libc::SIG_IGN) == libc::SIG_ERR
                || libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR
            {
                return Err(io::Error::last_os_error());
            }
            restore()
        });
        let child = command.spawn();
        if let Err(cause) = restore() {
            // Never report a successful launch as a failed spawn.
            eprintln!("cm run: restoring the signal mask after agent launch: {cause}");
        }
        child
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

pub(crate) struct Terminal {
    master: File,
    child: Child,
    watch: Watcher,
    group: ProcessGroup,
}

impl Terminal {
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    pub(crate) fn drain(&mut self, mut observe: impl FnMut(&[u8])) -> io::Result<()> {
        let mut bytes = [0; 8192];
        // Give the supervisor a turn even if output never stops.
        for _ in 0..64 {
            match self.master.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => observe(&bytes[..n]),
                Err(e) if pending(&e) || e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub(crate) fn terminate(&self) -> io::Result<()> {
        self.group.reach(Signal::Term).map(drop)
    }

    /// Keep the group reserved until the last live process is gone.
    pub(crate) fn finish(&mut self, force: bool) -> io::Result<Option<ExitStatus>> {
        if !force && peek(&self.child)?.is_none() {
            return Ok(None);
        }
        self.watch.shutdown()?;
        reap_before(&mut self.child, Instant::now() + REAP).map(Some)
    }
}

#[allow(
    unsafe_code,
    reason = "open a pseudo-terminal for an interactive child"
)]
fn terminal_pair() -> io::Result<(File, File)> {
    use std::os::fd::FromRawFd;
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 48,
        ws_col: 180,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty writes two distinct owned descriptors on success. No
    // name or termios buffer is requested. Only stdio duplicates survive exec.
    unsafe {
        if libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        ) == -1
        {
            return Err(io::Error::last_os_error());
        }
        let pair = (File::from_raw_fd(master), File::from_raw_fd(slave));
        for fd in [master, slave] {
            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        nonblocking(pair.0.as_fd())?;
        Ok(pair)
    }
}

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
    fn start(base: BaseEnv) -> io::Result<(Self, ProcessGroup)> {
        let mut leader = Spec::with_env("/bin/cat", base)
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
                Spec::with_env("/bin/sh", base)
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
        #[cfg(test)]
        let orphan_fixture = std::env::var_os(tests::HARNESS_MARKER).is_some();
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
                    // In the fixture, reporting the error to the dead owner makes
                    // std abort on EPIPE. A core dump can outlast the test's wait.
                    #[cfg(test)]
                    if orphan_fixture {
                        libc::_exit(libc::ECANCELED);
                    }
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

pub(crate) struct Supervised {
    child: Child,
    watch: Watcher,
    group: ProcessGroup,
    left: Option<leftovers::Watch>,
}

pub(crate) enum Ran {
    Exited(ExitStatus),
    Cut { cutoff: u64, program: String },
    Cancelled,
}

pub(crate) enum HarnessOutput<'a> {
    Bytes(&'a [u8]),
    Cutoff,
}

const HARNESS_TICK: Duration = Duration::from_millis(20);

/// An empty trigger advances straight to the cutoff. Otherwise it gives a Unix time.
#[cfg(debug_assertions)]
fn lease_clock(trigger: Option<&Path>, cutoff: u64) -> io::Result<Option<u64>> {
    let Some(path) = trigger else { return Ok(None) };
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut time = String::new();
    file.take(21).read_to_string(&mut time)?;
    if time.is_empty() {
        Ok(Some(cutoff))
    } else {
        time.parse().map(Some).map_err(io::Error::other)
    }
}

impl Supervised {
    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// A visible command exit wins over a coincident cutoff. Once cut, the watcher
    /// stays armed through the grace even if the command exits before its descendants.
    /// Returns when the command ended and when its output was to have drained as well.
    pub(crate) fn wait(
        self,
        shown: &str,
        cutoff: Option<u64>,
        cancellation: Option<&Path>,
        drain: Duration,
        mut output: impl FnMut(HarnessOutput<'_>),
    ) -> Result<(Ran, Instant, Instant), Error> {
        let Self {
            mut child,
            mut watch,
            group,
            mut left,
        } = self;
        let mut stdout = HarnessPipe(child.stdout.take());
        #[cfg(debug_assertions)]
        let trigger = std::env::var_os("CM_TEST_LEASE_CUTOFF").map(PathBuf::from);
        #[cfg(debug_assertions)]
        let mut checked = None;
        let observed = (|| {
            if let Some(pipe) = stdout.0.as_ref() {
                nonblocking(pipe.as_fd())?;
            }
            loop {
                if let Some(left) = &mut left {
                    left.look();
                }
                if let Some(path) = cancellation
                    && path.try_exists()?
                {
                    break Ok(Ran::Cancelled);
                }
                if let Some(status) = peek(&child)? {
                    break Ok(Ran::Exited(status));
                }
                if let Some(cutoff) = cutoff {
                    let now = crate::tokens::now();
                    #[cfg(debug_assertions)]
                    let step = lease_clock(trigger.as_deref(), cutoff)?;
                    #[cfg(debug_assertions)]
                    let now = step.map_or(now, |at| now.max(at));
                    if now >= cutoff {
                        break Ok(Ran::Cut {
                            cutoff,
                            program: shown.to_owned(),
                        });
                    }
                    #[cfg(debug_assertions)]
                    if step.is_some() && step != checked {
                        checked = step;
                        eprintln!("checked lease at {now}");
                    }
                }
                if stdout.forward(usize::MAX, &mut output) == 0 {
                    std::thread::sleep(HARNESS_TICK);
                }
            }
        })();
        if matches!(observed, Ok(Ran::Cut { .. } | Ran::Cancelled)) {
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
            if let Some(left) = &mut left {
                left.look_now();
            }
            if let Err(cause) = group.signal(Signal::Term)
                && cause.raw_os_error() != Some(libc::ESRCH)
            {
                let signal = Signal::Term;
                eprintln!("cm work: {}", CleanupError::SentSignal { signal, cause });
            }
            let grace_end = Instant::now() + grace();
            let mut unread = queued;
            while unread > 0 {
                let count = stdout.forward(unread, &mut output);
                if count == 0 {
                    break;
                }
                unread -= count;
            }
            output(HarnessOutput::Cutoff);
            stdout.drain(grace_end, true, &mut output);
        }
        let ended = Instant::now();
        if let Some(left) = &mut left {
            left.count([child.id() as libc::pid_t, group.0]);
        }
        let cleanup = watch.shutdown();
        if let Err(cause) = &cleanup {
            eprintln!("cm work: cleaning up the process group: {cause}");
            if let Err(cause) = child.kill() {
                eprintln!("cm work: stopping the harness: {cause}");
            }
        }
        let reaped = reap_before(&mut child, Instant::now() + REAP);
        if let Some(left) = left {
            left.end(cleanup.is_ok() && reaped.is_ok());
        }
        let drain_end = Instant::now() + drain;
        match observed {
            Ok(ran) => {
                reaped.map_err(|cause| tool_error(shown, cause))?;
                cleanup.map_err(|cause| tool_error(shown, cause))?;
                stdout.drain(drain_end, false, &mut output);
                Ok((ran, ended, drain_end))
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

struct HarnessPipe(Option<ChildStdout>);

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
                    eprintln!("cm work: reading the agent's stdout: {cause}");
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
    cancelled: &AtomicBool,
) -> Result<Output, Failure> {
    let Limit::Run { effective, .. } = limit;
    let end = if effective.is_zero() {
        Ok(Collected::TimedOut {
            status: None,
            stderr: Vec::new(),
        })
    } else {
        collect(
            child,
            stdin.unwrap_or_default(),
            began + effective,
            cancelled,
        )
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
    CheckedGroup {
        signal: Signal,
        cause: io::Error,
    },
    SentSignal {
        signal: Signal,
        cause: io::Error,
    },
    Sweeping(io::Error),
    Reaping(io::Error),
    Looking(io::Error),
    StillRunning {
        left: usize,
        cause: Option<io::Error>,
    },
}

impl fmt::Display for CleanupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CheckedGroup { signal, cause } => {
                write!(f, "checking group before {signal:?}: {cause}")
            }
            Self::SentSignal { signal, cause } => write!(f, "sending {signal:?} to group: {cause}"),
            Self::Sweeping(cause) => write!(f, "stopping group with KILL: {cause}"),
            Self::Reaping(cause) => write!(f, "reaping child: {cause}"),
            Self::Looking(cause) => write!(f, "looking for what the agent left: {cause}"),
            Self::StillRunning { left, cause } => {
                write!(f, "{left} the agent left still running after KILL")?;
                cause.iter().try_for_each(|cause| write!(f, ": {cause}"))
            }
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

/// How long a group has between TERM and KILL. Only a debug build, which the tests run, reads
/// `CM_TEST_GRACE_MS`. This binary's own tests share one environment, so each sets it for its
/// own thread instead.
fn grace() -> Duration {
    #[cfg(test)]
    if let Some(grace) = tests::GRACE_HERE.get() {
        return grace;
    }
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CM_TEST_GRACE_MS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    GRACE
}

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
    cancelled: &AtomicBool,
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
        if cancelled.load(Ordering::Relaxed) {
            return Err((Step::Waiting, io::ErrorKind::Interrupted.into()));
        }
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
    let Some(group) = owned_group(child, Signal::Term, &mut errors) else {
        return errors;
    };
    if let Err(cause) = group.reach(Signal::Term) {
        errors.push(CleanupError::SentSignal {
            signal: Signal::Term,
            cause,
        });
    }
    std::thread::sleep(grace());
    let Some(group) = owned_group(child, Signal::Kill, &mut errors) else {
        return errors;
    };
    let until = Instant::now() + REAP;
    if let Err(cause) = group.sweep(until) {
        errors.push(CleanupError::Sweeping(cause));
    }
    if let Err(cause) = reap_before(child, until) {
        errors.push(CleanupError::Reaping(cause));
    }
    errors
}

/// The leader's unreaped PID reserves the group ID. Even if it is already a zombie,
/// signal its group before reaping it. SIGCHLD is reset before cm starts any child.
fn owned_group(
    child: &Child,
    signal: Signal,
    errors: &mut Vec<CleanupError>,
) -> Option<ProcessGroup> {
    if let Err(cause) = peek(child) {
        let owned = cause.raw_os_error() != Some(libc::ECHILD);
        errors.push(CleanupError::CheckedGroup { signal, cause });
        if !owned {
            return None;
        }
    }
    Some(ProcessGroup(child.id() as libc::pid_t))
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

/// Whether a process has this id. One this user cannot signal counts, and so does an exited
/// one its parent has not reaped.
#[allow(unsafe_code, reason = "ask whether a process exists")]
pub(crate) fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: Signal 0 checks for the process and delivers nothing.
    let sent = unsafe { libc::kill(pid, 0) };
    sent == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub(crate) struct Workers {
    pub(crate) running: bool,
    pub(crate) ended: bool,
}

// A sweep can run tools while the loop reaps workers, including workers it
// inherited over exec. Publish each PID under the same lock as the spawn,
// so even a tool that exits immediately keeps its status for its owner.
static TOOLS: LazyLock<watch::Sender<BTreeSet<u32>>> =
    LazyLock::new(|| watch::Sender::new(BTreeSet::new()));

struct Tool(Child);

impl Tool {
    #[allow(
        clippy::disallowed_methods,
        reason = "start a tool under the reaper lock"
    )]
    fn start(mut command: Command) -> io::Result<Self> {
        let mut started = Err(io::ErrorKind::Interrupted.into());
        TOOLS.send_modify(|tools| {
            started = command.spawn().map(|child| {
                tools.insert(child.id());
                Self(child)
            });
        });
        started
    }
}

impl Drop for Tool {
    fn drop(&mut self) {
        TOOLS.send_modify(|tools| {
            tools.remove(&self.0.id());
        });
    }
}

/// A tool exit can hide a simultaneous worker exit from waitid. Look again
/// when the tool's owner has reaped it, even if SIGCHLD was coalesced.
pub(crate) fn tools() -> watch::Receiver<BTreeSet<u32>> {
    TOOLS.subscribe()
}

#[allow(unsafe_code, reason = "reap detached workers")]
pub(crate) fn reap_detached() -> io::Result<Workers> {
    let mut ended = false;
    loop {
        let tools = TOOLS.borrow();
        let pid = match peek_exit(None) {
            Ok(Some((pid, _))) if !tools.contains(&(pid as u32)) => pid,
            Ok(_) => {
                return Ok(Workers {
                    running: true,
                    ended,
                });
            }
            Err(cause) if cause.raw_os_error() == Some(libc::ECHILD) => {
                return Ok(Workers {
                    running: false,
                    ended,
                });
            }
            Err(cause) if cause.kind() == io::ErrorKind::Interrupted => continue,
            Err(cause) => return Err(cause),
        };
        // SAFETY: Only this loop reaps workers. No other PID is eligible.
        match unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } {
            -1 => {
                let cause = io::Error::last_os_error();
                if cause.kind() != io::ErrorKind::Interrupted {
                    return Err(cause);
                }
            }
            0 => {
                return Ok(Workers {
                    running: true,
                    ended,
                });
            }
            _ => ended = true,
        }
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

fn peek(child: &Child) -> io::Result<Option<ExitStatus>> {
    Ok(peek_exit(Some(child))?.map(|(_, status)| status))
}

/// None selects any child, including detached workers inherited over exec.
#[allow(
    unsafe_code,
    reason = "observe an exit while keeping the leader unreaped"
)]
fn peek_exit(child: Option<&Child>) -> io::Result<Option<(libc::pid_t, ExitStatus)>> {
    let (which, id) = match child {
        Some(child) => (libc::P_PID, child.id() as libc::id_t),
        None => (libc::P_ALL, 0),
    };
    // SAFETY: siginfo_t is plain C data, zeroed so si_pid is zero if no status is
    // written. waitid has writable storage for the whole record. With WEXITED and
    // a nonzero si_pid the record contains an exit or termination status.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(
            which,
            id,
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
        Ok(Some((info.si_pid(), ExitStatus::from_raw(raw))))
    }
}

/// Sort a group signal's answer: true if it was sent, false if nothing live is there to get
/// it. An error stands only while a member lives or `live` cannot tell.
fn reached(
    send: impl Fn() -> io::Result<()>,
    live: impl Fn() -> io::Result<bool>,
) -> io::Result<bool> {
    let sent = || match send() {
        Ok(()) => Ok(true),
        Err(cause) if cause.raw_os_error() == Some(libc::ESRCH) => Ok(false),
        // macOS returns EPERM for a zombie-only group as well as for a process we cannot
        // signal.
        Err(cause) if cfg!(target_os = "macos") && cause.raw_os_error() == Some(libc::EPERM) => {
            match live() {
                Ok(true) => Err(cause),
                Ok(false) => Ok(false),
                Err(unknown) => Err(io::Error::other(format!(
                    "{cause}; looking for live members: {unknown}"
                ))),
            }
        }
        Err(cause) => Err(cause),
    };
    match sent() {
        // A fork may have appeared between the signal and the look at the group.
        Err(cause) if cause.raw_os_error() == Some(libc::EPERM) => sent(),
        answer => answer,
    }
}

#[derive(Clone, Copy)]
struct ProcessGroup(libc::pid_t);

impl ProcessGroup {
    #[allow(unsafe_code, reason = "signal every member of an owned process group")]
    fn signal(self, signal: Signal) -> io::Result<()> {
        let number = match signal {
            Signal::Term => libc::SIGTERM,
            #[cfg(test)]
            Signal::Kill if tests::delay_kill() => 0,
            Signal::Kill => libc::SIGKILL,
        };
        // SAFETY: The group ID is a positive leader PID reserved by its parent.
        if unsafe { libc::kill(-self.0, number) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Signal the group's live members. False if it has none left.
    fn reach(self, signal: Signal) -> io::Result<bool> {
        reached(|| self.signal(signal), || self.has_live_members())
    }

    fn sweep(self, until: Instant) -> io::Result<()> {
        // A KILL can race with a member forking. Keep the leader unreaped
        // to reserve this ID while sweeping from outside the group.
        loop {
            if !self.reach(Signal::Kill)? {
                return Ok(());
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

    fn has_live_members(self) -> io::Result<bool> {
        for pid in self.members()? {
            // Check the group in case a PID was reused after taking the snapshot.
            if leftovers::Process::read(pid)?.is_some_and(|process| process.group == self.0) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Zombies too, and on Linux every process there is.
    #[cfg(target_os = "linux")]
    fn members(self) -> io::Result<Vec<libc::pid_t>> {
        leftovers::pids()
    }

    #[cfg(target_os = "macos")]
    #[allow(unsafe_code, reason = "list a macOS group's members")]
    fn members(self) -> io::Result<Vec<libc::pid_t>> {
        // SAFETY: The buffer holds `size` bytes. cm still owns the unreaped
        // group leader, which is included even if it is a zombie.
        leftovers::listed(32, |buffer, size| unsafe {
            libc::proc_listpgrppids(self.0, buffer, size)
        })
    }
}

/// Reading `/proc/<pid>/stat`: the process was gone before the open, or before the read.
#[cfg(any(target_os = "linux", test))]
fn ended(cause: &io::Error) -> bool {
    cause.kind() == io::ErrorKind::NotFound || cause.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(test)]
mod tests;
