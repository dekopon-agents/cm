//! `cm-ci`: the checks a release workflow runs, as one tested program instead of shell.

mod registry;

use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use reqwest::{Client, redirect};

use registry::{Chain, Check, Expect, Login};

#[derive(Parser)]
#[command(name = "cm-ci", version, about = "Checks a release workflow runs")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Checks each package before a push that the version is unused, or after one that it is
    /// there, and that a stranger can read none of it. The login is GITHUB_ACTOR and GH_TOKEN.
    PrivatePackage(PrivatePackage),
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

fn main() -> ExitCode {
    let Command::PrivatePackage(args) = Cli::parse().command;
    let login = Login::from_env(|name| std::env::var(name).ok());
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
