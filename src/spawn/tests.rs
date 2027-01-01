use std::path::Path;

use super::*;
use crate::error::Error;

const SHORT: Duration = Duration::from_secs(1);

/// A grace in which the group has nothing to do.
const BRIEF: Duration = Duration::from_millis(200);
/// A grace in which a child has to run its TERM handler, on a machine with every core busy. The
/// handler starts no process: there, that alone can take longer.
const HANDLED: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
enum DelayKill {
    Once,
    Always,
}

thread_local! {
    /// The grace of the runs a test starts on this thread. A test that checks that a run did not
    /// wait for the grace leaves the real one, so that waiting would show.
    pub(super) static GRACE_HERE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    static DELAY_KILL: std::cell::Cell<Option<DelayKill>> = const { std::cell::Cell::new(None) };
}

// Signal zero gives the caller a successful kill while a real group member still runs.
pub(super) fn delay_kill() -> bool {
    let delay = DELAY_KILL.get();
    if matches!(delay, Some(DelayKill::Once)) {
        DELAY_KILL.set(None);
    }
    delay.is_some()
}

fn brief_grace() {
    GRACE_HERE.set(Some(BRIEF));
}

fn options(shorter: Duration, stdin: Option<&[u8]>) -> Mode<'_> {
    Mode::Run {
        class: Class::Probe,
        shorter: Some(shorter),
        stdin,
    }
}

fn shell(script: &str) -> Spec {
    let mut spec = Spec::new("/bin/sh");
    spec.args(["-c", script]);
    spec
}

/// Treat zombies as dead. A killed grandchild can still have an entry on Linux until
/// its new parent reaps it.
fn alive(pid: &str) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap();
    out.status.success()
        && String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|state| !state.trim_start().starts_with('Z') && !state.trim().is_empty())
}

fn kill_if_alive(pid: &str) {
    if alive(pid) {
        Command::new("kill")
            .args(["-s", "KILL", pid])
            .status()
            .unwrap();
    }
}

/// The fixture owns any grandchild that should survive the run, including on an
/// assertion failure. The PID file is local to each test.
struct Tree(tempfile::TempDir);

impl Tree {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn grandchild(&self) -> String {
        std::fs::read_to_string(self.path().join("grandchild"))
            .unwrap()
            .trim()
            .to_owned()
    }

    fn run(&self, script: &str, mode: Mode<'_>) -> Result<Output, Failure> {
        shell(script)
            .current_dir(self.path())
            .start("fixture shell", mode)
    }

    fn started(&self, script: &str) -> Child {
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .current_dir(self.path())
            .process_group(0)
            .spawn()
            .unwrap();
        self.wait_ready(&child);
        child
    }

    fn wait_ready(&self, child: &Child) {
        let ready = self.path().join("ready");
        let start = Instant::now();
        while !ready.try_exists().unwrap() {
            if let Some(status) = peek(child).unwrap() {
                panic!("fixture exited before readiness: {status}");
            }
            assert!(
                start.elapsed() < Duration::from_secs(180),
                "fixture never wrote {ready:?}"
            );
            std::thread::sleep(TICK);
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.path().join("grandchild")) {
            kill_if_alive(pid.trim());
        }
    }
}

fn check_timeout(error: Failure, bound: Duration, code: Option<i32>) {
    assert!(
        matches!(error, Failure::TimedOut {
            ref command,
            limit: Limit::Run { class: Class::Probe, effective },
            status,
            ..
        } if command == "fixture shell"
            && effective == bound && status.map(|status| status.code()) == code.map(Some)),
        "{error:?}"
    );
}

fn check_elapsed(start: Instant, bound: Duration) {
    let elapsed = start.elapsed();
    assert!(elapsed >= bound + grace(), "{elapsed:?}");
    assert!(elapsed <= bound + grace() + REAP, "{elapsed:?}");
}

#[test]
fn timeout_kills_the_child_and_its_grandchild() {
    brief_grace();
    let tree = Tree::new();
    let start = Instant::now();
    let error = tree
        .run(
            "echo $$ > leader; sleep 30 & echo $! > grandchild; wait",
            options(SHORT, None),
        )
        .unwrap_err();
    check_elapsed(start, SHORT);
    check_timeout(error, SHORT, None);
    let leader = std::fs::read_to_string(tree.path().join("leader")).unwrap();
    assert!(!alive(leader.trim()));
    assert!(!alive(&tree.grandchild()));
}

#[test]
fn timeout_waits_for_a_member_still_live_after_kill() {
    brief_grace();
    DELAY_KILL.set(Some(DelayKill::Once));
    let tree = Tree::new();
    let start = Instant::now();
    let error = tree
        .run(
            "trap '' TERM; sleep 30 & echo $! > grandchild; echo before >&2; exit 7",
            options(SHORT, None),
        )
        .unwrap_err();
    check_elapsed(start, SHORT);
    assert!(!alive(&tree.grandchild()));
    assert!(
        matches!(&error, Failure::TimedOut { stderr, cleanup, .. }
        if stderr == b"before\n" && cleanup.is_empty()),
        "{error:?}"
    );
    check_timeout(error, SHORT, Some(7));
}

#[test]
fn failure_shares_one_deadline_for_group_cleanup_and_reaping() {
    brief_grace();
    DELAY_KILL.set(Some(DelayKill::Always));
    let tree = Tree::new();
    let mut child = tree.started("trap '' TERM; : > ready; exec sleep 30");
    let start = Instant::now();
    let error = failed(
        &mut child,
        "fixture shell",
        Step::ReadingStdout,
        io::Error::from_raw_os_error(libc::EIO),
    );
    let elapsed = start.elapsed();
    DELAY_KILL.set(None);
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(
        (grace() + REAP..grace() + 2 * REAP).contains(&elapsed),
        "{elapsed:?}"
    );
    let Failure::Broke {
        step: Step::ReadingStdout,
        cause,
        cleanup,
        ..
    } = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(cause.raw_os_error(), Some(libc::EIO));
    assert!(
        matches!(cleanup.as_slice(),
            [CleanupError::Sweeping(sweep), CleanupError::Reaping(reap)]
                if sweep.kind() == io::ErrorKind::TimedOut && reap.kind() == io::ErrorKind::TimedOut
        ),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .contains("live processes remained after group KILL"),
        "{error}"
    );
}

impl Spec {
    /// The fixture writes R after setup. Only its remaining work gets the one-second limit.
    pub(crate) fn run_after_ready(
        &self,
        shown: &str,
        class: Class,
        stdin: Option<&[u8]>,
    ) -> Result<Output, Failure> {
        brief_grace();
        let mut child = self
            .command()
            .process_group(0)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.as_mut().unwrap();
        let mut ready = [0];
        if let Err(cause) =
            readable(stdout.as_raw_fd(), 180_000).and_then(|()| stdout.read_exact(&mut ready))
        {
            return Err(failed(&mut child, shown, Step::ReadingStdout, cause));
        }
        if ready != *b"R" {
            let cause = io::Error::other(format!("expected R from fixture, got {ready:?}"));
            return Err(failed(&mut child, shown, Step::ReadingStdout, cause));
        }
        run(
            &mut child,
            shown,
            Limit::Run {
                class,
                effective: SHORT,
            },
            stdin,
            Instant::now(),
            &AtomicBool::new(false),
        )
    }
}

#[test]
fn an_exit_just_inside_the_bound_completes() {
    // Start the delay on run's first write, with no process left to spawn.
    let out = Spec::new("perl")
        .args([
            "-e",
            r#"$| = 1; print "R"; <STDIN> or die; select(undef, undef, undef, 0.75); print "done""#,
        ])
        .run_after_ready("fixture perl", Class::Probe, Some(b"go\n"))
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"done");
}

#[test]
fn gauge_deadline_defaults_to_thirty_seconds() {
    assert_eq!(Class::Gauge.bound(), Duration::from_secs(30));
}

#[test]
fn shorter_equal_and_longer_bounds_are_capped() {
    std::thread::scope(|scope| {
        for (given, effective) in [(9, 9), (10, 10), (11, 10)] {
            scope.spawn(move || {
                brief_grace();
                let bound = Duration::from_secs(effective);
                let start = Instant::now();
                let error = shell("exec sleep 30")
                    .start("fixture shell", options(Duration::from_secs(given), None))
                    .unwrap_err();
                check_elapsed(start, bound);
                check_timeout(error, bound, None);
            });
        }
    });
}

#[test]
fn zero_starts_and_reaps_even_a_child_ready_to_exit() {
    brief_grace();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            brief_grace();
            let start = Instant::now();
            let error = shell("exit 0")
                .start("fixture shell", options(Duration::ZERO, None))
                .unwrap_err();
            check_elapsed(start, Duration::ZERO);
            check_timeout(error, Duration::ZERO, None);
        });
        // Make the early-exit race deterministic and verify that Run reaps the child.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .process_group(0)
            .spawn()
            .unwrap();
        let start = Instant::now();
        while peek(&child).unwrap().is_none() {
            assert!(start.elapsed() < SHORT);
            std::thread::sleep(TICK);
        }
        let start = Instant::now();
        let error = run(
            &mut child,
            "fixture shell",
            Limit::Run {
                class: Class::Probe,
                effective: Duration::ZERO,
            },
            None,
            start,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        check_elapsed(start, Duration::ZERO);
        check_timeout(error, Duration::ZERO, None);
        assert!(child.try_wait().unwrap().is_some());
        assert_eq!(peek(&child).unwrap_err().raw_os_error(), Some(libc::ECHILD));
    });
    assert!(matches!(
        Spec::new("/no-such-executable").start("fixture shell", options(Duration::ZERO, None)),
        Err(Failure::CouldNotStart { .. })
    ));
}

#[test]
fn a_grandchild_holding_a_pipe_delays_completion_past_the_bound() {
    std::thread::scope(|scope| {
        for (script, code) in [
            (
                "sleep 30 </dev/null 2>/dev/null & echo $! > grandchild; echo line; exit 0",
                0,
            ),
            (
                "sleep 30 </dev/null >/dev/null & echo $! > grandchild; echo line >&2; exit 0",
                0,
            ),
            (
                "sleep 30 </dev/null 2>/dev/null & echo $! > grandchild; echo line; exit 1",
                1,
            ),
            (
                "exec 3<&0; sleep 30 <&3 3<&- >/dev/null 2>&1 & echo $! > grandchild; exit 0",
                0,
            ),
        ] {
            scope.spawn(move || {
                brief_grace();
                let tree = Tree::new();
                let input = vec![b'x'; 2 * 1024 * 1024];
                let start = Instant::now();
                let error = tree
                    .run(
                        script,
                        options(SHORT, script.contains("3<&0").then_some(&input)),
                    )
                    .unwrap_err();
                check_elapsed(start, SHORT);
                check_timeout(error, SHORT, Some(code));
                assert!(!alive(&tree.grandchild()), "{script}");
            });
        }
    });
}

#[test]
fn an_escaped_grandchild_cannot_hold_the_run_open() {
    brief_grace();
    let tree = Tree::new();
    // Record the PID before leaving the group so Tree owns cleanup even if setup stalls.
    let script = r#"perl -MPOSIX -e '
    open my $f, ">", "grandchild" or die $!;
    print $f "$$\n" or die $!;
    close $f or die $!;
    POSIX::setsid() == $$ or die $!;
    open my $ready, ">", "ready" or die $!;
    sleep 30
' &
while [ ! -e ready ]; do kill -0 "$!" || exit 1; sleep 0.01; done
echo line; exit 0"#;
    let mut child = shell(script)
        .current_dir(tree.path())
        .command()
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Leave the exited leader for run to observe and reap.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let cause = match peek(&child) {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => io::Error::other(format!("fixture exited with {status}")),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(TICK);
                continue;
            }
            Ok(None) => io::ErrorKind::TimedOut.into(),
            Err(cause) => cause,
        };
        let error = failed(&mut child, "fixture shell", Step::Waiting, cause);
        panic!("fixture setup failed: {error:?}");
    }

    let start = Instant::now();
    let error = run(
        &mut child,
        "fixture shell",
        Limit::Run {
            class: Class::Probe,
            effective: SHORT,
        },
        None,
        start,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    check_elapsed(start, SHORT);
    // Only the dead leader is left in the group, so both signals find nothing to end.
    assert!(
        matches!(&error, Failure::TimedOut { cleanup, .. } if cleanup.is_empty()),
        "{error:?}"
    );
    check_timeout(error, SHORT, Some(0));
    assert!(alive(&tree.grandchild()));
}

#[test]
fn a_failed_group_signal_stands_only_while_a_member_may_live() {
    let errno = |raw| move || Err::<(), _>(io::Error::from_raw_os_error(raw));
    let raw = |answer: io::Result<bool>| answer.map_err(|cause| cause.raw_os_error());
    assert_eq!(raw(reached(|| Ok(()), || Ok(true))), Ok(true));
    assert_eq!(raw(reached(errno(libc::ESRCH), || Ok(true))), Ok(false));
    assert_eq!(
        raw(reached(errno(libc::EINVAL), || Ok(false))),
        Err(Some(libc::EINVAL))
    );
    assert_eq!(
        raw(reached(errno(libc::EPERM), || Ok(true))),
        Err(Some(libc::EPERM))
    );
    #[cfg(target_os = "macos")]
    {
        assert_eq!(raw(reached(errno(libc::EPERM), || Ok(false))), Ok(false));
        let unknown = reached(errno(libc::EPERM), || Err(io::Error::other("no list")));
        let said = unknown.unwrap_err().to_string();
        assert!(
            said.contains("not permitted") && said.contains("no list"),
            "{said}"
        );
    }
}

#[test]
fn a_process_that_ends_before_its_stat_is_read_counts_as_gone() {
    for (raw, gone) in [
        (libc::ENOENT, true),
        (libc::ESRCH, true),
        (libc::EACCES, false),
    ] {
        assert_eq!(ended(&io::Error::from_raw_os_error(raw)), gone);
    }
}

#[test]
fn a_grandchild_without_pipes_lives_after_a_complete_run() {
    let tree = Tree::new();
    let start = Instant::now();
    let out = tree
        .run(
            "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > grandchild; echo line; exit 0",
            options(SHORT, None),
        )
        .unwrap();
    assert!(start.elapsed() < GRACE);
    assert!(out.status.success());
    assert_eq!(out.stdout, b"line\n");
    assert!(alive(&tree.grandchild()));
}

#[test]
fn one_run_drains_both_large_outputs_while_writing_input() {
    let input = vec![b'x'; 1024 * 1024];
    let out = Spec::new("perl")
        .args([
            "-e",
            r#"print STDOUT "o" x 1048576; print STDERR "e" x 1048576; local $/; print <STDIN>"#,
        ])
        .start(
            "fixture perl",
            Mode::Run {
                class: Class::Local,
                shorter: None,
                stdin: Some(&input),
            },
        )
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout[..input.len()], vec![b'o'; input.len()]);
    assert_eq!(out.stdout[input.len()..], input);
    assert_eq!(out.stderr, vec![b'e'; input.len()]);
}

#[test]
fn stdin_is_passed_or_closed() {
    for (stdin, want) in [(None, b"".as_slice()), (Some(b"a\0b".as_slice()), b"a\0b")] {
        let out = Spec::new("cat")
            .start("cat", options(SHORT, stdin))
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, want);
    }
}

#[test]
fn broken_stdin_uses_the_completed_exit_without_signalling_the_group() {
    for exit in [0, 3] {
        let tree = Tree::new();
        let input = vec![b'x'; 2 * 1024 * 1024];
        let start = Instant::now();
        let result = tree.run(
            &format!("exec 0<&-; sleep 30 >/dev/null 2>&1 & echo $! > grandchild; echo reason >&2; exit {exit}"),
            options(SHORT, Some(&input)),
        );
        assert!(start.elapsed() < GRACE);
        assert!(alive(&tree.grandchild()));
        if exit == 0 {
            assert!(matches!(result, Err(Failure::Broke {
                    command, step: Step::WritingStdin, cause, cleanup
                }) if command == "fixture shell" && cause.kind() == io::ErrorKind::BrokenPipe && cleanup.is_empty()));
        } else {
            let out = result.unwrap();
            assert_eq!(out.status.code(), Some(exit));
            assert_eq!(out.stderr, b"reason\n");
        }
    }
}

#[test]
fn broken_stdin_with_stdout_held_is_a_timeout() {
    brief_grace();
    let tree = Tree::new();
    let input = vec![b'x'; 2 * 1024 * 1024];
    let start = Instant::now();
    let error = tree
        .run(
            "exec 0<&-; sleep 30 2>/dev/null & echo $! > grandchild; exit 0",
            options(SHORT, Some(&input)),
        )
        .unwrap_err();
    check_elapsed(start, SHORT);
    check_timeout(error, SHORT, Some(0));
    assert!(!alive(&tree.grandchild()));
}

#[test]
fn failed_steps_end_the_group_except_for_echild() {
    std::thread::scope(|scope| {
        for (step, errno) in [
            (Step::WritingStdin, libc::EIO),
            (Step::Waiting, libc::EIO),
            (Step::ReadingStdout, libc::EIO),
            (Step::ReadingStderr, libc::EIO),
            (Step::Waiting, libc::ECHILD),
        ] {
            scope.spawn(move || {
                // ECHILD must not wait at all: against the real grace, waiting would show.
                if errno != libc::ECHILD {
                    brief_grace();
                }
                let tree = Tree::new();
                let mut child = tree.started("sleep 30 & echo $! > grandchild; touch ready; exec sleep 30");
                let pid = child.id().to_string();
                let start = Instant::now();
                let error = failed(&mut child, "fixture shell", step, io::Error::from_raw_os_error(errno));
                let elapsed = start.elapsed();
                let leader = alive(&pid);
                let grandchild = alive(&tree.grandchild());
                if leader {
                    ProcessGroup(child.id() as libc::pid_t)
                        .signal(Signal::Kill)
                        .unwrap();
                    child.wait().unwrap();
                }
                assert!(
                    matches!(error, Failure::Broke { ref command, step: found, ref cause, .. }
                        if command == "fixture shell" && step == found && cause.raw_os_error() == Some(errno)),
                    "{error:?}"
                );
                if errno == libc::ECHILD {
                    assert!(leader && grandchild);
                    assert!(elapsed < GRACE);
                } else {
                    assert!(!leader && !grandchild);
                    assert!((grace()..=grace() + REAP).contains(&elapsed), "{elapsed:?}");
                    assert_eq!(peek(&child).unwrap_err().raw_os_error(), Some(libc::ECHILD));
                }
            });
        }
    });
}

#[test]
fn a_missing_executable_keeps_the_start_error() {
    let tree = Tree::new();
    let error = Spec::new(tree.path().join("missing"))
        .start("missing tool", Mode::run(Class::Local))
        .unwrap_err();
    assert!(matches!(error, Failure::CouldNotStart { command, cause }
            if command == "missing tool" && cause.kind() == io::ErrorKind::NotFound));
}

#[test]
fn unsuccessful_exits_keep_status_and_both_streams() {
    for code in [1, 2] {
        let out = shell(&format!("echo out; echo err >&2; exit {code}"))
            .start("fixture shell", Mode::run(Class::Local))
            .unwrap();
        assert_eq!(out.status.code(), Some(code));
        assert_eq!(out.stdout, b"out\n");
        assert_eq!(out.stderr, b"err\n");
    }
}

#[test]
fn a_signal_exit_is_still_an_exit() {
    let out = shell("kill -s TERM $$")
        .start("fixture shell", Mode::run(Class::Local))
        .unwrap();
    assert_eq!(out.status.signal(), Some(libc::SIGTERM));
}

#[test]
fn a_visible_harness_exit_wins_at_an_expired_cutoff() {
    let supervised = shell("exit 37")
        .supervised("fixture shell", None, || Ok(()))
        .unwrap();
    let began = Instant::now();
    while peek(&supervised.child).unwrap().is_none() {
        assert!(began.elapsed() < Duration::from_secs(5));
        std::thread::sleep(TICK);
    }
    assert!(matches!(
        supervised.wait("fixture shell", Some(0), None, SHORT, |_| {}).unwrap(),
        (Ran::Exited(status), ..) if status.code() == Some(37)
    ));
}

#[test]
fn a_running_harness_is_cut_when_the_clock_reaches_the_cutoff() {
    brief_grace();
    let tree = Tree::new();
    let supervised = shell(": > ready; exec sleep 12")
        .current_dir(tree.path())
        .supervised("fixture shell", None, || Ok(()))
        .unwrap();
    tree.wait_ready(&supervised.child);

    // Observe the real clock at TERM, before wait spends the grace period cleaning up.
    let cutoff = crate::tokens::now() + 2;
    let mut signalled = None;
    let (ran, ..) = supervised
        .wait("fixture shell", Some(cutoff), None, SHORT, |event| {
            if let HarnessOutput::Cutoff = event {
                signalled = Some(crate::tokens::now());
            }
        })
        .unwrap();
    assert!(matches!(ran, Ran::Cut { cutoff: at, .. } if at == cutoff));
    let when = signalled.expect("missing cutoff event");
    assert!(
        (cutoff..=cutoff + 2).contains(&when),
        "TERM at {when}, cutoff {cutoff}"
    );
}

#[test]
fn a_cutoff_marks_the_bytes_already_queued_before_term() {
    GRACE_HERE.set(Some(HANDLED));
    let tree = Tree::new();
    // The child ignores TERM so wait cannot return before the shell runs its trap.
    let supervised = shell(
        "trap '' TERM; sleep 30 & trap 'printf after; exit 0' TERM; printf before; : > ready; wait",
    )
    .current_dir(tree.path())
    .supervised("fixture shell", None, || Ok(()))
    .unwrap();
    tree.wait_ready(&supervised.child);
    let mut passed = Vec::new();
    let mut cutoff_at = None;
    let (ran, ..) = supervised
        .wait("fixture shell", Some(0), None, SHORT, |event| match event {
            HarnessOutput::Bytes(bytes) => passed.extend_from_slice(bytes),
            HarnessOutput::Cutoff => cutoff_at = Some(passed.len()),
        })
        .unwrap();
    assert!(matches!(ran, Ran::Cut { cutoff: 0, .. }));
    assert_eq!(passed, b"beforeafter");
    assert_eq!(cutoff_at, Some(b"before".len()));
}

#[test]
fn a_failed_harness_start_reaps_the_watcher_and_leader() {
    let (mut watch, group) = Watcher::start(BaseEnv::Inherit).unwrap();
    let watcher = watch.child.id().to_string();
    let mut command = Spec::new("/no-such-harness").command();
    watch.arm(&mut command, group).unwrap();
    let error = command.spawn().unwrap_err();
    watch.shutdown().unwrap();
    drop(watch);
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(!alive(&watcher));
    assert!(!alive(&group.0.to_string()));
}

#[test]
fn a_stopped_watcher_cannot_block_shutdown() {
    brief_grace();
    let tree = Tree::new();
    let supervised = shell("trap '' TERM; sleep 30 & echo $! > grandchild; touch ready; wait")
        .current_dir(tree.path())
        .supervised("fixture shell", None, || Ok(()))
        .unwrap();
    let watcher = supervised.watch.child.id().to_string();
    tree.wait_ready(&supervised.child);
    assert!(signal_fixture("STOP", &watcher));
    let (ran, ..) = supervised
        .wait("fixture shell", Some(0), None, SHORT, |_| {})
        .unwrap();
    assert!(matches!(ran, Ran::Cut { cutoff: 0, .. }));
    assert!(!alive(&watcher));
    assert!(!alive(&tree.grandchild()));
}

pub(super) const HARNESS_MARKER: &str = "CM_TEST_HARNESS_MARKER";

/// Hold the forked command inside pre_exec. Suspending the watcher lets the start
/// gate reject an orphan without relying on which process the scheduler runs first.
#[test]
fn cm_killed_before_authorization_cannot_start_the_harness() {
    const TEST: &str = "spawn::tests::cm_killed_before_authorization_cannot_start_the_harness";
    if let Some(marker) = std::env::var_os(HARNESS_MARKER) {
        let (watch, group) = Watcher::start(BaseEnv::Inherit).unwrap();
        let mut command = shell("echo ran > \"$1\"")
            .args([OsString::from("sh"), marker])
            .command();
        pause_before_authorization(&mut command, watch.child.id() as libc::pid_t, group);
        watch.arm(&mut command, group).unwrap();
        // The outer test kills this owner before the child's pre_exec can return.
        panic!("owner survived: {:?}", command.spawn());
    }

    for _ in 0..16 {
        let tree = Tree::new();
        let marker = tree.path().join("ran");
        let mut owner = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(HARNESS_MARKER, &marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let ready = owner.stderr.as_mut().unwrap();
        let mut ids = [0; size_of::<[libc::pid_t; 3]>()];
        let got_ids = readable(ready.as_raw_fd(), 10_000).and_then(|()| ready.read_exact(&mut ids));
        if let Err(error) = got_ids {
            owner.kill().unwrap();
            owner.wait().unwrap();
            panic!("the pre-exec gate did not close: {error}");
        }
        let ([watcher, harness, leader], []) = ids.as_chunks() else {
            panic!("expected the watcher, harness and group leader PIDs");
        };
        let pid = |bytes| libc::pid_t::from_ne_bytes(bytes).to_string();
        let (watcher, harness, leader) = (pid(*watcher), pid(*harness), pid(*leader));
        let mut gate = owner.stdin.take().unwrap();
        owner.kill().unwrap();
        let status = owner.wait().unwrap();
        // Stop the watcher while the pre-exec hook still holds the inherited
        // writer so the parent check has to deny authorization by itself.
        let stopped = signal_fixture("STOP", &watcher);
        let opened = gate.write_all(b"R");
        let start = Instant::now();
        while alive(&harness) && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(TICK);
        }
        let exited_before_sweep = !alive(&harness);
        let resumed = signal_fixture("CONT", &watcher);
        let start = Instant::now();
        while alive(&watcher) && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(TICK);
        }
        let swept = !alive(&watcher) && !alive(&harness) && !alive(&leader);
        kill_if_alive(&watcher);
        kill_if_alive(&harness);
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(stopped && resumed);
        opened.unwrap();
        assert!(exited_before_sweep, "the orphaned gate did not close");
        assert!(!marker.exists(), "the harness ran after its owner died");
        assert!(swept, "the watcher and its group did not exit");
    }
}

fn signal_fixture(signal: &str, pid: &str) -> bool {
    Command::new("kill")
        .args(["-s", signal, pid])
        .status()
        .unwrap()
        .success()
}

#[allow(
    unsafe_code,
    reason = "exercise the real pre-exec gate in a forked process"
)]
fn pause_before_authorization(command: &mut Command, watcher: libc::pid_t, group: ProcessGroup) {
    // SAFETY: The hook uses only async-signal-safe operations on inherited pipes
    // and stack buffers. The test owner supplies those pipes as fd 0 and 2.
    unsafe {
        command.pre_exec(move || {
            let ids = [watcher, libc::getpid(), group.0];
            let len = size_of_val(&ids);
            if libc::write(2, ids.as_ptr().cast(), len) != len as isize {
                return Err(io::Error::last_os_error());
            }
            readable(0, 10_000)?;
            let mut byte = 0u8;
            if libc::read(0, (&raw mut byte).cast(), 1) != 1 || byte != b'R' {
                return Err(io::Error::from_raw_os_error(libc::ECANCELED));
            }
            Ok(())
        });
    }
}

#[allow(unsafe_code, reason = "bound the test's pipe handshake on both sides")]
fn readable(fd: libc::c_int, timeout_ms: libc::c_int) -> io::Result<()> {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll has one initialized descriptor and a finite timeout.
    match unsafe { libc::poll(&mut poll, 1, timeout_ms) } {
        -1 => Err(io::Error::last_os_error()),
        0 => Err(io::ErrorKind::TimedOut.into()),
        _ => Ok(()),
    }
}

#[test]
fn a_timeout_is_a_tool_error() {
    brief_grace();
    let url = "https://fixture:example-password@example.invalid/repo";
    let shown = "git push https://example.invalid/repo";
    let error = shell(r#"printf 'trace: pushing to %s\n' "$1" >&2; exec sleep 30"#)
        .args(["trace-fixture", url])
        .start(
            shown,
            Mode::Run {
                class: Class::Network,
                shorter: Some(SHORT),
                stdin: None,
            },
        )
        .unwrap_err();
    assert!(matches!(&error, Failure::TimedOut { stderr, .. }
        if String::from_utf8_lossy(stderr).contains(url)));
    let error = Error::from(error);
    assert!(matches!(&error, Error::Tool { command, why }
        if command == shown && why.contains("timed out after 1s (Network)")));
    assert!(!error.to_string().contains("example-password"));
}

#[test]
fn timeout_keeps_stderr_and_status_from_its_last_look() {
    GRACE_HERE.set(Some(HANDLED));
    let tree = Tree::new();
    let error = tree
        .run(
            "trap 'echo grace >&2; : > term; exit 7' TERM; echo before >&2; sleep 30 & wait",
            options(SHORT, None),
        )
        .unwrap_err();
    assert!(tree.path().join("term").exists());
    assert!(matches!(
        error,
        Failure::TimedOut { status: None, stderr, .. } if stderr == b"before\n"
    ));
}

/// Run signal-disposition tests in a separate executable and group from the rest
/// of libtest. Perl supplies the inherited disposition before exec.
fn isolated(test: &str, before_exec: &str) {
    let out = Command::new("perl")
        .args(["-e", before_exec])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("CM_TEST_ISOLATED_SIGNAL", test)
        .process_group(0)
        .output()
        .unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{out:?}"
    );
}

#[test]
fn a_terminal_interrupt_does_not_reach_a_run() {
    let test = "spawn::tests::a_terminal_interrupt_does_not_reach_a_run";
    if std::env::var("CM_TEST_ISOLATED_SIGNAL").as_deref() != Ok(test) {
        isolated(test, "$SIG{INT} = 'IGNORE'; exec @ARGV or die $!");
        return;
    }
    let out = Spec::new("perl")
        .args(["-e", r#"$SIG{INT} = sub { exit 42 }; kill("INT", -$ARGV[0]) == 1 or die $!; select(undef, undef, undef, 0.1); print "uninterrupted""#])
        .arg(std::process::id().to_string())
        .start("fixture perl", options(SHORT, None))
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"uninterrupted");
}

#[test]
#[allow(
    unsafe_code,
    reason = "queue an interrupt before the detached child's launch hook"
)]
fn a_detached_worker_discards_only_the_launch_interrupt() {
    let mut command = shell("echo ready; kill -INT $$; exit 1").command();
    command.stdout(Stdio::piped());
    // SAFETY: Only async-signal-safe calls in the child. Queue the same signal
    // a group interrupt leaves pending during setpgid, without a timing race.
    unsafe {
        command.pre_exec(|| {
            if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR
                || libc::kill(libc::getpid(), libc::SIGINT) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // SAFETY: A null input set queries the calling thread's mask without changing it.
    let check_unblocked = || unsafe {
        let mut mask = std::mem::zeroed();
        assert_eq!(
            libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask),
            0
        );
        assert_eq!(libc::sigismember(&mask, libc::SIGINT), 0);
    };
    let child = spawn_detached(command).unwrap();
    check_unblocked();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.stdout, b"ready\n", "{out:?}");
    assert_eq!(out.status.signal(), Some(libc::SIGINT));

    let error = spawn_detached(Command::new("")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    check_unblocked();
}

#[test]
fn inherited_sigchld_ignore_is_reset_before_running_tools() {
    let test = "spawn::tests::inherited_sigchld_ignore_is_reset_before_running_tools";
    if std::env::var("CM_TEST_ISOLATED_SIGNAL").as_deref() != Ok(test) {
        isolated(test, "$SIG{CHLD} = 'IGNORE'; exec @ARGV or die $!");
        return;
    }
    reset_sigchld().unwrap();
    GRACE_HERE.set(Some(HANDLED));
    let tree = Tree::new();
    let error = tree.run(
        r#"perl -e '$SIG{TERM} = sub { open my $f, ">", "term" or die $! }; open my $f, ">", "ready" or die $!; close $f; sleep 30 while 1' &
echo $! > grandchild
while [ ! -e ready ]; do sleep 0.01; done
exec sleep 30"#,
        options(SHORT, None),
    )
    .unwrap_err();
    check_timeout(error, SHORT, None);
    assert!(tree.path().join("term").exists());
    assert!(!alive(&tree.grandchild()));
}
