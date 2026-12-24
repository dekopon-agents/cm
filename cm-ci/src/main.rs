//! `cm-ci`: checks and reports for CI and release workflows.

mod dependabot;
mod git;
mod registry;
mod trial;
mod version;

use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use reqwest::{Client, redirect};

use git::Git;
use registry::{Chain, Check, Expect, Login};
use version::Version;

#[derive(Parser)]
#[command(name = "cm-ci", version, about = "CI and release checks")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Checks each package before a push that the version is unused, or after one that it is
    /// there, and that a stranger can read none of it. The login is GITHUB_ACTOR and GH_TOKEN.
    PrivatePackage(PrivatePackage),
    /// Compare CI schedules from one Actions attempt's jobs JSON on stdin.
    TrialReport { sha: String, attempt: u64 },
    /// Makes the commit a release of cm tags, in the checkout it is run from, and prints it as
    /// the release loop's preview. It is <SHA> when Cargo.toml there already says <VERSION>,
    /// else one commit on top that only says it: the same one each time. Pushes nothing.
    VersionCommit {
        /// The commit on origin/main to release, in full.
        sha: String,
        /// X.Y.Z, not below what Cargo.toml says at that commit.
        version: Version,
        /// Refuse when the commit made is not this one.
        #[arg(long, value_name = "SHA")]
        expect: Option<String>,
    },
    /// Checks that a cm-X.Y.Z tag at a commit is a release, and prints its version: Cargo.toml
    /// there says it, and the commit is on origin/main or changes no file but Cargo.toml and
    /// Cargo.lock on top of one that is.
    CheckTag { tag: String, commit: String },
    /// Reads a Dependabot commit's message on stdin and prints `yes` when every dependency it
    /// lists is a patch, else `no`, with why on stderr. Both exit 0. For example:
    /// `git log -1 --format=%B <SHA> | cm-ci dependabot-patch`.
    DependabotPatch,
}

#[derive(clap::Args)]
struct PrivatePackage {
    /// A tag every package already has: it must read with the login and not without.
    #[arg(long, value_name = "TAG")]
    known_tag: String,
    /// The release's version, as the packages tag it.
    #[arg(long, value_name = "VERSION")]
    version: String,
    /// Whether the version should be absent (before pushing) or present (after).
    #[arg(long, value_enum)]
    expect: Expect,
    /// The registry's base URL.
    #[arg(long, value_name = "URL", default_value = "https://ghcr.io")]
    registry: String,
    /// The packages, each `owner/name`.
    #[arg(value_name = "OWNER/NAME", required = true)]
    packages: Vec<String>,
}

/// Prints `answer`, or each refusal.
fn answered(answer: Result<String, Vec<version::Refusal>>) -> ExitCode {
    match answer {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(refused) => {
            for refusal in refused {
                eprintln!("cm-ci: {refusal}");
            }
            ExitCode::FAILURE
        }
    }
}

/// An update that waits for a person is an answer, not a failure.
fn dependabot_patch() -> ExitCode {
    let message = match std::io::read_to_string(std::io::stdin().lock()) {
        Ok(message) => message,
        Err(error) => {
            eprintln!("cm-ci: could not read the commit message: {error}");
            return ExitCode::FAILURE;
        }
    };
    match dependabot::patches(&message) {
        Ok(()) => println!("yes"),
        Err(waits) => {
            println!("no");
            for wait in waits {
                eprintln!("cm-ci: {wait}");
            }
        }
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args = match Cli::parse().command {
        Command::PrivatePackage(args) => args,
        Command::TrialReport { sha, attempt } => return trial::run(&sha, attempt),
        Command::VersionCommit {
            sha,
            version,
            expect,
        } => {
            let made = version::commit(&Git::new("."), &sha, version, expect.as_deref());
            let preview = |commit| {
                serde_json::json!({
                    "version": version.to_string(), "source": sha, "commit": commit})
                .to_string()
            };
            return answered(made.map(preview).map_err(|refusal| vec![refusal]));
        }
        Command::CheckTag { tag, commit } => {
            let checked = version::check(&Git::new("."), &tag, &commit);
            return answered(checked.map(|version| version.to_string()));
        }
        Command::DependabotPatch => return dependabot_patch(),
    };
    let login = Login::from_env(|name| std::env::var(name));
    let check = Check::new(
        &args.registry,
        args.packages,
        args.known_tag,
        args.version,
        args.expect,
    );
    let (login, check) = match (login, check) {
        (Ok(login), Ok(check)) => (login, check),
        (login, check) => {
            let problems = [login.err(), check.err()].into_iter().flatten().flatten();
            for problem in problems {
                eprintln!("cm-ci: {problem}");
            }
            return ExitCode::from(2);
        }
    };
    let client = Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("cm-ci/", env!("CARGO_PKG_VERSION")))
        .build();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let (client, runtime) = match (client, runtime) {
        (Ok(client), Ok(runtime)) => (client, runtime),
        (Err(error), _) => {
            eprintln!("cm-ci: could not start an HTTP client: {}", Chain(&error));
            return ExitCode::FAILURE;
        }
        (_, Err(error)) => {
            eprintln!("cm-ci: could not start a runtime: {}", Chain(&error));
            return ExitCode::FAILURE;
        }
    };

    let results = runtime.block_on(check.run(&client, &login));
    let mut failed = 0;
    for (package, result) in &results {
        match result {
            Ok(()) => println!("{package}: {}", check.passed()),
            Err(failure) => {
                failed += 1;
                eprintln!("{package}: {failure}");
            }
        }
    }
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        eprintln!("cm-ci: {failed} of {} packages failed", results.len());
        ExitCode::FAILURE
    }
}
