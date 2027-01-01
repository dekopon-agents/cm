//! `cm`: the cm API's command line. Each command is a thin call on the client generated
//! from the API's OpenAPI document. `--json` selects JSON output.

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::disallowed_methods))]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

/// The standard macro, but for its panic when standard error is closed, as by `2>&1 | head -n 1`:
/// what cm still has to do, such as recording a run, does not depend on who reads its words.
macro_rules! eprintln {
    () => {
        crate::say(format_args!(""))
    };
    ($($said:tt)*) => {
        crate::say(format_args!($($said)*))
    };
}

mod adjudicate;
mod api;
mod auth;
mod card_files;
mod chat_cases;
mod clobber;
mod compat;
mod config;
mod connector;
mod dataset;
mod error;
mod file_lock;
mod floor;
mod forecast;
mod git;
mod harness;
mod id;
mod lanes;
mod line;
mod origins;
mod permissions;
mod plan;
mod promises;
mod quota;
mod reason;
mod review;
mod run;
mod setup;
mod spawn;
mod spend;
mod strict;
mod telemetry;
mod tokens;
mod upgrade;
mod watch;
mod work;
mod worktree;

use std::cell::OnceCell;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::Value;

use error::Error;
use id::Id;

fn say(line: std::fmt::Arguments<'_>) {
    if let Err(error) = writeln!(std::io::stderr(), "{line}") {
        tracing::warn!(%error, "writing to standard error");
    }
}

const CLI_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("CM_BUILD_REVISION"),
    ")"
);

/// Lowercase hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Parser)]
#[command(
    name = "cm",
    version = CLI_VERSION,
    about = "The cm API's command line",
    max_term_width = 100
)]
#[command(
    after_help = "The API's address is CM_API, else api in the user's cm config \
(~/.config/cm/config.toml): https://, or http:// to a loopback IP address such as 127.0.0.1. \
A token is read, on every call, from \
<folder>/<epoch>/@<slot>.jwt or <folder>/<epoch>/<lane>.jwt. The folder is CM_TOKEN_DIR or \
~/.config/cm/tokens. See cm token --help for examples and cm token templates for defaults and permissions.\n\n\
cm wraps Git for a card: `cm claim --worktree` checks the card out, and `cm submit --worktree` \
commits, rebases onto main, pushes and registers. Run `cm submit` rather than committing, \
rebasing and pushing by hand. Use Git by hand only for what cm stops on, as the line it prints \
says. Git runs as you: a commit, checkout, fetch or push cm makes in a worktree runs that \
repository's hooks and uses your identity, signing, filters and credentials."
)]
struct Cli {
    /// The epoch and its token folder. Except for watch, defaults to CM_EPOCH, then the user's cm config.
    #[arg(long, global = true)]
    epoch: Vec<Id>,
    /// Print results as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The token signing key.
    #[command(subcommand)]
    Key(KeyCommand),
    /// List API permissions or mint and renew local tokens.
    #[command(subcommand,after_help=tokens::help())]
    Token(TokenCommand),
    /// Connectors: one scoped secret per hosted client, read-only by default, kept in
    /// <folder>/connectors/<name>.secret (admin token).
    #[command(subcommand, after_help = connector::help())]
    Connector(connector::Command),
    /// Subscription logins the API reads usage with, made on this machine (no token or API).
    #[command(subcommand)]
    Auth(auth::Command),
    /// Play written cases in fresh Slack threads and check the bot's replies.
    #[command(after_long_help = chat_cases::HELP)]
    ChatCases {
        /// TOML file naming the Slack channel, speakers and cases.
        file: PathBuf,
    },
    /// Subscription accounts, their order, usage and reserves.
    #[command(subcommand, after_help = quota::EXAMPLE)]
    Quota(quota::Command),
    /// Run or control an independent Claude Remote Control chat. Messages spend subscription usage.
    #[command(
        subcommand,
        after_help = "Example: cm operator start desk --profile blue"
    )]
    Operator(run::operator::Command),
    /// Update this machine's instruction files from the cards repository (Git fetch, no API).
    ///
    /// Create missing files. Replace only copies whose exact bytes were on main.
    /// Move local edits aside or commit them to main before running again.
    #[command(
        after_help = "Example: cm instructions --check --lanes epochs/demo.toml --settings settings.toml"
    )]
    Instructions(run::instructions::Args),
    /// Print the accepted preamble for a subagent (read).
    ///
    /// Each call makes one read-only preview. By default the output is the bare text.
    /// --json quotes it as a string for Codex. On failure cm writes only to stderr.
    #[command(after_help = r#"Claude Code
  agents=$(cm --epoch demo subagent --claude) && claude --agents "$agents"

Codex
  cm_prompt=$(cm --epoch demo subagent --json) && codex -c "developer_instructions=$cm_prompt""#)]
    Subagent {
        /// Print one general-purpose helper as JSON for Claude Code's --agents.
        #[arg(long)]
        claude: bool,
    },
    /// An epoch's lane table, its close and its prune.
    #[command(subcommand)]
    Epoch(EpochCommand),
    /// Ideas.
    #[command(subcommand)]
    Idea(plan::ideas::Command),
    /// Inspect study evidence and request another run.
    #[command(subcommand, after_help = plan::study::HELP)]
    Study(plan::study::Command),
    /// Inspect and judge changes to landed work.
    #[command(subcommand)]
    Clobber(clobber::Command),
    /// Cards.
    #[command(
        subcommand,
        after_help = format!("{}\n\nRead-only example from the planning checkout (one request for events)\n  cm card drafts --days 40 --settlements decisions.txt", plan::WAIT_HELP)
    )]
    Card(CardCommand),
    /// Cards parked outside an epoch.
    #[command(subcommand)]
    Limbo(LimboCommand),
    /// Claim a card on a lane (work token).
    Claim(work::ClaimArgs),
    /// Answer a named card on disputes (read and disputes work tokens). Replace uses
    /// gh to check for landed work and remove ship's queued entry.
    Answer(work::answer::Args),
    /// Leave a claim note for the card's next agent (work token).
    /// Use `cm card note` to write without a claim.
    Note {
        #[command(flatten)]
        holder: work::Holder,
        #[arg(long)]
        note: String,
    },
    /// A work card's submission (work token).
    ///
    /// cm wraps Git for the card, so run this rather than committing, rebasing and pushing by
    /// hand. In a worktree it commits what you left. On a direct card it rebases onto origin's
    /// main and pushes, and pushes again only when Git refuses because main moved. On a
    /// pull-request card it pushes the branch and opens the pull request. Only `cm run --loop`
    /// starts merge work and keeps the starting branch tip through submission.
    /// After a direct push:
    /// when cm cannot tell whether it landed, or after it the API gives no answer, refuses the
    /// token or asks for a newer cm, it stops, leaves HEAD where it is and prints, as its last
    /// line, the one `cm submit ... --commit <sha>` that finishes; a report that gets no answer
    /// is kept in .cm/unsent.json instead. Any other refusal after the push is final: cm prints
    /// it, says the commit is on main and names no command, since the same report sent again
    /// cannot change it. Use Git by hand only for what cm stops on.
    Submit(work::SubmitArgs),
    /// A gate card's verdict (work token).
    Verdict(work::VerdictArgs),
    /// A bug card's result (work token). Replace also needs read and uses gh to
    /// check for landed work and remove ship's queued entry.
    BugResult(work::BugResultArgs),
    /// File a bug card when the agent cannot continue. The current card waits on it (work token).
    Ask(work::CloseArgs),
    /// Give the card back (work token, or run for a claim it started).
    Release(work::ReleaseArgs),
    /// Cut the claim's lease short: the card is claimable again, and the holder's report
    /// still counts until another claim takes it. For a report that may still be on its way;
    /// otherwise give the card back (work token, or run for a claim it started).
    Lapse(work::LapseArgs),
    /// One agent, start to finish (work token). Model starts also need read for API login order.
    /// Claim the card into the worktree as `claim
    /// --worktree` does, run the command there with the packet on its standard input, and report
    /// what it left in .cm/result.json as `submit`, `verdict`, `bug-result`, `ask` or `release`
    /// would. For review and preflight, the harness must show that a command ran, even if it
    /// exited with an error. Otherwise cm gives the claim back without spending an attempt.
    /// A command that fails, leaves no result, or still runs with ten minutes of the lease
    /// left gives the claim back; so do a command that cannot start and any stop of cm's own Git
    /// before the report, with what stopped it. Only `cm run --loop` starts merge work
    /// in a fresh clone and submits its resolution to the existing pull request.
    /// A report that gets no answer, or is refused for
    /// its token or this cm's version, is kept in .cm/unsent.json, and `--resend` sends it.
    #[command(after_help = harness::WAIT_HELP)]
    Work(work::WorkArgs),
    /// Review a pull request or commit range in a fresh clone, without a claim.
    /// Ask the API for a login in provider-wide order after cloning (read and lane tokens).
    Review(review::Args),
    /// Record a harness run cm did not start: run a command, or read a finished Claude session
    /// (admin token).
    ///
    /// Either way the run is stored in the API under the --stage and --card you name, and counts
    /// in `cm spend` and toward a loop's spend_limit_usd with its cost, which one long session
    /// can move noticeably.
    ///
    /// After `--`, the command runs in this folder with this standard input, and its standard
    /// output passes through unchanged. cm exits as it did, even if the run could not be sent,
    /// and says on standard error what the run lacks. Counts need JSON output: --json for `codex
    /// exec`, --output-format json or stream-json for `claude -p`.
    ///
    /// With a session file, cm sums the usage of each model's replies, subagents included, and
    /// stores one run a model. Import a session once it has ended: a later import does not
    /// replace the first.
    #[command(
        after_help = "Runs go with the epoch's admin token. Without one they wait in the local outbox, and the next\n\
cm capture or cm spend push sends them. To mint one:\n  \
cm token mint --key <file> --template run:record:all --slot admin --for 10m\n\n\
For example:\n  \
cm capture --stage second-opinion --card topic -- codex exec --json -o verdict.md - < question.md\n  \
cm capture --stage operator --card operator ~/.claude/projects/<folder>/<session-id>.jsonl"
    )]
    Capture(spend::capture::Args),
    /// Ask the API whether one more job can start on this account (read and admit tokens).
    /// Prints the API's reason and exits non-zero if held. Does not reserve a start.
    /// For example, cm usage claude:example.
    Usage {
        /// codex or claude:<profile>.
        account: String,
        /// Include local refusals for this loop and check its settings for retired keys.
        /// Defaults to the configured settings path for refusals. Order and reserves live in the API.
        #[arg(long, value_name = "FILE")]
        settings: Option<PathBuf>,
    },
    /// Show list-price USD totals across all epochs since the last reset.
    #[command(
        after_help = r#"Retries pending sends, then reads every page of runs for each epoch with a token folder,
all with the read token of --epoch. Without any token folder it reads the outbox alone.
Includes unsent lines from the local outbox. Use cm spend push to import old lines.

Example: cm spend --json

Example settings.toml prices in USD per million tokens
[prices]
"example-model" = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }"#
    )]
    Spend {
        #[command(subcommand)]
        command: Option<SpendCommand>,
    },
    /// Write a child card under a bug or carding card's claim (work token; with --follows,
    /// read too). A stopped line queues a question for the loop to register.
    ///
    /// On a work lane, add --follows <card> for another try at that card's work or --new-line
    /// for new work. The header can supply `follows`. A child on disputes or mac takes neither.
    ///
    /// As with `card create`, two failed builds since the last ship or owner answer stop the
    /// new version. A build counts when it runs out of review rounds. Preflight returns do not count.
    ///
    /// Without `--at`, cm puts the file on origin's main itself, so commit and push nothing: one
    /// commit on main's tip holding that file alone, whatever else the checkout changed. The
    /// checkout may be detached or a second clone, and does not move. The file must be
    /// `<cards folder>/<epoch>/<id>.md`, in a folder main already holds, and its header must
    /// give this card's `name`, and `title`, `classes`, `repo` and `relies_on`. Any other file
    /// is refused before anything is pushed.
    ///
    /// With or without `--at`, a body line starting `Importance:` must give `must hold` (only
    /// the owner gives it), `should work`, `cheap guard` or `curiosity`. No line means
    /// `should work`.
    #[command(
        after_help = format!("{}\n\nFor example, the replacement of the failed card topic:\n  cm child --worktree . --launch \"$launch\" --on build --front \
--follows topic --file cards/rain/topic-2.md", git::filing_help())
    )]
    Child(work::ChildArgs),
    /// Per lane: claimable cards, capacity left, starts not yet claimed (run slot, epoch-bound loop template).
    #[command(
        after_help = "For a hand read in a separate token folder, mint just the bound permission:
  cm --epoch demo token mint --key signing.pem --template demand:read:epoch --slot run --sub sky --for 10m
  cm --epoch demo demand"
    )]
    Demand,
    /// Record an agent start and print its launch id (run token).
    Start {
        #[arg(long)]
        lane: Id,
    },
    /// Pause a lane and file its bug card on `disputes` (run token).
    Fault {
        #[arg(long)]
        lane: Id,
        #[arg(long)]
        reason: String,
    },
    /// File a stall's bug card on `disputes` (run token).
    Stall {
        #[arg(long)]
        lane: Id,
        #[arg(long)]
        card: Id,
        #[arg(long)]
        reason: String,
    },
    /// Write the daily copy of the store (run token).
    Copy,
    /// Run the starts, faults, stalls and daily copy duties (run and read tokens).
    /// With --loop, renew tokens, ask the API which login may start each agent,
    /// including readers for adjudication, and run ships. With --once, print the start counts
    /// and exit non-zero if a duty failed. Adding --worktree to --once runs the ship script inline, which
    /// can wait two hours. Run that pass in the background or allow enough time for it
    /// to finish. Both shipping modes need the ship token.
    Run(run::RunArgs),
    /// Drive the cards the owner names before everything else. Only the owner calls one.
    ///
    /// Give the owner's words with --word. Without the call, put the cards in line as
    /// usual. Nothing checks who called it. Both loops log the words.
    ///
    /// By default the hold covers the whole epoch. Only the named cards, their gates,
    /// bugs and children can start. Faults, stalls, adjudication, releases and copies wait.
    ///
    /// With --repo, that family gets first use of free slots. Other repositories can
    /// use the rest, even on the same lane. Competing starts in the named repository
    /// wait across all lanes, including review and ship. Ordinary duties continue.
    /// Checking a competing start can read its card and fetch its pinned commit.
    ///
    /// Work that is already running finishes. The standing loop on this machine yields
    /// its passes to this run and resumes by itself afterwards.
    ///
    /// It exits when nothing under the cards remains or all that remains is blocked, including
    /// by the spend limit or either account ceiling, and logs why. It waits for capacity and
    /// hourly ceilings. One runs at a time, and it keeps the version of cm it started with.
    ///
    /// SIGTERM: starts nothing new, sees running work through, then exits; that can take an
    /// hour or more. A second SIGTERM, or Ctrl-C, exits now and leaves the work running with
    /// nobody renewing its tokens.
    #[command(
        after_long_help = "For example, beside a loop that runs with the same files:\n  \
cm motorcade --card topic-1 --card topic-2 --word \"motorcade for topic 1 and 2\" --every 30 \
--key signing.pem --lanes lanes.toml --settings settings.toml\n  \
cm motorcade --repo example/widgets --card patch --word \"motorcade for patch in example/widgets only\" \
--every 30 --key signing.pem --lanes lanes.toml --settings settings.toml"
    )]
    Motorcade(run::MotorcadeArgs),
    /// Wait for an operator decision, silent loop, start hold or API outage (read tokens).
    /// Repeat --epoch to select epochs. Without it, watch every epoch with a read token.
    Watch(watch::Args),
    #[command(hide = true)]
    ShipWorker(run::ShipWorker),
    #[command(hide = true)]
    AdjudicateWorker(run::AdjudicateWorker),
    /// Live cards with disputes first, the lanes and the costs (read token).
    ///
    /// Shows a local motorcade only on the runner’s machine and login with the same state
    /// directory. Uses no extra requests. Example: cm board --archived
    Board {
        /// Append the newest 50 finished cards, including archived ones.
        #[arg(long)]
        archived: bool,
        /// Read every page of finished cards, 50 per request.
        #[arg(long, requires = "archived")]
        all: bool,
    },
    /// Hold a work card until someone unparks it (read and plan tokens).
    #[command(after_help = "Example: cm park card-9 --note \"Wait for the maintenance window\"")]
    Park {
        card: Id,
        /// Tell the next builder why the card is on hold.
        #[arg(long)]
        note: String,
    },
    /// Lift a park and any wait a builder set. Other holds still apply (read and plan tokens).
    #[command(after_help = "Example: cm unpark card-9")]
    Unpark { card: Id },
    /// What holds a card, its gates and the next action (read token).
    ///
    /// Builders do cards. Readers handle preflight, review and adjudication. Researchers run
    /// studies and evals. Later stages come from the local lane table configured for cm work.
    ///
    /// Shows a local motorcade only on the runner’s machine and login with the same state
    /// directory. May read up to eight missing ancestors per snapshot. Example: cm why topic-1
    Why {
        card: Id,
        /// Lane table file. Defaults to the user's cm config or lanes.toml beside it.
        #[arg(long)]
        lanes: Option<PathBuf>,
    },
    /// A card's packet: a claim's with --generation, else one built from the card (read token).
    ///
    /// With --generation, that claim's packet as its agent received it (or with a work
    /// token, --lane and --claim). Without, one cm builds from the card's view and the view of
    /// the card it is filed on and of the cards their histories name (its gates among them): its text, standing
    /// and history, every verdict's findings and every submission's revision. The last plain
    /// line is the SHA-256 of the text above it, which `decide` and `escalate` are given.
    #[command(
        after_help = "Example: cm packet --card fix-index --generation 2 --with rule/review=review.md"
    )]
    Packet {
        #[arg(long)]
        card: Id,
        #[arg(long)]
        generation: Option<u64>,
        /// With --generation, replace a rule, skill or template with the text of FILE.
        /// Repeat for different names. The API rebuilds the packet in one read-only
        /// request (1 MiB total). --json includes the ordered parts when available.
        #[arg(long, requires = "generation", value_name = "KIND/ID=FILE")]
        with: Vec<String>,
        #[arg(long, requires_all = ["claim", "generation"])]
        lane: Option<Id>,
        #[arg(long, requires = "lane")]
        claim: Option<String>,
    },
    /// Read sealed forecast receipts and finished cards' predictions (read token).
    #[command(subcommand)]
    Forecast(forecast::Command),
    /// The cards waiting on a decision, oldest first (read token).
    Yields,
    /// A yield's moves that would go through now, and those refused (read token).
    Moves {
        #[arg(long)]
        card: Id,
    },
    /// A lane's live cards in claim order, and what holds each (read token).
    Queue {
        #[arg(long)]
        lane: Id,
    },
    /// Take a move on a yield with its why (adjudicate and read tokens).
    ///
    /// Before a move is sent, every commit and `path:line@commit` the why's evidence cites
    /// must resolve in a local checkout, and the packet `cm packet --card` builds now must
    /// still hash to --packet-sha256; otherwise each problem is named and nothing is sent. cm
    /// adds a `[provenance]` table: cm's version, the model and effort from CM_MODEL and
    /// CM_EFFORT, the session from CLAUDE_CODE_SESSION_ID or CODEX_THREAD_ID, the packet's
    /// SHA-256, and the full commit each citation resolved to.
    #[command(
        after_help = format!("Replace requires --file, --at and --on. Omit them for other moves.\n{}\n\n\
        When cm moves lists replace, use the hash from cm packet\n  \
        cm decide --card 'a~bug~1' replace --file a-2.md --at HEAD --on build \
        --why-file why.toml --packet-sha256 \"$hash\"\n\n\
        Before checking the why, cm reads the published file and counts failed builds on the subject's line.\n\
        {}\n\
        At two it prints the history and stops without filing a stop card.\n\
        A refused replace wrote nothing on the yield. If the file was refused, correct it, push it and\n\
        retry with the new commit. For a stopped line or unlisted move, use `cm escalate`.", git::filing_help(), line::COUNT_RULE)
    )]
    Decide {
        #[arg(long)]
        card: Id,
        #[arg(value_enum, value_name = "MOVE")]
        move_word: api::types::MoveWord,
        #[command(flatten)]
        replacement: adjudicate::ReplacementArgs,
        #[command(flatten)]
        why: adjudicate::WhyArgs,
    },
    /// Escalate a yield to disputes, with its why: `decide escalate` (adjudicate and read tokens).
    Escalate {
        #[arg(long)]
        card: Id,
        #[command(flatten)]
        why: adjudicate::WhyArgs,
    },
    /// Export training rows for one epoch (read token).
    #[command(subcommand, after_help = dataset::HELP)]
    Dataset(dataset::Command),
    /// cm events --since 8h reads the last eight hours in one request (read token).
    #[command(
        group(clap::ArgGroup::new("range").required(true).args(["since", "after", "all"])),
        override_usage = "cm events --since 8h [OPTIONS]
       cm events --all [OPTIONS]                         # Send the whole log
       cm events --after <SEQ> --lineage <ID> [OPTIONS]  # Tail the log"
    )]
    Events {
        /// Read events at or after the cutoff. Give whole minutes, hours or days (30m, 8h, 3d).
        #[arg(long, value_name = "SPAN", allow_hyphen_values = true, value_parser = plan::event_span)]
        since: Option<u64>,
        /// Fetch the whole log to start a complete history.
        #[arg(long)]
        all: bool,
        /// Resume after the last sequence number from the previous page.
        #[arg(long, value_name = "SEQ", requires = "lineage")]
        after: Option<u64>,
        /// Use the lineage from that page. A changed lineage returns the whole log.
        #[arg(long, value_name = "ID", conflicts_with_all = ["since", "all"])]
        lineage: Option<String>,
    },
    /// The API's version, schema, oldest cm accepted, runner and copy ages (no token).
    Health,
    /// This cm against the live API.
    #[command(subcommand)]
    Api(ApiCommand),
    /// Template, rule and skill revisions.
    #[command(subcommand)]
    Revision(RevisionCommand),
    /// Release, ship, cancel, reset a counter of, resume or continue a card, with a reason
    /// (admin and read tokens).
    Force(plan::ForceArgs),
    /// Put a daily copy back (admin token).
    #[command(
        after_help = "For example:\n  cm restore --copy <copy> --reason \"the store lost this morning's writes\""
    )]
    Restore {
        #[arg(long)]
        copy: String,
        /// Why the copy is put back, in one line. Required, and kept in the history.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Packet faults and the claims they touched.
    #[command(subcommand)]
    Taint(TaintCommand),
    /// Replace this cm with a release: the given version, or the oldest the API accepts.
    Upgrade { version: Option<String> },
}

#[derive(Subcommand)]
enum ApiCommand {
    /// Whether this cm reads every answer the API can send (no token): compares the document
    /// it was built from with the API's /openapi.json on each route this cm has. Exits
    /// non-zero on a grant format mismatch or an unreadable route or schema.
    Check,
    /// For cm's own CI: the least bump, patch or minor, that a release of the checked-out
    /// commit needs over the newest cm-X.Y.Z tag here. A minor when the client at that tag
    /// cannot read an answer this commit's document gives, or Cargo.toml already says one.
    #[command(hide = true)]
    Floor {
        /// A folder in the checkout.
        #[arg(default_value = ".")]
        checkout: PathBuf,
    },
}

#[derive(Subcommand)]
enum SpendCommand {
    /// Import old spend lines and retry outstanding sends.
    #[command(
        after_help = "Sends one request per pending run, with its own epoch's token. Renew a finished epoch's tokens first\n(cm --epoch <epoch> token renew --key <file> --lanes lanes.toml). Runs of an epoch with no token folder stay unsent.\nA second push skips stored runs. A session's run that met an earlier import counts as imported_before: that import stands.\nExample: cm spend push --settings settings.toml"
    )]
    Push {
        /// Runner settings for pricing old runs with unknown cost.
        #[arg(long)]
        settings: Option<PathBuf>,
    },
    /// Reconcile all local harness starts and endings, including draft checks.
    /// With --json, print a JSON array with one entry per start.
    Attempts,
    /// Start counting from zero without deleting history. Type reset on a terminal to confirm.
    Reset,
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Make a signing key in a new 0600 file, and print its public half as the API takes it.
    New {
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Show named scope lists and required bindings, without a key or API call.
    Templates {
        /// Include local TOML [templates] definitions.
        #[arg(long)]
        templates: Option<PathBuf>,
    },
    /// Write <epoch>/@<slot>.jwt or <epoch>/<lane>.jwt, mode 0600. Prints only the path.
    Mint {
        #[arg(long)]
        key: PathBuf,
        #[command(flatten)]
        selection: tokens::Selection,
        /// Service file to write. Defaults to the slot of the first built-in choice.
        #[arg(long)]
        slot: Option<String>,
        /// Required exactly when a scope requires a lane binding.
        #[arg(long)]
        lane: Option<Id>,
        /// How long it is good for, such as 30m, 24h or 30d; negative for an expired one.
        #[arg(long = "for", allow_hyphen_values = true, value_parser = tokens::seconds)]
        good_for: i64,
        /// Actor in the event log. Defaults to the slot or lane name, except lane run uses lane-run.
        #[arg(long)]
        sub: Option<String>,
    },
    /// Renew matching read, run and supervisor files for 24 hours. Supply --lanes
    /// to include existing model and ship files. Remint changed lists by hand.
    Renew {
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        lanes: Option<PathBuf>,
        /// Shorten the six-hour renewal window.
        #[arg(long, default_value = "6h", value_parser = tokens::seconds)]
        within: i64,
    },
}

#[derive(Subcommand)]
enum EpochCommand {
    /// Seed or update the epoch from a lane table: register its recipe files (plan),
    /// accept the first revision of any name with none accepted (admin), apply it (admin).
    ///
    /// The table is read at HEAD, and must be the one origin/main holds now. As the reason
    /// for the change, cm sends the subject and full ID of the published commit that last
    /// changed the table file, or just the ID if the subject is empty. Each changed table
    /// costs one snapshot.
    ///
    /// Before cm sends the table to a running epoch, it prints the lanes the table adds and
    /// drops (read). Without a read token it says it can't compare, and sends it. A lane is
    /// dropped only once it holds no live card, and its name can't be used again in that epoch.
    ///
    /// A claude-print kit names its models by full ID, such as claude-opus-5-6. A table with
    /// an alias such as opus is refused before anything is sent.
    ///
    /// To look first, `cm epoch preview` shows the packets the table would hand out, from the
    /// files on disk.
    #[command(after_help = "For example:\n  cm --epoch demo epoch apply epochs/demo.toml")]
    Apply { file: PathBuf },
    /// Show the packets a lane table would hand out as one card goes down one lane (read).
    ///
    /// Writes nothing, here or in the API. The table, every file it names and the card are read
    /// from the disk, committed or not, so an edit is seen before it is published. The table and
    /// the card must each be in a Git checkout, and the files the table names in the table's own.
    /// The epoch need not have the table or the card.
    ///
    /// Prints one line a claim, in the order the claims are made: the lane, the card, its kind,
    /// and the packet's size in bytes or `no packet`. --json has the packet texts. It follows
    /// one card down one lane: run it again for another.
    #[command(
        after_help = "For example:\n  cm --epoch demo epoch preview epochs/demo.toml --lane build --file cards/demo/card-9.md"
    )]
    Preview {
        /// The lane table.
        table: PathBuf,
        /// The lane the card goes down.
        #[arg(long)]
        lane: Id,
        /// The card's file, named `<card>.md`: its name is the card's id. The lane must fit it, and its relies_on must be
        /// empty: the preview holds no other card.
        #[arg(long)]
        file: PathBuf,
    },
    /// Close the epoch once every card in it has shipped or been cancelled (admin).
    Close,
    /// Prune a closed epoch's events (admin).
    Prune,
}

#[derive(Subcommand)]
enum LimboCommand {
    /// Show arrivals in order, including cards that have since moved on (read).
    List {
        /// Include arrivals whose original cards have been archived.
        #[arg(long)]
        archived: bool,
    },
}

// Clap can waive a required argument when it conflicts with one already given.
// Each sweep option must therefore conflict with the single-card arguments itself.
const SINGLE_REPIN: [&str; 3] = ["card", "file", "at"];

#[derive(Subcommand)]
enum CardCommand {
    /// Archive shipped or cancelled work cards and lane bugs (plan).
    ///
    /// Name up to 500 cards or give an age. Their gates and bugs go with them.
    /// This moves no file. Undo it with cm card unarchive.
    ///
    /// By age, cm sends one request per 500 eligible cards, oldest first. It skips
    /// parked cards, cards brought back and cards with live gates or bugs. Run the
    /// same command again after an interruption to finish the rest.
    #[command(
        group(clap::ArgGroup::new("selection").required(true).args(["card", "ended_before"])),
        after_help = "Examples:\n  cm card archive one two --reason \"finished together\"\n  cm card archive --ended-before 7d --reason \"finished more than a week ago\""
    )]
    Archive {
        /// Up to 500 card ids in this epoch.
        card: Vec<Id>,
        /// Select cards older than this age, such as 30m, 24h or 7d.
        #[arg(long, allow_hyphen_values = true, value_parser = tokens::seconds, value_name = "DURATION")]
        ended_before: Option<i64>,
        /// One line for the card history.
        #[arg(long)]
        reason: String,
    },
    /// Bring back up to 500 archived cards in one request (plan).
    ///
    /// They stay shipped or cancelled. Archiving by age skips cards brought back.
    #[command(after_help = "Example:\n  cm card unarchive one --reason \"keep visible\"")]
    Unarchive {
        /// Card ids in this epoch.
        #[arg(required = true)]
        card: Vec<Id>,
        /// One line for the card history.
        #[arg(long)]
        reason: String,
    },
    /// Move connected planned work cards together (read and plan, or admin after submission).
    ///
    /// Run on main in the card files' checkout. To enter an epoch, cm rewrites the pinned
    /// files under CM_CARDS_DIR (default: cards/ if present, else here), commits them
    /// together and pushes to main. To park cards in limbo, cm writes no files.
    Move(plan::Move),
    /// Check a promise declaration against the exact draft bytes offline and print it as JSON.
    Promises {
        /// The local card draft.
        #[arg(long, value_name = "CARD")]
        file: PathBuf,
        /// The writer's version 1 JSON declaration.
        #[arg(long, value_name = "FILE")]
        declaration: PathBuf,
    },
    /// Run preflight on a draft from disk without registering it (plan, read and admit).
    ///
    /// The API compiles a packet for the destination lane. cm runs the preflight judge in a
    /// temporary checkout detached at the base, saves the result, removes the checkout
    /// and sends the verdict with usage and session. It prints the verdict, each finding
    /// and the line's refusals and limit.
    ///
    /// An accept or fix needs a command result in the judge's events. A nonzero exit
    /// counts. If no command ran, cm reports blocked. Fix the tools or event stream
    /// and check again without spending a refusal.
    ///
    /// Planning and delivery use plan. The read token lists accounts. The admit token
    /// asks the API for the judge's login in provider-wide order before spawn.
    ///
    /// Give --lanes where cm's config names no lane table. A harness line that says
    /// {permissions} needs permissions.toml, in the folder above the lane table's:
    ///
    /// cm card check drafts/topic.md --lane build --at <SHA> --lanes lanes/lanes.toml --settings settings.toml
    ///
    /// If delivery fails, cm prints where to find the result and how to retry the verdict
    /// without running the judge again. An incomplete run can leave findings there too.
    ///
    /// Exit 0 on accept. `cm card create` skips preflight only if this is the card's newest
    /// check, the bytes and lane are the same, and every recipe revision in the packet is
    /// still accepted.
    ///
    /// Exit 1 on fix. Revise the file and check it again. Exit 2 on blocked, a missing or
    /// invalid result, check_limit or another failure. At check_limit, stop and leave the
    /// draft unregistered for batch review. The judge does not run.
    Check(run::CheckDraft),
    /// List design drafts needing a decision and factory files awaiting registration (read).
    ///
    /// Reads local HEAD and one events page. The first read covers the epoch.
    /// Later reads ask for changes. A restore can return the whole epoch again.
    /// A listing says nothing about approval or readiness to build.
    #[command(after_help = plan::drafts::HELP)]
    Drafts(plan::drafts::Args),
    /// Create a card from its file at a commit on origin/main, on a lane (plan; with
    /// follows or --replaces, read too).
    ///
    /// Without --lane or a header lane, cm reads the configured lane table and prints
    /// its choice. For kind = "study", "eval" or "design", the study lane must list
    /// the repo. For "build", exactly one model lane besides study and rules must list
    /// it. Without kind, exactly one model lane must list it, counting study and rules.
    ///
    /// On a work lane, omitting follows starts a new line. For another try, put
    /// follows = "topic" in the header or give --follows topic. The header and flags must
    /// agree on lane and follows. A card on disputes or mac takes neither line option.
    ///
    /// With a predecessor, cm counts builds that spent their review rounds since the line
    /// last shipped or the owner last answered. Preflight fixes don't count. At two, the
    /// new version is neither pushed nor registered. The line is printed as
    /// `cm card show --line` prints it, and its stop card `<line>-stopped`
    /// is queued on main for disputes unless one is waiting. With run, cm also registers it.
    ///
    /// A header that doesn't close, doesn't parse or names another card is refused, changing
    /// nothing. So is a body line starting `Importance:` that gives
    /// none of `must hold` (only the owner gives it), `should work`, `cheap guard` and
    /// `curiosity`. No line means `should work`.
    ///
    /// To join or redo planned cards, write the whole new card and name them with --replaces and
    /// a --reason. It is one write or none, and prints the new card's place in line, each card
    /// it replaced and each card that now waits on it.
    ///
    /// Without `--at`, from a checkout on main: a file main lacks is committed alone,
    /// pushed to main and registered at that commit; one main holds as written is
    /// registered at the commit that last changed it, so running it again is safe; one main
    /// holds with other content is refused. The commit cm makes is built from the file's
    /// bytes as read, so no Git hook or filter runs for it.
    #[command(
        after_help = format!(r#"{}

For example, cards/topic.md in epoch demo:
+++
name = "cmrn:demo:card/topic"
title = "Measure retry delays"
classes = ["change"]
repo = "example/tools"
relies_on = []
kind = "study"
+++

  cm card create --file cards/topic.md
  cm card create --lane build --follows topic --file cards/topic-2.md
  cm card create --lane build --file cards/both.md --replaces topic --replaces other --reason "one change does both""#, git::filing_help())
    )]
    Create {
        /// The card's id; the file's name without its extension by default.
        #[arg(long)]
        card: Option<Id>,
        /// Override kind. Must agree with any lane in the header.
        #[arg(long)]
        lane: Option<Id>,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        at: Option<String>,
        #[command(flatten)]
        said: line::Said,
        #[command(flatten)]
        replaces: plan::Replaces,
    },
    /// Move a planned card to another lane, swap it with a card on its belt (plan, read), or
    /// change which of its lane's models it names (admin, read).
    #[command(
        after_help = "For example:\n  cm card edit --card card-9 --lane build --reason \"it needs the build lane's model\"\n  cm card edit --card card-9 --model claude-opus-5-6",
        group = clap::ArgGroup::new("change").required(true).args(["lane", "swap", "model"])
    )]
    Edit {
        #[arg(long)]
        card: Id,
        #[arg(long)]
        lane: Option<Id>,
        #[arg(long)]
        swap: Option<Id>,
        /// The model a waiting work card names, one its lane lists, or `default` to name none.
        /// Needs the admin token. A re-pin puts back the model the card's file names.
        #[arg(long, value_name = "NAME")]
        model: Option<String>,
        /// Why the card moves, in one line. Required with --lane, and kept in the card's
        /// history. A swap and a model take none.
        #[arg(long, conflicts_with_all = ["swap", "model"])]
        reason: Option<String>,
    },
    /// Move a waiting work card to the front of its lane and show what it still waits for (plan, read).
    ///
    /// The cards it passes keep their order. Show them alongside work in progress,
    /// unshipped dependencies, who parked the card and why, and any remaining waits for
    /// cards, UTC dates, releases or deployments, even if it is already first.
    /// Use cm why to follow the chain.
    #[command(
        after_help = "For example:\n  cm card first --card card-9 --dry-run\n  cm why card-9"
    )]
    First {
        #[arg(long)]
        card: Id,
        /// Print the same and move nothing (read).
        #[arg(long)]
        dry_run: bool,
    },
    /// Move a card to a newer revision of its file, or with --behind every planned card whose
    /// file changed on main (plan, read).
    ///
    /// After pushing corrected card files, run it once with --behind. It fetches the cards
    /// checkout's origin/main and, in every epoch folder main holds, re-pins each planned work
    /// card whose file there differs from its pin, printing a line for each. The tokens are
    /// --epoch's. It only prints a working or submitted card whose file moved, a card whose
    /// file is gone from main and a folder the API knows no epoch by. A refused re-pin is
    /// printed and the rest go on, and then it exits non-zero. Cards already at main's text are
    /// left alone, so nothing printed means nothing was behind. A re-pin cancels the card's
    /// preflight, starts a new one, and drops the accepts it had.
    ///
    /// Re-pinning is also how a rubric replaced for cause drops the accepts read under the
    /// old one: accept the new rubric, then re-pin each card whose accepts should go, and
    /// the re-pin drops them.
    #[command(
        override_usage = "cm card repin --card <CARD> --file <FILE> --at <AT> --reason <REASON> [OPTIONS]\n       cm card repin --behind [--cards <FOLDER>] [--dry-run] [OPTIONS]",
        after_help = "For example:\n  cm card repin --card card-9 --file cards/card-9.md --at HEAD --reason \"acceptance 2 named a file that moved\"\n  cm card repin --behind --cards cards --dry-run"
    )]
    Repin {
        #[arg(long, required_unless_present = "behind")]
        card: Option<Id>,
        #[arg(long, required_unless_present = "behind")]
        file: Option<PathBuf>,
        #[arg(long, required_unless_present = "behind")]
        at: Option<String>,
        /// Why the card moves to this revision, in one line, kept in the card's history.
        /// Required, except with --behind, which by default names the commit that changed
        /// the file.
        #[arg(long)]
        reason: Option<String>,
        /// Re-pin every planned work card whose file on origin/main differs from its pin.
        #[arg(long, conflicts_with_all = SINGLE_REPIN)]
        behind: bool,
        /// With --behind only, the folder containing <epoch>/<card>.md. Defaults to CM_CARDS_DIR.
        #[arg(long, value_name = "FOLDER", requires = "behind", conflicts_with_all = SINGLE_REPIN)]
        cards: Option<PathBuf>,
        /// With --behind only, fetch main and print the same lines without re-pinning (read).
        #[arg(long, requires = "behind", conflicts_with_all = SINGLE_REPIN)]
        dry_run: bool,
    },
    /// Cancel a card, saying what becomes of the cards that rely on it (plan, read).
    ///
    /// Refused when it would end a card being built: working, submitted, or planned with an
    /// earlier submission. `cm force ... cancel` ends one. Checks submitted pull
    /// requests with gh and removes ship's queued entries on a landing refusal.
    Cancel {
        #[arg(long)]
        card: Id,
        #[arg(long)]
        reason: String,
        #[arg(long, value_enum)]
        dependents: plan::Dependents,
    },
    /// Clear a landing mark after verifying a revert or failed enqueue (read, plan).
    ///
    /// Reads the card and records your reason. This bypasses the forge check.
    /// Verify that nothing is queued or pending and no change remains on main.
    /// An empty queue alone cannot settle an unanswered enqueue.
    #[command(
        after_help = "Example: cm card clear-landing --card topic --reason 'Reverted on main in 123abcd'"
    )]
    ClearLanding {
        /// Work card whose landing you checked.
        #[arg(long)]
        card: Id,
        /// How you verified the revert or failed attempt, in one line.
        #[arg(long)]
        reason: String,
    },
    /// File a bug card on a card by hand (plan, read).
    ///
    /// Refused when the card or one of its gate cards is working, since filing closes its
    /// claim; `cm force ... release` ends it.
    Bug {
        #[arg(long)]
        card: Id,
        #[arg(long)]
        reason: String,
    },
    /// Leave a note on any card without a claim, or record the owner's answer on one.
    #[command(
        after_help = "For example, the owner's answer on the version that failed:\n  cm card note --card topic-2 --answer \"$commit\" \
--note \"keep the first half and try once more\""
    )]
    Note {
        #[arg(long)]
        card: Id,
        /// The words. With --answer, the owner's.
        #[arg(long)]
        note: String,
        /// Service slot or lane name. For a lane named like a service use --lane.
        #[arg(long = "as", value_name = "NAME", default_value = "plan")]
        name: Id,
        /// Use this lane file even if a service has the same name.
        #[arg(long, conflicts_with_all=["name","answer"])]
        lane: Option<Id>,
        /// The full id of the commit that holds the owner's answer (admin, read). It carries
        /// the owner's own answer only, and restarts that card's line: failed builds before it
        /// no longer count. Put it on the version that failed; a card on disputes or mac is
        /// refused.
        #[arg(long, value_name = "COMMIT", conflicts_with = "name")]
        answer: Option<String>,
    },
    /// One card with its transitions, lanes and notes in write order (read).
    ///
    /// Each transition is a write that changed the card: when, who, from what state to what,
    /// the counters it moved and why. The lane trail is each lane the card went down and why.
    /// Both begin at the first write recorded with them, which is named: earlier writes are
    /// only in the history that --json prints.
    Show {
        #[arg(long)]
        card: Id,
        /// Print the versions, refusal reasons and owner answers in order. Only builds
        /// that spent their review rounds since the last ship or answer count toward two.
        /// Run in the cards checkout to identify answered stop cards. With --json, print
        /// the API's read. This files nothing. See `cm card stop` to file the question.
        #[arg(long)]
        line: bool,
    },
    /// Wait for one work card to ship, return for repair or merge, or stop (read).
    ///
    /// A cancellation, park or blocking bug on disputes stops the wait. An unclaimed
    /// return counts immediately. After the first read, a new return counts even if
    /// a builder has already reclaimed the card. A current shipment or stop wins.
    /// Prints one line, or one object with card, outcome and reason with --json.
    #[command(after_help = plan::WAIT_HELP)]
    Wait {
        /// Work card id, including archived work.
        #[arg(long)]
        card: Id,
    },
    /// Show a work card's line and file its question on disputes at two failed builds.
    ///
    /// From the cards checkout, run `cm card stop --card topic` with any version.
    /// The read token gets the history. Only builds that spent their review rounds
    /// since the last ship or owner answer count. Preflight fixes stay visible.
    ///
    /// Below two, cm only prints the line and count. At two, it names any waiting
    /// question. Otherwise it needs Git access to push the question to origin/main
    /// and the run token to register it on disputes. If registration is unconfirmed,
    /// run the same command again. No draft is needed and the versions stay unchanged.
    Stop {
        #[arg(long)]
        card: Id,
    },
    /// Agent work by kind for one card, or by shipped card with medians (read, gh).
    Work {
        #[arg(long)]
        card: Option<Id>,
    },
}

#[derive(Subcommand)]
enum RevisionCommand {
    /// Register a template, rule or skill revision from a file at a commit on origin/main
    /// (plan; or work, with --lane and --claim, on a lane that adopts).
    Register {
        #[arg(long, value_enum)]
        kind: api::types::RecipeKind,
        #[arg(long)]
        id: Id,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        at: String,
        #[arg(long, requires = "claim")]
        lane: Option<Id>,
        #[arg(long, requires = "lane")]
        claim: Option<String>,
    },
    /// Make a registered revision the accepted one by hand (admin). Name the mark it
    /// replaces, as `revision register` printed it, or --first when the name has none.
    Accept {
        #[arg(long, value_enum)]
        kind: api::types::RecipeKind,
        #[arg(long)]
        id: Id,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        at: String,
        #[arg(long, conflicts_with = "first", required_unless_present = "first")]
        replaces: Option<String>,
        #[arg(long)]
        first: bool,
    },
}

#[derive(Subcommand)]
enum TaintCommand {
    /// Report a packet fault, and which packets it touched (admin).
    Report(plan::TaintArgs),
    /// The claims packet faults touched: one fault's, or an epoch's (read).
    List {
        /// The CMRN of a fault's bug card.
        #[arg(long, conflicts_with = "of", required_unless_present = "of")]
        bug: Option<String>,
        /// Every touched claim of this epoch.
        #[arg(long)]
        of: Option<Id>,
    },
}

/// What every command is given beside its own arguments.
pub struct Ctx {
    epoch: Option<Id>,
    default_epoch: OnceCell<Id>,
    config: OnceCell<config::Config>,
    pub json: bool,
}

impl Ctx {
    fn new(epoch: Option<Id>, json: bool) -> Self {
        Self {
            epoch,
            default_epoch: OnceCell::new(),
            config: OnceCell::new(),
            json,
        }
    }

    fn config(&self) -> Result<&config::Config, Error> {
        if let Some(config) = self.config.get() {
            return Ok(config);
        }
        let config = config::Config::read()?;
        Ok(self.config.get_or_init(|| config))
    }

    fn lane_table(
        &self,
        given: Option<&std::path::Path>,
    ) -> Result<(PathBuf, lanes::Lanes), Error> {
        let path = given.map_or_else(|| self.config()?.lanes(), |p| Ok(p.to_owned()))?;
        let table = run::read_lanes(&path)?;
        Ok((path, table))
    }

    pub fn epoch(&self) -> Result<&Id, Error> {
        if let Some(epoch) = self.epoch.as_ref().or_else(|| self.default_epoch.get()) {
            return Ok(epoch);
        }
        let epoch = match std::env::var("CM_EPOCH") {
            Ok(text) => text.parse().map_err(Error::EpochEnvironment)?,
            Err(std::env::VarError::NotPresent) => {
                self.config()?.epoch.clone().ok_or(Error::MissingEpoch)?
            }
            Err(error) => return Err(Error::EpochEnvironment(error.to_string())),
        };
        Ok(self.default_epoch.get_or_init(|| epoch))
    }

    /// Prints `value` as JSON with --json, otherwise `plain`.
    pub fn show(
        &self,
        value: &impl Serialize,
        plain: impl FnOnce() -> String,
    ) -> Result<(), Error> {
        self.show_on(Out::Stdout, value, plain)
    }

    /// [`Self::show`], on the stream `out` names.
    pub fn show_on(
        &self,
        out: Out,
        value: &impl Serialize,
        plain: impl FnOnce() -> String,
    ) -> Result<(), Error> {
        let text = match self.json {
            true => serde_json::to_string(value).map_err(|e| Error::Input(e.to_string()))?,
            false => plain(),
        };
        out.line(text);
        Ok(())
    }

    /// Prints an answer: as JSON with --json, otherwise its plain fields on one line.
    pub fn answer(&self, value: &impl Serialize) -> Result<(), Error> {
        self.answer_on(Out::Stdout, value)
    }

    /// [`Self::answer`], on the stream `out` names.
    pub fn answer_on(&self, out: Out, value: &impl Serialize) -> Result<(), Error> {
        let json = serde_json::to_value(value).map_err(|e| Error::Input(e.to_string()))?;
        self.show_on(out, &json, || line(&json, ""))
    }
}

/// The stream of cm's own that a line, or an agent's standard output, goes to.
#[derive(Clone, Copy, PartialEq)]
pub enum Out {
    Stdout,
    Stderr,
}

impl Out {
    fn line(self, text: impl std::fmt::Display) {
        match self {
            Self::Stdout => println!("{text}"),
            Self::Stderr => eprintln!("{text}"),
        }
    }
}

/// An answer's scalar fields as `key=value`, nested ones with their path, lists of names by
/// their names and other lists by count.
fn line(value: &Value, at: &str) -> String {
    let Value::Object(map) = value else {
        return scalar(value);
    };
    let path = |key: &str| match at {
        "" => key.to_owned(),
        _ => format!("{at}.{key}"),
    };
    map.iter()
        .map(|(key, inner)| match inner {
            Value::Object(_) => line(inner, &path(key)),
            Value::Array(items) if items.iter().all(Value::is_string) => {
                let items: Vec<String> = items.iter().map(scalar).collect();
                format!("{}=[{}]", path(key), items.join(","))
            }
            Value::Array(items) => format!("{}=[{}]", path(key), items.len()),
            _ => format!("{}={}", path(key), scalar(inner)),
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn scalar(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The id a file names when none is given: its name without its extension.
pub fn stem(file: &std::path::Path, given: Option<Id>) -> Result<Id, Error> {
    match given {
        Some(id) => Ok(id),
        None => file
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or(Error::Input(format!("{} names no file", file.display())))?
            .parse()
            .map_err(Error::Input),
    }
}

async fn run(cli: Cli) -> Result<ExitCode, Error> {
    if cli.epoch.len() > 1 && !matches!(cli.command, Command::Watch(_)) {
        return Err(Error::Input(
            "only watch accepts more than one --epoch".into(),
        ));
    }
    let ctx = Ctx::new(cli.epoch.first().cloned(), cli.json);
    match cli.command {
        Command::Key(KeyCommand::New { out }) => {
            let public = tokens::new_key(&out)?;
            ctx.show(&serde_json::json!({"key": out, "public": public}), || {
                public.clone()
            })
        }
        Command::Token(TokenCommand::Templates { templates }) => {
            tokens::Templates::load(templates.as_deref())?.show(&ctx)
        }
        Command::Token(TokenCommand::Mint {
            key,
            selection,
            slot,
            lane,
            good_for,
            sub,
        }) => {
            let epoch = ctx.epoch()?;
            let scopes = selection.resolve()?;
            let first = selection
                .choices
                .first()
                .ok_or_else(|| Error::Input("give --template".into()))?;
            let slot = tokens::Slot::select(slot.as_deref(), lane.as_ref(), first)?;
            let file = tokens::mint_in(
                &tokens::root()?,
                &tokens::read_key(&key)?,
                epoch,
                slot,
                scopes,
                sub.as_deref().unwrap_or(slot.subject()),
                good_for,
            )?;
            ctx.show(&serde_json::json!({"token": file}), || {
                file.display().to_string()
            })
        }
        Command::Token(TokenCommand::Renew { key, within, lanes }) => {
            let table = lanes.as_deref().map(run::read_lanes).transpose()?;
            let rows = table.as_ref().map_or(&[][..], |t| t.body.lanes.as_slice());
            let result =
                tokens::renew(&tokens::read_key(&key)?, ctx.epoch()?, rows, false, within)?;
            for warning in result.warnings {
                eprintln!("cm: {warning}");
            }
            let files = result.files;
            ctx.show(&serde_json::json!({"renewed": files}), || {
                let names: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
                format!("renewed {}: {}", names.len(), names.join(" "))
            })
        }
        Command::Auth(command) => auth::run(&ctx, command).await,
        Command::ChatCases { file } => return chat_cases::run(&ctx, &file),
        Command::Instructions(args) => return args.run(&ctx),
        Command::Operator(command) => run::operator::run(&ctx, command).await,
        Command::Subagent { claude } => plan::subagent(&ctx, claude).await,
        Command::Quota(command) => quota::run(&ctx, command).await,
        Command::Connector(command) => connector::run(&ctx, command).await,
        Command::Epoch(EpochCommand::Apply { file }) => plan::apply(&ctx, &file).await,
        Command::Epoch(EpochCommand::Preview { table, lane, file }) => {
            plan::preview(&ctx, &table, &lane, &file).await
        }
        Command::Epoch(EpochCommand::Close) => plan::close(&ctx).await,
        Command::Epoch(EpochCommand::Prune) => plan::prune(&ctx).await,
        Command::Limbo(LimboCommand::List { archived }) => plan::limbo(&ctx, archived).await,
        Command::Card(CardCommand::Archive {
            card,
            ended_before,
            reason,
        }) => plan::archive(&ctx, card, ended_before, reason).await,
        Command::Card(CardCommand::Unarchive { card, reason }) => {
            plan::unarchive(&ctx, card, reason).await
        }
        Command::Card(CardCommand::Move(args)) => args.run(&ctx).await,
        Command::Study(command) => plan::study::run(&ctx, command).await,
        Command::Idea(command) => plan::ideas::run(&ctx, command).await,
        Command::Card(CardCommand::Promises { file, declaration }) => {
            promises::check(&file, &declaration)
        }
        Command::Card(CardCommand::Check(args)) => return args.run(&ctx).await,
        Command::Card(CardCommand::Drafts(args)) => args.run(&ctx).await,
        Command::Card(CardCommand::Create {
            card,
            lane,
            file,
            at,
            said,
            replaces,
        }) => {
            let card = stem(&file, card)?;
            plan::create_card(&ctx, card, lane, &file, at.as_deref(), said, replaces).await
        }
        Command::Card(CardCommand::Edit {
            card,
            lane,
            swap,
            model,
            reason,
        }) => plan::edit(&ctx, &card, lane, swap, model, reason).await,
        Command::Card(CardCommand::First { card, dry_run }) => {
            plan::first(&ctx, &card, dry_run).await
        }
        Command::Card(CardCommand::Repin {
            card,
            file,
            at,
            reason,
            behind,
            cards,
            dry_run,
        }) => match (behind, card, file, at) {
            (true, ..) => plan::repin_behind(&ctx, cards, reason, dry_run).await,
            (false, Some(card), Some(file), Some(at)) => {
                plan::repin(&ctx, &card, &file, &at, reason).await
            }
            (false, ..) => Err(Error::Input(
                "give --card, --file and --at, or --behind".to_owned(),
            )),
        },
        Command::Card(CardCommand::Cancel {
            card,
            reason,
            dependents,
        }) => plan::cancel(&ctx, &card, reason, dependents).await,
        Command::Card(CardCommand::ClearLanding { card, reason }) => {
            run::landing::manual(&ctx, &card, reason).await
        }
        Command::Card(CardCommand::Bug { card, reason }) => plan::bug(&ctx, &card, reason).await,
        Command::Card(CardCommand::Note {
            card,
            note,
            name,
            lane,
            answer: None,
        }) => {
            let slot = lane
                .as_ref()
                .map_or_else(|| tokens::Slot::named(&name), tokens::Slot::from);
            plan::note(&ctx, &card, note, slot).await
        }
        Command::Card(CardCommand::Note {
            card,
            note,
            answer: Some(commit),
            ..
        }) => plan::note_answer(&ctx, &card, commit, note).await,
        Command::Card(CardCommand::Show { card, line: false }) => {
            plan::show_card(&ctx, &card).await
        }
        Command::Card(CardCommand::Show { card, line: true }) => line::show(&ctx, &card).await,
        Command::Card(CardCommand::Wait { card }) => return plan::wait(&ctx, &card).await,
        Command::Card(CardCommand::Stop { card }) => line::stop(&ctx, &card).await,
        Command::Card(CardCommand::Work { card }) => spend::card_work(&ctx, card.as_ref()).await,
        Command::Claim(args) => work::claim(&ctx, args).await,
        Command::Answer(args) => work::answer::run(&ctx, args).await,
        Command::Spend { command: None } => spend::show(&ctx).await,
        Command::Spend {
            command: Some(SpendCommand::Push { settings }),
        } => spend::push(&ctx, settings.as_deref()).await,
        Command::Spend {
            command: Some(SpendCommand::Attempts),
        } => harness::attempt::show(&ctx),
        Command::Spend {
            command: Some(SpendCommand::Reset),
        } => spend::reset(&ctx),
        Command::Work(args) => work::work(&ctx, args).await,
        Command::Review(args) => review::run(ctx, args).await,
        Command::Capture(args) => return spend::capture::run(&ctx, args).await,
        Command::Usage { account, settings } => {
            run::usage(&ctx, &account, settings.as_deref()).await
        }
        Command::Note { holder, note } => work::note(&ctx, &holder, note).await,
        Command::Submit(args) => work::submit(&ctx, args).await,
        Command::Verdict(args) => work::verdict(&ctx, args).await,
        Command::BugResult(args) => work::bug_result(&ctx, args).await,
        Command::Ask(args) => work::close(&ctx, work::Closing::Ask(args)).await,
        Command::Release(args) => work::close(&ctx, work::Closing::Release(args)).await,
        Command::Lapse(args) => work::lapse(&ctx, args).await,
        Command::Child(args) => work::child(&ctx, args).await,
        Command::Park { card, note } => plan::apply_edit(&ctx, &card, plan::Edit::Park(note)).await,
        Command::Unpark { card } => plan::apply_edit(&ctx, &card, plan::Edit::Unpark).await,
        Command::Why { card, lanes } => plan::why(&ctx, &card, lanes.as_deref()).await,
        Command::Demand => plan::demand(&ctx).await,
        Command::Start { lane } => plan::start(&ctx, &lane).await,
        Command::Fault { lane, reason } => plan::fault(&ctx, &lane, reason).await,
        Command::Stall { lane, card, reason } => plan::stall(&ctx, &lane, &card, reason).await,
        Command::Copy => plan::copy(&ctx).await,
        Command::Run(args) => run::run(&ctx, args).await,
        Command::Motorcade(args) => run::motorcade(&ctx, args).await,
        Command::ShipWorker(worker) => worker.run(&ctx).await,
        Command::AdjudicateWorker(worker) => worker.run(&ctx).await,
        Command::Watch(args) => args.run(&ctx, cli.epoch).await,
        Command::Board { archived, all } => plan::board(&ctx, archived, all).await,
        Command::Packet {
            card,
            generation: Some(generation),
            with,
            lane,
            claim,
        } => plan::packet(&ctx, &card, generation, lane.zip(claim), &with).await,
        Command::Packet {
            card,
            generation: None,
            ..
        } => adjudicate::packet(&ctx, &card).await,
        Command::Clobber(command) => command.run(&ctx).await,
        Command::Forecast(forecast::Command::List) => forecast::list(&ctx).await,
        Command::Yields => adjudicate::yields(&ctx).await,
        Command::Moves { card } => adjudicate::moves(&ctx, &card).await,
        Command::Queue { lane } => adjudicate::queue(&ctx, &lane).await,
        Command::Decide {
            card,
            move_word,
            replacement,
            why,
        } => adjudicate::take(&ctx, &card, move_word, replacement, why).await,
        Command::Escalate { card, why } => {
            adjudicate::take(
                &ctx,
                &card,
                api::types::MoveWord::Escalate,
                Default::default(),
                why,
            )
            .await
        }
        Command::Dataset(command) => command.run(&ctx).await,
        Command::Events {
            since,
            after,
            lineage,
            ..
        } => plan::events(&ctx, since, after, lineage).await,
        Command::Health => plan::health(&ctx).await,
        Command::Api(ApiCommand::Check) => compat::check(&ctx).await,
        Command::Api(ApiCommand::Floor { checkout }) => floor::show(&ctx, &checkout),
        Command::Revision(RevisionCommand::Register {
            kind,
            id,
            file,
            at,
            lane,
            claim,
        }) => plan::register_revision(&ctx, kind, &id, &file, &at, lane.zip(claim)).await,
        Command::Revision(RevisionCommand::Accept {
            kind,
            id,
            file,
            at,
            replaces,
            first: _,
        }) => plan::accept_revision(&ctx, kind, &id, &file, &at, replaces).await,
        Command::Force(args) => plan::force(&ctx, args).await,
        Command::Restore { copy, reason } => plan::restore(&ctx, copy, reason).await,
        Command::Taint(TaintCommand::Report(args)) => plan::taint(&ctx, args).await,
        Command::Taint(TaintCommand::List { bug, of }) => plan::tainted(&ctx, bug, of).await,
        Command::Upgrade { version } => {
            let (version, binary) = upgrade::upgrade(version).await?;
            ctx.show(
                &serde_json::json!({"version": version, "binary": binary}),
                || format!("cm {version} is now {}", binary.display()),
            )
        }
    }?;
    Ok(ExitCode::SUCCESS)
}

/// A draft check distinguishes a fix (1) from a check that could not finish (2).
fn main() -> ExitCode {
    if let Err(error) = spawn::reset_sigchld() {
        eprintln!("cm: could not reset SIGCHLD: {error}");
        return ExitCode::FAILURE;
    }
    run_main()
}

#[tokio::main(flavor = "current_thread")]
async fn run_main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(refused) => {
            // A loop restarted on a release that refuses its arguments can go back.
            let gone = run::go_back(&refused, |given| Ctx::new(given, false).epoch().cloned());
            if let Err(error) = gone {
                eprintln!("cm: {error}");
            }
            refused.exit()
        }
    };
    let repeats = match &cli.command {
        Command::Run(args) => args.loop_mode && !args.check,
        Command::Motorcade(_) => true,
        _ => false,
    };
    if repeats {
        run::logging::run(execute(cli)).await
    } else {
        execute(cli).await
    }
}

async fn with_telemetry(cli: Cli) -> Result<ExitCode, Error> {
    let configured = match &cli.command {
        // Local commands and vendor login never call the cm API.
        Command::Auth(_)
        | Command::Key(_)
        | Command::Token(_)
        | Command::ChatCases { .. }
        | Command::Instructions(_)
        | Command::Spend {
            command: Some(SpendCommand::Attempts | SpendCommand::Reset),
        }
        | Command::Api(ApiCommand::Floor { .. }) => return Box::pin(run(cli)).await,
        Command::Run(args) if !args.check => run::traces(args)?,
        Command::Motorcade(args) => run::motorcade_traces(args)?,
        _ => None,
    };
    // Keep the large loop future off the stack as the trace context wraps it.
    telemetry::run(configured, Box::pin(run(cli))).await
}

async fn execute(cli: Cli) -> ExitCode {
    let checking = matches!(
        cli.command,
        Command::Card(CardCommand::Check(_)) | Command::ChatCases { .. }
    );
    match with_telemetry(cli).await {
        Ok(code) => code,
        Err(error @ (Error::Stale(_) | Error::Unsent(_))) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
        Err(error) => {
            run::logging::diagnostic!("cm: {error}");
            if checking {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    #[test]
    fn the_command_line_is_well_formed() {
        super::Cli::command().debug_assert();
    }

    #[test]
    fn public_help_calls_agents_by_role() {
        fn check(command: &mut clap::Command) {
            for help in [command.render_help(), command.render_long_help()] {
                let text = help.to_string().to_ascii_lowercase();
                for word in ["worker", "reviewer", "adjudicator"] {
                    assert!(!text.contains(word), "{help}");
                }
                assert!(
                    !text.contains("on owner") && !text.contains("on `owner`"),
                    "{help}"
                );
            }
            for sub in command.get_subcommands_mut() {
                if !sub.is_hide_set() && sub.get_name() != "help" {
                    check(sub);
                }
            }
        }
        check(&mut super::Cli::command());
    }
}
