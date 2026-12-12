//! Starts short-lived tools and owns their pipes and process groups until they finish.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

mod sample;
use sample::{Detail, Sample};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Local,
    Network,
    Probe,
    Gauge,
}

impl Class {
    fn limits(self, shorter: Shorter) -> Timing {
        let (stall, ceiling) = match self {
            Self::Local => (15, 60),
            Self::Network => (60, 600),
            Self::Probe => (5, 10),
            Self::Gauge => (20, 30),
        };
        let stall = Duration::from_secs(stall);
        let ceiling = Duration::from_secs(ceiling);
        let stall = shorter.stall.map_or(stall, |value| value.min(stall));
        let ceiling = shorter.ceiling.map_or(ceiling, |value| value.min(ceiling));
        let interval = shorter.sample_every.unwrap_or(SAMPLE_EVERY);
        // Shorten the interval along with the stall window. Keep the runner's
        // existing tick as the fastest sampling rate, even for zero.
        let sample_every = interval.min(SAMPLE_EVERY).min(stall / 2).max(TICK);
        Timing {
            stall,
            ceiling,
            sample_every,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Shorter {
    pub(crate) stall: Option<Duration>,
    pub(crate) ceiling: Option<Duration>,
    pub(crate) sample_every: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Timing {
    stall: Duration,
    ceiling: Duration,
    sample_every: Duration,
}

impl Timing {
    fn sample_detail(self) -> Detail {
        // A scheduler can update CPU accounting less often than a very short
        // stall window. Check for runnable work in that case too.
        if self.stall <= Duration::from_millis(20) && !self.stall.is_zero() {
            Detail::Scheduling
        } else {
            Detail::Counters
        }
    }
}

pub(crate) enum Mode<'a> {
    Run {
        class: Class,
        shorter: Shorter,
        stdin: Option<&'a [u8]>,
    },
}

impl Mode<'_> {
    pub(crate) fn run(class: Class) -> Self {
        Self::Run {
            class,
            shorter: Shorter::default(),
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

    /// `shown` is the caller's command and arguments, with any credentials omitted.
    #[allow(
        clippy::disallowed_methods,
        reason = "construct commands at the process owner"
    )]
    pub(crate) fn start(&self, shown: &str, mode: Mode<'_>) -> Result<Output, Failure> {
        let Mode::Run {
            class,
            shorter,
            stdin,
        } = mode;
        let timing = class.limits(shorter);
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .process_group(0)
            .stdin(if stdin.is_some_and(|bytes| !bytes.is_empty()) {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = &self.dir {
            command.current_dir(dir);
        }
        for (key, value) in &self.env {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let began = Instant::now();
        let mut child = command.spawn().map_err(|cause| Failure::CouldNotStart {
            command: shown.to_owned(),
            cause,
        })?;
        run(&mut child, shown, class, timing, stdin, began, |group| {
            Sample::group(group, timing.sample_detail())
        })
    }
}

fn run(
    child: &mut Child,
    shown: &str,
    class: Class,
    timing: Timing,
    stdin: Option<&[u8]>,
    began: Instant,
    sample: impl FnMut(libc::pid_t) -> io::Result<Sample>,
) -> Result<Output, Failure> {
    let end = if timing.ceiling.is_zero() {
        Ok(Collected::TimedOut {
            clock: Clock::Ceiling,
            last_sample: None,
            status: None,
            stderr: Vec::new(),
        })
    } else {
        collect(child, stdin.unwrap_or_default(), timing, began, sample)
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
        Ok(Collected::TimedOut {
            clock,
            last_sample,
            status,
            stderr,
        }) => Err(Failure::TimedOut {
            command: shown.to_owned(),
            timeout: Timeout {
                class,
                clock,
                limit: match clock {
                    Clock::Stall => timing.stall,
                    Clock::Ceiling => timing.ceiling,
                },
                last_sample: last_sample.map(Box::new),
            },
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clock {
    Stall,
    Ceiling,
}

#[derive(Debug)]
pub(crate) struct Timeout {
    class: Class,
    clock: Clock,
    limit: Duration,
    last_sample: Option<Box<Sample>>,
}

impl fmt::Display for Timeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let clock = match self.clock {
            Clock::Stall => "stall window",
            Clock::Ceiling => "ceiling",
        };
        write!(
            f,
            "timed out at the {clock} of {:?} ({:?}); ",
            self.limit, self.class
        )?;
        match &self.last_sample {
            Some(sample) => write!(f, "last sample saw {sample}"),
            None => f.write_str("no group sample available"),
        }
    }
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
        timeout: Timeout,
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
        format!("{program}: {self}")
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
                timeout,
                status,
                cleanup,
                ..
            } => {
                write!(f, "{timeout}")?;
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
const SAMPLE_EVERY: Duration = Duration::from_millis(250);
const GRACE: Duration = Duration::from_secs(5);
const REAP: Duration = Duration::from_secs(1);

enum Collected {
    Complete(Output, Option<io::Error>),
    TimedOut {
        clock: Clock,
        last_sample: Option<Sample>,
        status: Option<ExitStatus>,
        stderr: Vec<u8>,
    },
}

enum Stall {
    Sampling {
        idle_since: Instant,
        next_sample: Instant,
        last: Option<(Instant, Sample)>,
    },
    Disabled(Option<Sample>),
}

impl Stall {
    fn sample(
        &mut self,
        timing: Timing,
        progress: bool,
        sample: impl FnOnce() -> io::Result<Sample>,
    ) -> Option<Instant> {
        let Self::Sampling {
            idle_since,
            next_sample,
            last,
        } = self
        else {
            return None;
        };
        let now = Instant::now();
        if progress {
            *idle_since = now;
        }
        // Take a fresh sample before declaring a stall, even if the next
        // periodic one is later. A failure here also disables the stall.
        if now >= (*next_sample).min(*idle_since + timing.stall) {
            match sample() {
                Ok(current) => {
                    let observed = Instant::now();
                    if last.as_ref().is_none_or(|(before, previous)| {
                        // A sample taken just before the stall may cover a
                        // fraction of a period. A single poll wake-up in
                        // that fraction must still meet the CPU threshold.
                        let elapsed = observed.duration_since(*before).max(timing.sample_every);
                        current.progressed(previous, elapsed)
                    }) {
                        *idle_since = observed;
                    }
                    *next_sample = observed + timing.sample_every;
                    *last = Some((observed, current));
                }
                Err(cause) => {
                    // A closed stderr must not prevent the run reaching its ceiling.
                    let _ = writeln!(
                        io::stderr(),
                        "cm: process group sampling failed; using the ceiling: {cause}"
                    );
                    *self = Self::Disabled(last.take().map(|(_, sample)| sample));
                    return None;
                }
            }
        }
        Some(*idle_since + timing.stall)
    }

    fn last(self) -> Option<Sample> {
        match self {
            Self::Sampling { last, .. } => last.map(|(_, sample)| sample),
            Self::Disabled(last) => last,
        }
    }
}

fn collect(
    child: &mut Child,
    mut input: &[u8],
    timing: Timing,
    began: Instant,
    mut sample: impl FnMut(libc::pid_t) -> io::Result<Sample>,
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
    let ceiling_at = began + timing.ceiling;
    let mut stall = Stall::Sampling {
        idle_since: began,
        // Sample on the first pass so CPU spent before the first periodic
        // sample can renew the stall window.
        next_sample: began,
        last: None,
    };
    let group = child.id() as libc::pid_t;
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
        let stall_at = if Instant::now() < ceiling_at {
            stall.sample(timing, progress, || sample(group))
        } else {
            None
        };
        let now = Instant::now();
        let clock = if now >= ceiling_at {
            Some(Clock::Ceiling)
        } else if stall_at.is_some_and(|end| now >= end) {
            Some(Clock::Stall)
        } else {
            None
        };
        if let Some(clock) = clock {
            return Ok(Collected::TimedOut {
                clock,
                last_sample: stall.last(),
                status,
                stderr,
            });
        }
        if !progress {
            let end = stall_at.map_or(ceiling_at, |end| end.min(ceiling_at));
            let left = end.saturating_duration_since(now);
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
        Ok(0) => {
            *pipe = None;
            Ok(false)
        }
        Ok(n) => {
            out.extend_from_slice(&bytes[..n]);
            Ok(true)
        }
        Err(e) if pending(&e) => Ok(false),
        Err(e) => Err(e),
    }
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
