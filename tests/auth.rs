//! `cm auth login` as a program. Nothing here reaches a vendor: each run ends before its
//! first request.

#![allow(clippy::disallowed_methods)]

mod common;

use std::process::{Command, Output, Stdio};

use common::{cm_command, telemetry, text};

const REFUSED: &str = "cm auth login needs a terminal on stdin and stderr";

#[test]
fn it_refuses_without_a_terminal_and_needs_no_api() {
    let home = tempfile::tempdir().unwrap();
    for account in ["claude:example", "codex"] {
        let out = cm_command()
            .args(["auth", "login", account])
            .env_remove("CM_API")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let (stdout, stderr) = text(&out);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(REFUSED), "{stderr}");
        // The first step of either login prints an address.
        assert!(!stderr.contains("https://"), "{stderr}");
        assert_eq!(stdout, "");
    }
}

#[test]
fn it_refuses_an_account_that_is_neither_vendors() {
    let out = cm_command()
        .args(["auth", "login", "example"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(
        stderr.contains("expected codex or claude:<profile>"),
        "{stderr}"
    );
}

/// Runs it with a terminal on stdin and, if asked, on stderr. A line that is no code is
/// already typed. Prints what the terminal showed.
fn on_a_terminal(stderr: bool) -> Output {
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new("python3");
    command.args([
        "-I",
        "-c",
        r#"
import os, pty, subprocess, sys
master, slave = pty.openpty()
os.write(master, b'no code\n')
err = slave if sys.argv[2] == 'terminal' else subprocess.PIPE
ran = subprocess.run([sys.argv[1], 'auth', 'login', 'claude:example'],
                     stdin=slave, stdout=subprocess.PIPE, stderr=err, timeout=30)
os.write(slave, b'\0')
shown = b''
while not shown.endswith(b'\0'):
    shown += os.read(master, 65536)
sys.stdout.buffer.write(shown + (ran.stderr or b''))
sys.exit(ran.returncode)
"#,
        env!("CARGO_BIN_EXE_cm"),
        if stderr { "terminal" } else { "pipe" },
    ]);
    telemetry::isolate(&mut command);
    command
        .env("HOME", home.path())
        // A command that starts the trace exporter says it cannot use this protocol.
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1")
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "none-such")
        .output()
        .unwrap()
}

#[test]
fn on_a_terminal_it_asks_for_the_code_and_starts_no_trace_exporter() {
    let out = on_a_terminal(true);
    let (shown, _) = text(&out);
    assert_eq!(out.status.code(), Some(1), "{shown}");
    assert!(
        shown.contains("https://claude.com/cai/oauth/authorize?"),
        "{shown}"
    );
    assert!(shown.contains("login failed: the pasted"), "{shown}");
    assert!(!shown.contains("OTLP"), "{shown}");

    let out = on_a_terminal(false);
    let (shown, _) = text(&out);
    assert_eq!(out.status.code(), Some(1), "{shown}");
    assert!(shown.contains(REFUSED), "{shown}");
}
