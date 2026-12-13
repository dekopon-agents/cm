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

mod sample;
use sample::{Detail, Sample};
use crate::error::Error;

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
        let timing = class.limits(shorter);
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
        run(&mut child, shown, class, timing, stdin, began, |group| {
            Sample::group(group, timing.sample_detail())
        })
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
        let (watch, group) =
            Watcher::start().map_err(|cause| tool_error("the process group's watcher", cause))?;
        let mut command = self.command();
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let child = watch
            .arm(&mut command, group)
            .and_then(|()| command.spawn())
            .map_err(|cause| tool_error(shown, cause))?;
        Ok(Supervised {
            child,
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

pub(crate) struct Supervised {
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
    Cutoff,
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
            group,
        } = self;
        let mut stdout = HarnessPipe(child.stdout.take());
        let observed = (|| {
            if let Some(pipe) = stdout.0.as_ref() {
                nonblocking(pipe.as_fd())?;
            }
            loop {
                if let Some(status) = peek(&child)? {
                    break Ok(Ran::Exited(status));
                }
                if let Some(cutoff) = cutoff.filter(|&cutoff| crate::tokens::now() >= cutoff) {
                    break Ok(Ran::Cut {
                        cutoff,
                        program: shown.to_owned(),
                    });
                }
                if stdout.forward(usize::MAX, &mut output) == 0 {
                    std::thread::sleep(HARNESS_TICK);
                }
            }
        })();
        if matches!(observed, Ok(Ran::Cut { .. })) {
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
            if let Err(cause) = group.signal(Signal::Term)
                && cause.raw_os_error() != Some(libc::ESRCH)
            {
                let signal = Signal::Term;
                eprintln!("cm work: {}", CleanupError::SentSignal { signal, cause });
            }
            let grace_end = Instant::now() + GRACE;
            let mut left = queued;
            while left > 0 {
                let count = stdout.forward(left, &mut output);
                if count == 0 {
                    break;
                }
                left -= count;
            }
            output(HarnessOutput::Cutoff);
            stdout.drain(grace_end, true, &mut output);
        }
        let cleanup = watch.shutdown();
        if let Err(cause) = &cleanup {
            eprintln!("cm work: cleaning up the process group: {cause}");
            if let Err(cause) = child.kill() {
                eprintln!("cm work: stopping the harness: {cause}");
            }
        }
        let reaped = reap_before(&mut child, Instant::now() + REAP);
        let drain_end = Instant::now() + drain;
        match observed {
            Ok(ran) => {
                reaped.map_err(|cause| tool_error(shown, cause))?;
                cleanup.map_err(|cause| tool_error(shown, cause))?;
                stdout.drain(drain_end, false, &mut output);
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
const STARTUP_OBSERVATION: Duration = Duration::from_millis(100);
const PERMISSION_RETRY: Duration = Duration::from_millis(500);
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
        first_stall: Instant,
        next_sample: Instant,
        last: Option<Sample>,
        cpu: CpuWindow,
        denial: Option<SamplingDenial>,
    },
    Disabled(Option<Sample>),
}

enum StallCheck {
    Waiting(Option<Instant>),
    Expired,
}

struct SamplingDenial {
    first: io::Error,
    retry_until: Instant,
}

struct CpuWindow {
    began: Instant,
    ns: u128,
}

impl CpuWindow {
    fn observe(&mut self, ns: u128, observed: Instant, timing: Timing, stall_due: bool) -> bool {
        self.ns += ns;
        // Changing the sampling rate should not change the CPU share needed
        // for progress. Short stall windows must still see work before they end.
        let window = timing.stall.clamp(TICK, SAMPLE_EVERY);
        let elapsed = observed.duration_since(self.began);
        if elapsed < window && !stall_due {
            return false;
        }
        // A waiting subprocess can wake and use CPU without making progress.
        const CPU_PROGRESS_PERCENT: u128 = 5;
        let busy = self.ns * 100 >= elapsed.max(window).as_nanos() * CPU_PROGRESS_PERCENT;
        *self = Self {
            began: observed,
            ns: 0,
        };
        busy
    }
}

impl Stall {
    fn new(began: Instant, timing: Timing) -> Self {
        Self::Sampling {
            idle_since: began,
            // Exec has succeeded, but the program can still be loading or
            // waiting for its first time slice. This floor applies only on launch.
            first_stall: if timing.stall.is_zero() {
                began
            } else {
                Instant::now() + STARTUP_OBSERVATION
            },
            next_sample: began,
            last: None,
            cpu: CpuWindow { began, ns: 0 },
            denial: None,
        }
    }

    fn sample(
        &mut self,
        timing: Timing,
        progress: bool,
        sample: impl FnOnce() -> io::Result<Sample>,
    ) -> StallCheck {
        let Self::Sampling {
            idle_since,
            first_stall,
            next_sample,
            last,
            cpu,
            denial,
        } = self
        else {
            return StallCheck::Waiting(None);
        };
        let now = Instant::now();
        if progress {
            *idle_since = now;
        }
        let stall_at = (*idle_since + timing.stall).max(*first_stall);
        // A stall needs a fresh sample. While a read is being retried, a
        // past deadline must neither trigger a stall nor bypass the cadence.
        let due = if denial.is_some() {
            *next_sample
        } else {
            (*next_sample).min(stall_at)
        };
        if now < due {
            return StallCheck::Waiting(Some(due));
        }

        let result = sample();
        let observed = Instant::now();
        *next_sample = observed + timing.sample_every;
        match result {
            Ok(current) => {
                *denial = None;
                if let Some(previous) = last.as_ref() {
                    let activity = current.activity(previous);
                    if cpu.observe(activity.cpu_ns, observed, timing, observed >= stall_at)
                        || activity.immediate
                    {
                        *idle_since = observed;
                    }
                } else {
                    cpu.began = observed;
                    // If startup sampling was denied, one baseline alone
                    // cannot establish that the group has been idle.
                    *first_stall =
                        (*first_stall).max(observed + timing.sample_every.min(timing.stall));
                }
                *last = Some(current);
            }
            Err(cause) => {
                // In particular, Linux can temporarily deny /proc/pid/io
                // while a group member execs. Retry complete samples on
                // the normal cadence and keep the last good baseline.
                if cause.kind() == io::ErrorKind::PermissionDenied
                    && denial.as_ref().is_none_or(|d| observed < d.retry_until)
                {
                    denial.get_or_insert_with(|| SamplingDenial {
                        first: cause,
                        retry_until: observed + PERMISSION_RETRY,
                    });
                    return StallCheck::Waiting(Some(*next_sample));
                }
                sampling_failed(&cause, denial.as_ref());
                *self = Self::Disabled(last.take());
                return StallCheck::Waiting(None);
            }
        }
        let stall_at = (*idle_since + timing.stall).max(*first_stall);
        if observed >= stall_at {
            StallCheck::Expired
        } else {
            StallCheck::Waiting(Some((*next_sample).min(stall_at)))
        }
    }

    fn last(self) -> Option<Sample> {
        match self {
            Self::Sampling { last, denial, .. } => {
                if let Some(denial) = denial {
                    // The ceiling can arrive before the retry period is over.
                    sampling_failed(&denial.first, None);
                }
                last
            }
            Self::Disabled(last) => last,
        }
    }
}

fn sampling_failed(cause: &io::Error, denial: Option<&SamplingDenial>) {
    // There is nowhere else to report a closed stderr. It must not prevent
    // the run from reaching its ceiling.
    let prefix = "cm: process group sampling failed; using the ceiling";
    let cause = cause.to_string();
    let initial = denial
        .map(|denial| denial.first.to_string())
        .filter(|initial| initial != &cause);
    let _ = match initial {
        Some(initial) => writeln!(
            io::stderr(),
            "{prefix}: {cause} (initial denial: {initial})"
        ),
        None => writeln!(io::stderr(), "{prefix}: {cause}"),
    };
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
    let mut stall = Stall::new(began, timing);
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
        let stall_check = if Instant::now() < ceiling_at {
            stall.sample(timing, progress, || sample(group))
        } else {
            StallCheck::Waiting(None)
        };
        let now = Instant::now();
        let clock = if now >= ceiling_at {
            Some(Clock::Ceiling)
        } else if matches!(stall_check, StallCheck::Expired) {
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
        if !progress && let StallCheck::Waiting(next) = stall_check {
            let end = next.map_or(ceiling_at, |next| next.min(ceiling_at));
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
