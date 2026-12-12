//! Starts cm's tools, supervised harnesses and detached workers.

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use crate::error::Error;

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

#[derive(Clone)]
pub(crate) struct Spec {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, Option<OsString>)>,
    dir: Option<PathBuf>,
}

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

    #[allow(
        clippy::disallowed_methods,
        reason = "construct commands at the process owner"
    )]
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

    pub(crate) fn supervised(&self, shown: &str) -> Result<Supervised, Error> {
        let watch =
            Watcher::start().map_err(|cause| tool_error("the process group's watcher", cause))?;
        let mut command = self.command();
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let child = watch
            .arm(&mut command)
            .and_then(|()| command.spawn())
            .map_err(|cause| tool_error(shown, cause))?;
        Ok(Supervised { child, watch })
    }
}

/// The watcher is the group leader. It announces readiness after installing its signal
/// dispositions, then kills the group on EOF, including when the kernel closes cm's pipes.
const WATCH: &str = "trap '' HUP INT TERM && printf R || exit 1; read -r x; kill -s KILL 0";

struct Watcher(Child);

impl Watcher {
    fn start() -> io::Result<Self> {
        let mut watch = Self(
            Spec::new("/bin/sh")
                .args(["-c", WATCH])
                .command()
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?,
        );
        let mut ready = watch.0.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        let mut byte = [0];
        ready.read_exact(&mut byte)?;
        if byte != *b"R" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "watcher readiness",
            ));
        }
        Ok(watch)
    }

    #[allow(
        unsafe_code,
        reason = "authorize exec after joining the watched process group"
    )]
    fn arm(&self, command: &mut Command) -> io::Result<()> {
        let hold = self.0.stdin.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        let hold = hold.as_raw_fd();
        let owner = std::process::id() as libc::pid_t;
        // SAFETY: std sets the process group before this hook. `hold` is open during
        // spawn and close and getppid are async-signal-safe. The forked copy must close
        // its writer so the watcher's read can see cm die even before exec.
        unsafe {
            command
                .process_group(self.0.id() as libc::pid_t)
                .pre_exec(move || {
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

    fn signal(&self, signal: Signal) {
        if let Err(cause) = signal_group(&self.0, signal)
            && cause.raw_os_error() != Some(libc::ESRCH)
        {
            eprintln!("cm work: {}", CleanupError::SentSignal { signal, cause });
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // The unreaped watcher reserves the group ID. Kill the group before wait
        // reaps it and closes the writer, including on a failed startup.
        self.signal(Signal::Kill);
        if let Err(cause) = self.0.wait() {
            eprintln!("cm work: reaping the process group's watcher: {cause}");
        }
    }
}

pub(crate) struct Supervised {
    child: Child,
    watch: Watcher,
}

pub(crate) enum Ran {
    Exited(ExitStatus),
    Cut { cutoff: u64 },
}

impl Supervised {
    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// A visible command exit wins over a coincident cutoff. Once cut, the watcher
    /// stays armed through the grace even if the command exits before its descendants.
    pub(crate) fn wait(self, shown: &str, cutoff: Option<u64>) -> Result<Ran, Error> {
        let Self { mut child, watch } = self;
        let observed = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(Ran::Exited(status)),
                Err(cause) => break Err(cause),
                Ok(None) => {}
            }
            if let Some(cutoff) = cutoff.filter(|&cutoff| crate::tokens::now() >= cutoff) {
                break Ok(Ran::Cut { cutoff });
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if matches!(observed, Ok(Ran::Cut { .. })) {
            watch.signal(Signal::Term);
            std::thread::sleep(GRACE);
        }
        drop(watch);
        let reaped = child.wait();
        match observed {
            Ok(ran) => reaped
                .map(|_| ran)
                .map_err(|cause| tool_error(shown, cause)),
            Err(cause) => {
                if let Err(reap) = reaped {
                    eprintln!("cm work: {}", CleanupError::Reaping(reap));
                }
                Err(tool_error(shown, cause))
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

#[allow(
    unsafe_code,
    reason = "signal the process group rather than its leader"
)]
fn signal_group(child: &Child, signal: Signal) -> io::Result<()> {
    let signal = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: A child PID is a positive pid_t, and this leader has not been reaped.
    // The negative value names its process group.
    if unsafe { libc::kill(-(child.id() as libc::pid_t), signal) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
