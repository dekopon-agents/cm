//! `cm-ci`: checks and reports for CI and release workflows.

mod ci;
mod crates;
mod dependabot;
mod git;
mod registry;
mod version;

use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use reqwest::{Client, Url, redirect};
use tokio::runtime::Runtime;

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
    /// Checks the tag as check-tag does, then asks GitHub with GH_TOKEN whether main's CI
    /// passed for its source. Prints version and reuse=yes or reuse=no for GITHUB_OUTPUT.
    /// A refused tag fails. A missing or unreadable run means the release runs CI itself.
    #[command(
        after_help = "Example: cm-ci release-ci \"$GITHUB_REF_NAME\" \"$GITHUB_SHA\" \"$GITHUB_REPOSITORY\""
    )]
    ReleaseCi {
        tag: String,
        commit: String,
        #[arg(value_name = "OWNER/REPO")]
        repository: String,
        /// GitHub REST API base URL.
        #[arg(long, default_value = "https://api.github.com")]
        api: Url,
        /// How long to wait for main's run, polling at most 90 times.
        #[arg(long, default_value_t = ci::LIMIT, value_parser = clap::value_parser!(u64).range(1..=ci::LIMIT))]
        wait_seconds: u64,
    },
    /// Checks that crates.io has every crate a release publishes, before the release is tagged:
    /// Trusted Publishing can't create one.
    ///
    /// Sends one public request a name, one at a time, with no login. Exits 0 when all exist, 1
    /// when one is missing or crates.io doesn't answer (it says which), and 2 when FILE can't be
    /// used. It can't see a crate that exists without a trusted publisher: crates.io shows that
    /// only to the crate's owner.
    #[command(after_help = "Example: cm-ci crate-names .github/release-crates.txt")]
    CrateNames(CrateNames),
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

#[derive(clap::Args)]
struct CrateNames {
    /// The crates.io to ask, as its base URL.
    #[arg(long, value_name = "URL", default_value = "https://crates.io")]
    registry: Url,
    /// The names, one a line; `#` starts a comment.
    file: PathBuf,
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

/// Why no request could be sent at all.
enum Unstarted {
    Client(reqwest::Error),
    Runtime(std::io::Error),
}

impl fmt::Display for Unstarted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(error) => write!(f, "could not start an HTTP client: {}", Chain(error)),
            Self::Runtime(error) => write!(f, "could not start a runtime: {}", Chain(error)),
        }
    }
}

/// The client every request goes through, and the runtime that runs them.
fn http() -> Result<(Client, Runtime), Unstarted> {
    let client = Client::builder()
        .no_gzip()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("cm-ci/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(Unstarted::Client)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Unstarted::Runtime)?;
    Ok((client, runtime))
}

fn crate_names(args: &CrateNames) -> ExitCode {
    let file = args.file.display();
    let names = match crates::read(&args.file) {
        Ok(names) => names,
        Err(unusable) => {
            for problem in unusable {
                eprintln!("cm-ci: {file}: {problem}");
            }
            return ExitCode::from(2);
        }
    };
    let (client, runtime) = match http() {
        Ok(http) => http,
        Err(error) => {
            eprintln!("cm-ci: {error}");
            return ExitCode::FAILURE;
        }
    };
    let found = runtime.block_on(crates::ask(&client, &args.registry, &names));
    if found.missing.is_empty() && found.stopped.is_none() {
        println!("crates.io has every crate in {file}: {}", names.len());
        return ExitCode::SUCCESS;
    }
    for name in &found.missing {
        eprintln!("{name}: not on crates.io");
    }
    if !found.missing.is_empty() {
        eprintln!(
            "cm-ci: Trusted Publishing can't create a crate. For each one missing, its owner \
             publishes it once by hand, then adds its trusted publisher in the crate's settings \
             on crates.io. Do that before tagging the release"
        );
    }
    if let Some(stopped) = found.stopped {
        eprintln!("{stopped}");
    }
    ExitCode::FAILURE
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
            return answered(checked.map(|tag| tag.version.to_string()));
        }
        Command::ReleaseCi {
            tag,
            commit,
            repository,
            api,
            wait_seconds,
        } => {
            let git = Git::new(".");
            return answered(version::check(&git, &tag, &commit).map(|tag| {
                let reuse = ci::reuse(
                    &git,
                    &tag,
                    &api,
                    &repository,
                    Duration::from_secs(wait_seconds),
                );
                format!("version={}\nreuse={reuse}", tag.version)
            }));
        }
        Command::CrateNames(args) => return crate_names(&args),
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
    let (client, runtime) = match http() {
        Ok(http) => http,
        Err(error) => {
            eprintln!("cm-ci: {error}");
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
