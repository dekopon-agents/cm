use std::path::Path;

use super::*;
use crate::error::Error;

const SHORT: Duration = Duration::from_secs(1);

fn options(shorter: Duration, stdin: Option<&[u8]>) -> Mode<'_> {
    Mode::Run {
        class: Class::Probe,
        shorter: Shorter {
            ceiling: Some(shorter),
            ..Shorter::default()
        },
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
        let start = Instant::now();
        while !self.path().join("ready").exists() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(TICK);
        }
        child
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
            timeout: Timeout { class: Class::Probe, clock: Clock::Ceiling(limit), .. },
            status,
            ..
        } if command == "fixture shell"
            && limit == bound && status.map(|status| status.code()) == code.map(Some)),
        "{error:?}"
    );
}

fn check_elapsed(start: Instant, bound: Duration) {
    let elapsed = start.elapsed();
    assert!(elapsed >= bound + GRACE, "{elapsed:?}");
    assert!(elapsed <= bound + GRACE + REAP, "{elapsed:?}");
}

#[test]
fn timeout_kills_the_child_and_its_grandchild() {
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
fn an_exit_just_inside_the_bound_completes() {
    let out = shell("sleep 0.75; printf done")
        .start("fixture shell", options(SHORT, None))
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"done");
}

#[test]
fn shorter_equal_longer_and_zero_limits_are_capped() {
    for ceiling in [
        None,
        Some(Duration::from_secs(600)),
        Some(Duration::from_secs(601)),
    ] {
        let timing = Class::Push.limits(Shorter {
            stall: Some(Duration::from_secs(1)),
            ceiling,
            ..Shorter::default()
        });
        assert_eq!(timing.stall, None);
        assert_eq!(timing.ceiling, Duration::from_secs(600));
    }
    for (class, stall, ceiling) in [
        (Class::Local, 15, 60),
        (Class::Network, 60, 600),
        (Class::Probe, 5, 10),
        (Class::Gauge, 20, 30),
    ] {
        let defaults = Timing {
            stall: Some(Duration::from_secs(stall)),
            ceiling: Duration::from_secs(ceiling),
            sample_every: Duration::from_millis(250),
        };
        assert_eq!(class.limits(Shorter::default()), defaults);
        for given in [Duration::ZERO, Duration::from_nanos(1)] {
            let asked = |bound: Duration| Some(bound + given);
            assert_eq!(
                class.limits(Shorter {
                    stall: asked(Duration::from_secs(stall)),
                    ceiling: asked(defaults.ceiling),
                    sample_every: asked(defaults.sample_every),
                }),
                defaults
            );
        }
        let shorter = |bound: Duration| Some(bound - Duration::from_millis(1));
        assert_eq!(
            class.limits(Shorter {
                stall: shorter(Duration::from_secs(stall)),
                ceiling: shorter(defaults.ceiling),
                sample_every: shorter(defaults.sample_every),
            }),
            Timing {
                stall: shorter(Duration::from_secs(stall)),
                ceiling: shorter(defaults.ceiling).unwrap(),
                sample_every: shorter(defaults.sample_every).unwrap(),
            }
        );
        assert_eq!(
            class.limits(Shorter {
                stall: Some(Duration::ZERO),
                ceiling: Some(Duration::ZERO),
                sample_every: Some(Duration::ZERO),
            }),
            Timing {
                stall: Some(Duration::from_secs(1)),
                ceiling: Duration::ZERO,
                sample_every: TICK
            },
        );
    }
}

const STALL: Duration = Duration::from_secs(1);
const CEILING: Duration = Duration::from_millis(2250);
const INTERVAL: Duration = Duration::from_millis(50);

fn liveness_mode(stall: Duration, ceiling: Duration) -> Mode<'static> {
    Mode::Run {
        class: Class::Probe,
        shorter: Shorter {
            stall: Some(stall),
            ceiling: Some(ceiling),
            sample_every: Some(INTERVAL),
        },
        stdin: None,
    }
}

fn assert_clock(error: &Failure, expected: Clock, has_sample: bool) {
    let message = error.to_string();
    assert!(
        matches!(error, Failure::TimedOut { timeout, .. }
            if timeout.clock == expected
                && timeout.last_sample.is_some() == has_sample),
        "{error:?}"
    );
    let (clock, limit) = match expected {
        Clock::Stall(limit) => ("stall window", limit),
        Clock::Ceiling(limit) => ("ceiling", limit),
    };
    assert!(
        message.contains(&format!("{clock} of {limit:?}")),
        "{message}"
    );
    if has_sample {
        assert!(
            message.contains("last sample saw")
                && message.contains("group members")
                && message.contains("CPU")
                && message.contains("disk read"),
            "{message}"
        );
    } else {
        assert!(message.contains("no group sample available"), "{message}");
    }
}

#[test]
fn an_idle_child_hits_the_stall_window_and_is_reaped() {
    let tree = Tree::new();
    let start = Instant::now();
    let error = tree
        .run(
            "echo $$ > leader; exec sleep 30",
            liveness_mode(STALL, CEILING),
        )
        .unwrap_err();
    check_elapsed(start, STALL);
    assert_clock(&error, Clock::Stall(STALL), true);
    let leader = std::fs::read_to_string(tree.path().join("leader")).unwrap();
    assert!(!alive(leader.trim()));
}

#[test]
fn steady_output_renews_stall_until_the_ceiling() {
    let start = Instant::now();
    let mut child = Command::new("perl")
        .args([
            "-e",
            r#"while (1) { print STDERR "working\n"; select undef, undef, undef, .04 }"#,
        ])
        .process_group(0)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Use flat OS counters so the fixture proves that pipe traffic alone
    // renews a stall window.
    let error = run(
        &mut child,
        "fixture perl",
        Class::Probe,
        Timing {
            stall: Some(STALL),
            ceiling: CEILING,
            sample_every: INTERVAL,
        },
        None,
        start,
        |_| Ok(Sample::default()),
    )
    .unwrap_err();
    check_elapsed(start, CEILING);
    assert_clock(&error, Clock::Ceiling(CEILING), true);
    assert!(matches!(error, Failure::TimedOut { stderr, .. }
        if stderr.len() > b"working\n".len() * 12));
}

#[test]
fn a_quiet_cpu_bound_child_reaches_the_ceiling() {
    let start = Instant::now();
    let error = shell("while :; do :; done")
        .start("fixture shell", liveness_mode(STALL, CEILING))
        .unwrap_err();
    check_elapsed(start, CEILING);
    assert_clock(&error, Clock::Ceiling(CEILING), true);
    assert!(matches!(error, Failure::TimedOut { stderr, .. } if stderr.is_empty()));
}

fn assert_quiet_reader(tree: &Tree, script: &str) {
    let out = Spec::new("perl")
        .args(["-e", script])
        .current_dir(tree.path())
        .start("fixture perl", liveness_mode(STALL, Duration::from_secs(5)))
        .unwrap();
    assert!(
        out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(),
        "{out:?}"
    );
}

#[test]
fn quiet_cached_file_reads_keep_the_child_alive() {
    let tree = Tree::new();
    std::fs::write(tree.path().join("pack"), vec![1; 8192 * 64]).unwrap();
    assert_quiet_reader(
        &tree,
        r#"open my $f, "<", "pack" or die $!;
           for (1..32) {
               sysread($f, my $buf, 8192) == 8192 or die $!;
               select undef, undef, undef, .05;
           }"#,
    );
}

#[test]
fn cached_reads_closed_between_samples_keep_the_child_alive() {
    let tree = Tree::new();
    for i in 1..=20 {
        std::fs::write(tree.path().join(i.to_string()), [1; 8192]).unwrap();
    }
    assert_quiet_reader(
        &tree,
        r#"for (1..20) {
               open my $f, "<", "$_" or die $!;
               sysread($f, my $buf, 8192) == 8192 or die $!;
               close $f or die $!;
               select undef, undef, undef, .1;
           }"#,
    );
}

#[test]
fn cached_reads_in_reverse_order_keep_the_child_alive() {
    let tree = Tree::new();
    std::fs::write(tree.path().join("pack"), vec![1; 8192 * 32]).unwrap();
    assert_quiet_reader(
        &tree,
        r#"open my $f, "<", "pack" or die $!;
           for (reverse 0..31) {
               defined sysseek($f, $_ * 8192, 0) or die $!;
               sysread($f, my $buf, 8192) == 8192 or die $!;
               select undef, undef, undef, .05;
           }"#,
    );
}

#[test]
fn quiet_buffered_file_writes_keep_the_child_alive() {
    let tree = Tree::new();
    let error = Spec::new("perl")
        .args([
            "-e",
            r#"open my $f, ">", "pack" or die $!;
               while (1) {
                   syswrite($f, "x" x 8192) == 8192 or die $!;
                   select undef, undef, undef, .05;
               }"#,
        ])
        .current_dir(tree.path())
        .start("fixture perl", liveness_mode(STALL, CEILING))
        .unwrap_err();
    assert_clock(&error, Clock::Ceiling(CEILING), true);
    assert!(matches!(error, Failure::TimedOut { stderr, .. } if stderr.is_empty()));
    assert!(std::fs::metadata(tree.path().join("pack")).unwrap().len() > 8192 * 12);
}

#[test]
fn cpu_work_before_the_first_periodic_sample_renews_the_stall() {
    let out = Spec::new("perl")
        .args([
            "-MTime::HiRes=clock_gettime,CLOCK_MONOTONIC,sleep",
            "-e",
            r#"my $start = clock_gettime(CLOCK_MONOTONIC);
               1 while clock_gettime(CLOCK_MONOTONIC) < $start + .15;
               sleep($start + 1.12 - clock_gettime(CLOCK_MONOTONIC));"#,
        ])
        .start(
            "fixture perl",
            Mode::Run {
                class: Class::Probe,
                shorter: Shorter {
                    stall: Some(STALL),
                    ceiling: Some(CEILING),
                    ..Shorter::default()
                },
                stdin: None,
            },
        )
        .unwrap();
    assert!(out.status.success());
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
}

#[test]
fn an_idle_poll_loop_stalls_despite_using_some_cpu() {
    let stall = Duration::from_millis(1500);
    let ceiling = Duration::from_secs(4);
    std::thread::scope(|scope| {
        for millis in [250, 50, 20, 10, 2] {
            scope.spawn(move || {
                let out = Spec::new("perl")
                    .args([
                        "-MTime::HiRes=clock_gettime,CLOCK_PROCESS_CPUTIME_ID,sleep",
                        "-e",
                        r#"while (1) {
                               my $end = clock_gettime(CLOCK_PROCESS_CPUTIME_ID) + .0012;
                               1 while clock_gettime(CLOCK_PROCESS_CPUTIME_ID) < $end;
                               sleep(.04);
                           }"#,
                    ])
                    .start(
                        "fixture perl",
                        Mode::Run {
                            class: Class::Network,
                            shorter: Shorter {
                                stall: Some(stall),
                                ceiling: Some(ceiling),
                                sample_every: Some(Duration::from_millis(millis)),
                            },
                            stdin: None,
                        },
                    )
                    .unwrap_err();
                assert_clock(&out, Clock::Stall(stall), true);
                assert!(matches!(out, Failure::TimedOut { stderr, .. } if stderr.is_empty()));
            });
        }
    });
}

#[test]
fn cpu_progress_has_a_fixed_observation_window() {
    let began = Instant::now();
    let mut cpu = CpuWindow { began, ns: 0 };
    assert!(!cpu.observe(1_200_000, began + TICK, false));
    assert!(!cpu.observe(0, began + TICK * 2, true));
    for (ns, elapsed, busy) in [
        (0, SAMPLE_EVERY, false),
        (12_499_999, SAMPLE_EVERY, false),
        (12_500_000, SAMPLE_EVERY, true),
        (12_500_001, SAMPLE_EVERY, true),
        (12_500_000, SAMPLE_EVERY * 2, false),
    ] {
        let mut cpu = CpuWindow { began, ns: 0 };
        assert!(!cpu.observe(ns / 2, began + TICK, false));
        assert_eq!(cpu.observe(ns - ns / 2, began + elapsed, false), busy);
        assert!(!cpu.observe(0, began + elapsed + SAMPLE_EVERY, false));
    }
}

#[test]
fn a_quiet_cpu_bound_grandchild_keeps_its_group_alive() {
    let tree = Tree::new();
    let start = Instant::now();
    let error = tree
        .run(
            "sh -c 'while :; do :; done' </dev/null >/dev/null 2>&1 & echo $! > grandchild; wait",
            liveness_mode(STALL, CEILING),
        )
        .unwrap_err();
    check_elapsed(start, CEILING);
    assert_clock(&error, Clock::Ceiling(CEILING), true);
    assert!(error.to_string().contains("2 group members"), "{error}");
    assert!(!alive(&tree.grandchild()));
}

#[test]
fn a_child_that_stops_progressing_stalls_after_its_last_activity() {
    let start = Instant::now();
    let error = Spec::new("perl")
        .args([
            "-e",
            r#"for (1..20) { print STDERR "working\n"; select undef, undef, undef, .04 } sleep 30"#,
        ])
        .start("fixture perl", liveness_mode(STALL, Duration::from_secs(3)))
        .unwrap_err();
    assert_clock(&error, Clock::Stall(STALL), true);
    assert!(start.elapsed() >= Duration::from_millis(750) + STALL + GRACE);
    assert!(matches!(error, Failure::TimedOut { stderr, .. }
        if stderr == b"working\n".repeat(20)));
}

#[test]
fn a_ceiling_wins_when_both_clocks_are_due() {
    let error = shell("exec sleep 30")
        .start("fixture shell", liveness_mode(STALL, STALL))
        .unwrap_err();
    assert_clock(&error, Clock::Ceiling(STALL), true);
}

#[test]
fn stall_expiry_requires_a_fresh_sample() {
    let began = Instant::now();
    let mut stall = Stall::new(began, STALL);
    stall.next_sample = began + STALL;
    stall.last = Some(Sample::default());
    let waiting = stall.sample(INTERVAL, false, || panic!("sample taken before it was due"));
    assert!(matches!(waiting, StallCheck::Waiting(Some(at)) if at == began + STALL));

    stall.idle_since = began - STALL;
    let retry = stall.sample(INTERVAL, false, || Err(io::Error::other("missed")));
    assert!(matches!(retry, StallCheck::Waiting(Some(at)) if at > began));
    assert!(stall.idle_since >= began && stall.last.is_some());

    stall.idle_since = began - STALL;
    let mut sampled = false;
    let due = stall.sample(INTERVAL, false, || {
        sampled = true;
        Ok(Sample::default())
    });
    assert!(sampled);
    assert!(matches!(due, StallCheck::Expired(STALL)));
}

#[test]
fn failed_samples_renew_the_window_and_warn_once_on_the_second_failure() {
    let test = "spawn::tests::failed_samples_renew_the_window_and_warn_once_on_the_second_failure";
    if std::env::var("CM_TEST_ISOLATED_SIGNAL").as_deref() != Ok(test) {
        let out = isolated(test, "exec @ARGV or die $!");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            stderr.matches("process group sampling failed").count(),
            2,
            "{stderr}"
        );
        assert!(!stderr.contains("transient"), "{stderr}");
        assert!(
            stderr.contains("persistent 2") && stderr.contains("intermittent 4"),
            "{stderr}"
        );
        return;
    }

    std::thread::scope(|scope| {
        for (case, failures) in [
            ("persistent", &[][..]),
            ("transient", &[3][..]),
            ("intermittent", &[1, 4][..]),
        ] {
            scope.spawn(move || {
                let tree = Tree::new();
                let mut child = tree.started("touch ready; exec sleep 30");
                let began = Instant::now();
                let mut calls = 0;
                let error = run(
                    &mut child,
                    "fixture shell",
                    Class::Probe,
                    Timing {
                        stall: Some(STALL),
                        ceiling: CEILING,
                        sample_every: Duration::from_millis(200),
                    },
                    None,
                    began,
                    |group| {
                        calls += 1;
                        if failures.is_empty() {
                            Err(io::Error::other(format!("{case} {calls}")))
                        } else if failures.contains(&calls) {
                            Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                format!("{case} {calls}"),
                            ))
                        } else {
                            Sample::group(group)
                        }
                    },
                )
                .unwrap_err();
                assert!(calls > 5);
                if failures.is_empty() {
                    check_elapsed(began, CEILING);
                    assert_clock(&error, Clock::Ceiling(CEILING), false);
                } else {
                    assert_clock(&error, Clock::Stall(STALL), true);
                    let last_failure = Duration::from_millis(200 * (failures.last().unwrap() - 1));
                    assert!(began.elapsed() >= last_failure + STALL + GRACE);
                }
                assert_eq!(peek(&child).unwrap_err().raw_os_error(), Some(libc::ECHILD));
            });
        }
    });
}

#[test]
fn a_full_stderr_cannot_delay_the_ceiling_on_sample_failure() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    if let Some(path) = std::env::var_os("CM_TEST_SAMPLER_PID") {
        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        std::fs::write(path, child.id().to_string()).unwrap();
        let error = run(
            &mut child,
            "sleep",
            Class::Probe,
            Timing {
                stall: Some(STALL),
                ceiling: CEILING,
                sample_every: INTERVAL,
            },
            None,
            Instant::now(),
            |_| Err(io::Error::other("unreadable")),
        )
        .unwrap_err();
        assert_clock(&error, Clock::Ceiling(CEILING), false);
        return;
    }
    let tree = Tree::new();
    let pid = tree.path().join("grandchild");
    let (mut reader, mut writer) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    let mut padded = 0;
    loop {
        match writer.write(&[0; 4096]) {
            Ok(n) => padded += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            other => panic!("{other:?}"),
        }
    }
    writer.set_nonblocking(false).unwrap();
    let mut owner = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "spawn::tests::a_full_stderr_cannot_delay_the_ceiling_on_sample_failure",
        ])
        .env("CM_TEST_SAMPLER_PID", &pid)
        .stderr(Stdio::from(OwnedFd::from(writer)))
        .spawn()
        .unwrap();
    let began = Instant::now();
    while !pid.exists() && began.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(TICK);
    }
    std::thread::sleep(CEILING + REAP);
    let late = alive(&tree.grandchild());
    let mut stderr = Vec::new();
    reader.read_to_end(&mut stderr).unwrap();
    assert!(owner.wait().unwrap().success());
    assert!(
        !late,
        "child still alive after its ceiling with stderr full"
    );
    assert_eq!(
        String::from_utf8_lossy(&stderr[padded..])
            .matches("sampling failed twice")
            .count(),
        1
    );
}

#[test]
fn zero_starts_and_reaps_even_a_child_ready_to_exit() {
    std::thread::scope(|scope| {
        scope.spawn(|| {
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
            Class::Probe,
            Class::Probe.limits(Shorter {
                ceiling: Some(Duration::ZERO),
                ..Shorter::default()
            }),
            None,
            start,
            Sample::group,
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
                assert_clock(&error, Clock::Ceiling(SHORT), true);
                check_timeout(error, SHORT, Some(code));
                assert!(!alive(&tree.grandchild()), "{script}");
            });
        }
    });
}

#[test]
fn an_escaped_grandchild_cannot_hold_the_run_open() {
    let tree = Tree::new();
    let start = Instant::now();
    let error = tree
        .run(
            r#"perl -MPOSIX -e 'POSIX::setsid() >= 0 or die $!; open my $f, ">", "grandchild" or die $!; print $f "$$\n"; close $f; exec "sleep", "30"' &
while [ ! -s grandchild ]; do sleep 0.01; done
echo line; exit 0"#,
            options(SHORT, None),
        )
        .unwrap_err();
    check_elapsed(start, SHORT);
    check_timeout(error, SHORT, Some(0));
    assert!(alive(&tree.grandchild()));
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
                shorter: Shorter::default(),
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
                let tree = Tree::new();
                let mut child = tree.started("sleep 30 & echo $! > grandchild; touch ready; exec sleep 30");
                let pid = child.id().to_string();
                let start = Instant::now();
                let error = failed(&mut child, "fixture shell", step, io::Error::from_raw_os_error(errno));
                let elapsed = start.elapsed();
                let leader = alive(&pid);
                let grandchild = alive(&tree.grandchild());
                if leader {
                    signal_group(&child, Signal::Kill).unwrap();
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
                    assert!((GRACE..=GRACE + REAP).contains(&elapsed), "{elapsed:?}");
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
    let supervised = shell("exit 37").supervised("fixture shell").unwrap();
    let began = Instant::now();
    while peek(&supervised.child).unwrap().is_none() {
        assert!(began.elapsed() < Duration::from_secs(5));
        std::thread::sleep(TICK);
    }
    assert!(matches!(
        supervised.wait("fixture shell", Some(0), SHORT, |_| {}).unwrap(),
        (Ran::Exited(status), _) if status.code() == Some(37)
    ));
}

#[test]
fn a_cutoff_marks_the_bytes_already_queued_before_term() {
    let tree = Tree::new();
    let supervised =
        shell("trap 'printf after; exit 0' TERM; printf before; touch ready; sleep 30 & wait")
            .current_dir(tree.path())
            .supervised("fixture shell")
            .unwrap();
    let began = Instant::now();
    while !tree.path().join("ready").exists() {
        assert!(began.elapsed() < Duration::from_secs(5));
        std::thread::sleep(TICK);
    }
    let mut passed = Vec::new();
    let mut cutoff_at = None;
    let (ran, _) = supervised
        .wait("fixture shell", Some(0), SHORT, |event| match event {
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
    let (mut watch, group) = Watcher::start().unwrap();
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
    let tree = Tree::new();
    let supervised = shell("trap '' TERM; sleep 30 & echo $! > grandchild; touch ready; wait")
        .current_dir(tree.path())
        .supervised("fixture shell")
        .unwrap();
    let watcher = supervised.watch.child.id().to_string();
    let began = Instant::now();
    while !tree.path().join("ready").exists() {
        assert!(began.elapsed() < GRACE);
        std::thread::sleep(TICK);
    }
    assert!(signal_fixture("STOP", &watcher));
    let (ran, _) = supervised
        .wait("fixture shell", Some(0), SHORT, |_| {})
        .unwrap();
    assert!(matches!(ran, Ran::Cut { cutoff: 0, .. }));
    assert!(!alive(&watcher));
    assert!(!alive(&tree.grandchild()));
}

/// Hold the forked command inside pre_exec. Suspending the watcher lets the start
/// gate reject an orphan without relying on which process the scheduler runs first.
#[test]
fn cm_killed_before_authorization_cannot_start_the_harness() {
    const TEST: &str = "spawn::tests::cm_killed_before_authorization_cannot_start_the_harness";
    const MARKER: &str = "CM_TEST_HARNESS_MARKER";
    if let Some(marker) = std::env::var_os(MARKER) {
        let (watch, group) = Watcher::start().unwrap();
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
            .env(MARKER, &marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let ready = owner.stderr.as_mut().unwrap();
        let mut ids = [0; size_of::<[libc::pid_t; 3]>()];
        let got_ids = readable(ready.as_raw_fd()).and_then(|()| ready.read_exact(&mut ids));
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
            readable(0)?;
            let mut byte = 0u8;
            if libc::read(0, (&raw mut byte).cast(), 1) != 1 || byte != b'R' {
                return Err(io::Error::from_raw_os_error(libc::ECANCELED));
            }
            Ok(())
        });
    }
}

#[allow(unsafe_code, reason = "bound the test's pipe handshake on both sides")]
fn readable(fd: libc::c_int) -> io::Result<()> {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll has one initialized descriptor and a finite timeout.
    match unsafe { libc::poll(&mut poll, 1, 10_000) } {
        -1 => Err(io::Error::last_os_error()),
        0 => Err(io::ErrorKind::TimedOut.into()),
        _ => Ok(()),
    }
}

#[test]
fn a_timeout_is_a_tool_error() {
    let url = "https://fixture:example-password@example.invalid/repo";
    let shown = "git push https://example.invalid/repo";
    let error = shell(r#"printf 'trace: pushing to %s\n' "$1" >&2; exec sleep 30"#)
        .args(["trace-fixture", url])
        .start(
            shown,
            Mode::Run {
                class: Class::Push,
                shorter: Shorter {
                    ceiling: Some(SHORT),
                    ..Shorter::default()
                },
                stdin: None,
            },
        )
        .unwrap_err();
    assert!(matches!(&error, Failure::TimedOut { stderr, .. }
        if String::from_utf8_lossy(stderr).contains(url)));
    let error = Error::from(error);
    assert!(
        matches!(&error, Error::Tool { command, why }
        if command == shown && why.starts_with("timed out after 1s (Network); child exit not seen at the deadline")),
        "{error:?}"
    );
    assert!(!error.to_string().contains("example-password"));
}

#[test]
fn timeout_keeps_stderr_and_status_from_its_last_look() {
    let tree = Tree::new();
    let error = tree
        .run(
            "trap 'echo grace >&2; touch term; exit 7' TERM; echo before >&2; sleep 30 & wait",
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
fn isolated(test: &str, before_exec: &str) -> Output {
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
    out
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
fn inherited_sigchld_ignore_is_reset_before_running_tools() {
    let test = "spawn::tests::inherited_sigchld_ignore_is_reset_before_running_tools";
    if std::env::var("CM_TEST_ISOLATED_SIGNAL").as_deref() != Ok(test) {
        isolated(test, "$SIG{CHLD} = 'IGNORE'; exec @ARGV or die $!");
        return;
    }
    reset_sigchld().unwrap();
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
