//! The only place `cm-ci` starts a process: `git`, in the checkout it was run from.

use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::thread;

/// A `git` command that did not do what it was asked.
#[derive(Debug)]
pub enum Failure {
    Io { command: String, why: io::Error },
    Exit { command: String, said: String },
    Text { command: String },
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { command, why } => write!(f, "{command}: {why}"),
            Self::Exit { command, said } => write!(f, "{command}: {said}"),
            Self::Text { command } => write!(f, "{command}: its output is not UTF-8"),
        }
    }
}

/// The checkout, and what is set for one command beside the caller's environment.
pub struct Git {
    dir: PathBuf,
}

impl Git {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "cm-ci's one construction site; cm's src/spawn.rs is in another crate"
    )]
    fn start(
        &self,
        args: &[&str],
        env: &[(&str, &OsStr)],
        stdin: &[u8],
    ) -> Result<Output, Failure> {
        let failed = |why| Failure::Io {
            command: format!("git {}", args.join(" ")),
            why,
        };
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failed)?;
        let pipe = child.stdin.take();
        // Fed beside the read of its output, so neither pipe can fill and stop the other.
        thread::scope(|scope| {
            let fed = scope.spawn(move || pipe.map_or(Ok(()), |mut pipe| pipe.write_all(stdin)));
            let out = child.wait_with_output();
            let fed = fed
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("the write to its input stopped")));
            // One that refused its input says why itself.
            let out = out?;
            if out.status.success() {
                fed?;
            }
            Ok(out)
        })
        .map_err(failed)
    }

    fn read(&self, args: &[&str], env: &[(&str, &OsStr)], stdin: &[u8]) -> Result<String, Failure> {
        let command = || format!("git {}", args.join(" "));
        let out = self.start(args, env, stdin)?;
        if !out.status.success() {
            return Err(Failure::Exit {
                command: command(),
                said: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        String::from_utf8(out.stdout).map_err(|_| Failure::Text { command: command() })
    }

    /// Its standard output, as it is.
    pub fn text(&self, args: &[&str]) -> Result<String, Failure> {
        self.read(args, &[], b"")
    }

    /// The object id it writes for `stdin`.
    pub fn write(
        &self,
        args: &[&str],
        env: &[(&str, &OsStr)],
        stdin: &str,
    ) -> Result<String, Failure> {
        Ok(self.read(args, env, stdin.as_bytes())?.trim().to_owned())
    }

    /// Whether `commit` is on `line`.
    pub fn on(&self, commit: &str, line: &str) -> Result<bool, Failure> {
        let args = ["merge-base", "--is-ancestor", commit, line];
        let out = self.start(&args, &[], b"")?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(Failure::Exit {
                command: format!("git {}", args.join(" ")),
                said: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            }),
        }
    }
}
