//! The work commands. Given `--worktree`, `claim` lays the worktree out for the card,
//! and the reports read the claim from `.cm/claim.json` there, do the Git and forge
//! work the report needs, clean up, and send it, again while the API gives no answer.

use std::future::Future;
use std::path::PathBuf;

use serde::Serialize;

use crate::Ctx;
use crate::api::{self, Client, types};
use crate::error::Error;
use crate::git::git;
use crate::id::Id;
use crate::plan::{Remedy, Verdict, call, with};
use crate::worktree::{self, Checkout, ClaimFile, Kind, Signer};

#[derive(clap::Args)]
pub struct ClaimArgs {
    #[arg(long)]
    lane: Id,
    /// The launch a start recorded for this worker. Without it, a hand claim: cm makes a
    /// launch id, records the start with the work token, and prints the id.
    #[arg(long)]
    launch: Option<Id>,
    /// Only this card, or a gate, bug or child card under it. Needed with --worktree, so
    /// a worktree is only ever put on the card it was made for.
    #[arg(long)]
    card: Option<Id>,
    /// The commit of the target repository the worker's checkout is at (without --worktree).
    #[arg(long, conflicts_with = "worktree")]
    base: Option<String>,
    /// Put this worktree on the card's commit and lay out `.cm/` there.
    #[arg(long, requires = "card")]
    worktree: Option<PathBuf>,
    /// A folder inside the worktree to delete when the claim ends. Repeatable.
    #[arg(long, requires = "worktree")]
    reap: Vec<String>,
    /// The repository takes no pull requests: a work card works detached at origin/main
    /// and its result is committed straight to main.
    #[arg(long, requires = "worktree")]
    direct: bool,
}

/// Which claim a report is for: the one `.cm/claim.json` in a worktree holds for a
/// launch, or one named outright.
#[derive(clap::Args)]
pub struct Holder {
    #[arg(long, requires = "launch", conflicts_with_all = ["lane", "claim"])]
    worktree: Option<PathBuf>,
    #[arg(long, requires = "worktree")]
    launch: Option<Id>,
    #[arg(long, requires = "claim")]
    lane: Option<Id>,
    #[arg(long, requires = "lane")]
    claim: Option<String>,
}

pub enum Held {
    Worktree { dir: PathBuf, file: Box<ClaimFile> },
    Bare { epoch: Id, lane: Id, claim: String },
}

impl Held {
    fn new(ctx: &Ctx, holder: &Holder) -> Result<Self, Error> {
        match (
            &holder.worktree,
            &holder.launch,
            &holder.lane,
            &holder.claim,
        ) {
            (Some(dir), Some(launch), None, None) => {
                let file = ClaimFile::held(dir, launch)?;
                if ctx.epoch().is_ok_and(|e| *e != file.epoch) {
                    return Err(Error::Input(format!(
                        "the worktree's claim is in epoch {}",
                        file.epoch
                    )));
                }
                Ok(Self::Worktree {
                    dir: dir.clone(),
                    file: Box::new(file),
                })
            }
            (None, None, Some(lane), Some(claim)) => Ok(Self::Bare {
                epoch: ctx.epoch()?.clone(),
                lane: lane.clone(),
                claim: claim.clone(),
            }),
            _ => Err(Error::Input(
                "name the claim: --worktree with --launch, or --lane with --claim".to_owned(),
            )),
        }
    }

    fn epoch(&self) -> &Id {
        match self {
            Self::Worktree { file, .. } => &file.epoch,
            Self::Bare { epoch, .. } => epoch,
        }
    }

    fn lane(&self) -> &Id {
        match self {
            Self::Worktree { file, .. } => &file.lane,
            Self::Bare { lane, .. } => lane,
        }
    }

    fn claim(&self) -> &str {
        match self {
            Self::Worktree { file, .. } => &file.claim,
            Self::Bare { claim, .. } => claim,
        }
    }

    fn client(&self, signer: Signer) -> Result<Client, Error> {
        match signer {
            Signer::Lane => with(self.epoch(), self.lane().as_str()),
            Signer::Run => with(self.epoch(), "run"),
        }
    }
}

/// Sends a report that ends the claim. In a worktree it cleans up first, and a report
/// that never got an answer is kept in `.cm/unsent.json`.
async fn send<B, T, F, Fut>(
    held: &Held,
    signer: Signer,
    route: &'static str,
    body: &B,
    attempt: F,
) -> Result<T, Error>
where
    B: Serialize,
    F: Fn(Client) -> Fut,
    Fut: Future<Output = Result<T, Error>>,
{
    if let Held::Worktree { dir, file } = held {
        worktree::reap(dir, file, crate::tokens::now);
    }
    let answer = api::patiently(api::PATIENCE, || Ok(attempt(held.client(signer)?))).await;
    match (answer, held) {
        (Err(error), Held::Worktree { dir, file }) if error.retried() => {
            worktree::keep_unsent(dir, route, signer, file, body)?;
            Err(Error::Unsent(format!(
                "{route} got no answer ({error}); kept in {}",
                dir.join(worktree::UNSENT).display()
            )))
        }
        (answer, _) => answer,
    }
}

macro_rules! report {
    ($held:expr, $op:ident, $body:expr) => {
        report!($held, Signer::Lane, $op, $body)
    };
    ($held:expr, $signer:expr, $op:ident, $body:expr) => {{
        let body = $body;
        let (epoch, claim) = ($held.epoch().to_string(), $held.claim().to_owned());
        send($held, $signer, stringify!($op), &body, |client| {
            let (epoch, claim, body) = (epoch.clone(), claim.clone(), body.clone());
            async move { call!(client, $op, &epoch, &claim, &body) }
        })
        .await
    }};
}

fn usage(text: &Option<String>) -> Result<Option<types::Usage>, Error> {
    let Some(text) = text else {
        return Ok(None);
    };
    let parts: Vec<&str> = text.split('/').collect();
    let number = |p: &str| p.parse::<u64>().ok();
    match parts.as_slice() {
        [input, cached, output] => match (number(input), number(cached), number(output)) {
            (Some(input_tokens), Some(cached_input_tokens), Some(output_tokens)) => {
                Ok(Some(types::Usage {
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                }))
            }
            _ => Err(Error::Input(format!("--usage {text}: three whole numbers"))),
        },
        _ => Err(Error::Input(format!(
            "--usage {text}: <input>/<cached input>/<output>"
        ))),
    }
}

pub async fn claim(ctx: &Ctx, args: ClaimArgs) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    if let Some(dir) = &args.worktree {
        worktree::ready(dir, &args.reap)?;
    }
    let base = match (&args.worktree, &args.base) {
        (Some(dir), _) => Some(crate::git::main_tip(dir)?),
        (None, base) => base.clone(),
    };
    let work = with(epoch, args.lane.as_str())?;
    let launch = match args.launch {
        Some(launch) => launch,
        None => {
            let launch = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
            let body = types::StartBody {
                launch: launch.to_string(),
            };
            call!(
                work,
                record_start,
                epoch.as_str(),
                args.lane.as_str(),
                &body
            )?;
            launch
        }
    };
    let body = types::ClaimBody {
        base: base.clone(),
        card: args.card.as_ref().map(Id::to_string),
        launch: launch.to_string(),
    };
    let reply = api::patiently(api::PATIENCE, || {
        let (work, epoch, lane, body) = (
            with(epoch, args.lane.as_str())?,
            epoch.clone(),
            args.lane.clone(),
            body.clone(),
        );
        Ok(async move { call!(work, claim, epoch.as_str(), lane.as_str(), &body) })
    })
    .await;
    let reply = match reply {
        Err(Error::Refused(problem)) if problem.code == types::Code::NothingClaimable => {
            return ctx.show(
                &serde_json::json!({"claimed": null, "launch": launch}),
                || format!("nothing claimable on {}", args.lane),
            );
        }
        reply => reply?,
    };
    let claimed = match reply {
        types::ClaimReply::Claimed(claimed) => claimed,
        types::ClaimReply::Capped(capped) => {
            return ctx.show(&capped, || {
                format!(
                    "nothing claimed: only cards at their attempt cap, filed {}",
                    capped.bugs.join(" ")
                )
            });
        }
    };
    if let (Some(dir), Some(base)) = (&args.worktree, &base) {
        let mut file = ClaimFile {
            epoch: epoch.clone(),
            lane: args.lane.clone(),
            card: claimed.card.clone(),
            claim: claimed.claim.clone(),
            launch: launch.clone(),
            generation: claimed.generation,
            lease_until: claimed.lease_until,
            kind: worktree::kind(&claimed),
            checkout: Checkout::Detached {
                commit: base.clone(),
            },
            pins: claimed.pins.clone(),
            judges: claimed.judges.clone(),
            reap: args.reap.clone(),
        };
        let set_up = worktree::check_out(dir, &claimed, base, args.direct).and_then(|checkout| {
            file.checkout = checkout;
            worktree::lay_out(dir, &file, claimed.packet.as_deref().unwrap_or_default())
        });
        if let Err(error) = set_up {
            eprintln!(
                "cm: claim {} of launch {launch}: the worktree could not be set up, so it is given back: {error}",
                claimed.claim
            );
            let held = Held::Worktree {
                dir: dir.clone(),
                file: Box::new(file),
            };
            let body = types::Closing {
                reason: format!("the worktree could not be set up for the claim: {error}"),
                usage: None,
            };
            report!(&held, release, body)?;
            return Err(error);
        }
    }
    ctx.show(
        &serde_json::json!({"claimed": claimed, "launch": launch}),
        || {
            format!(
                "claimed {} (generation {}) as {}, launch {launch}{}",
                claimed.card,
                claimed.generation,
                claimed.claim,
                claimed
                    .lease_until
                    .map_or(String::new(), |end| format!(", lease until {end}"))
            )
        },
    )
}

pub async fn note(ctx: &Ctx, holder: &Holder, note: String) -> Result<(), Error> {
    let held = Held::new(ctx, holder)?;
    let body = types::NoteBody { note };
    let client = held.client(Signer::Lane)?;
    ctx.answer(&call!(
        client,
        add_note,
        held.epoch().as_str(),
        held.claim(),
        &body
    )?)
}

#[derive(clap::Args)]
pub struct SubmitArgs {
    #[command(flatten)]
    holder: Holder,
    /// What changed and how it was tested, for readers of the target repository. In a
    /// worktree it is the commit message of what the worker left uncommitted, and the
    /// pull request's body.
    #[arg(long)]
    summary: Option<String>,
    /// A template, rule or skill file the result makes the accepted one, as
    /// `<kind>/<id>=<path>` (a worktree of a repository that takes no pull requests).
    #[arg(long)]
    adopt: Vec<String>,
    /// Submit this commit, already on the target's main, instead of the worktree's work.
    /// In a worktree it is refused unless origin/main holds it after a fetch.
    #[arg(long)]
    commit: Option<String>,
    /// <input>/<cached input>/<output> tokens the harness reported for the claim.
    #[arg(long)]
    usage: Option<String>,
}

/// What a worktree's work card submits: in a repository that takes pull requests, its
/// pushed branch, the pull request and the change's patch id; otherwise its commit,
/// pushed to main, with each adopted file registered there.
async fn worked(
    dir: &std::path::Path,
    file: &ClaimFile,
    args: &SubmitArgs,
) -> Result<(types::RevisionBody, Vec<types::Pin>), Error> {
    let summary = args.summary.as_deref().ok_or(Error::Input(
        "a work card's submission needs --summary".to_owned(),
    ))?;
    let title = summary.lines().next().unwrap_or_default();
    match &file.checkout {
        Checkout::Branch { name, base } => {
            if !args.adopt.is_empty() {
                return Err(Error::Input(
                    "--adopt needs a repository that takes no pull requests".to_owned(),
                ));
            }
            worktree::commit_all(dir, summary)?;
            if git(dir, &["rev-list", "--count", &format!("{base}..HEAD")])? == "0" {
                return Err(Error::Input(format!(
                    "{name} has no commit beyond its base: if the work is already merged, submit with --commit"
                )));
            }
            git(
                dir,
                &[
                    "push",
                    "--quiet",
                    "origin",
                    &format!("HEAD:refs/heads/{name}"),
                ],
            )?;
            let open = worktree::gh(
                dir,
                &[
                    "pr",
                    "list",
                    "--head",
                    name,
                    "--state",
                    "open",
                    "--json",
                    "url",
                    "--jq",
                    ".[0].url // \"\"",
                ],
            )?;
            let pull = match open.is_empty() {
                false => open,
                true => {
                    let made = worktree::gh(
                        dir,
                        &[
                            "pr", "create", "--head", name, "--title", title, "--body", summary,
                        ],
                    )?;
                    made.lines().last().unwrap_or_default().to_owned()
                }
            };
            let tip = crate::git::main_tip(dir)?;
            let head = git(dir, &["rev-parse", "HEAD"])?;
            let merge_base = git(dir, &["merge-base", &tip, &head])?;
            let patch = worktree::patch_id(dir, &merge_base, &head)?;
            Ok((
                types::RevisionBody::PullBody(types::RevisionBodyPullBody {
                    head,
                    kind: types::RevisionBodyPullBodyKind::Pull,
                    patch,
                    pull,
                }),
                Vec::new(),
            ))
        }
        Checkout::Detached { commit } => {
            worktree::commit_all(dir, summary)?;
            if git(dir, &["rev-parse", "HEAD"])? == *commit {
                return Err(Error::Input(
                    "the worktree has no commit beyond origin/main to submit".to_owned(),
                ));
            }
            push_to_main(dir, commit)?;
            let head = crate::git::published(dir, "HEAD")?;
            let mut adopts = Vec::new();
            for adopt in &args.adopt {
                let (name, path) = adopt
                    .split_once('=')
                    .ok_or(Error::Input(format!("--adopt {adopt}: <kind>/<id>=<path>")))?;
                let (kind, id) = name
                    .split_once('/')
                    .ok_or(Error::Input(format!("--adopt {adopt}: <kind>/<id>=<path>")))?;
                let body = crate::git::revision(dir, path, &head)?;
                let work = with(&file.epoch, file.lane.as_str())?;
                let registered = call!(
                    work,
                    register_revision,
                    kind,
                    id,
                    Some(file.claim.as_str()),
                    &body
                )?;
                adopts.push(types::Pin {
                    hash: registered.hash,
                    reference: registered.reference,
                });
            }
            Ok((
                types::RevisionBody::CommitBody(types::RevisionBodyCommitBody {
                    commit: head,
                    kind: types::RevisionBodyCommitBodyKind::Commit,
                }),
                adopts,
            ))
        }
    }
}

/// Replays the card's commits, those after `base`, onto main's tip and pushes to main by
/// its full name, three times while main moves under the push; each retry replays from
/// the tip the last try was put on. What main dropped stays dropped. A push refused while
/// main stayed where it was is its own error.
fn push_to_main(dir: &std::path::Path, base: &str) -> Result<(), Error> {
    let mut previous = base.to_owned();
    let mut refused: Option<(String, Error)> = None;
    for _ in 0..3 {
        let tip = crate::git::main_tip(dir)?;
        if let Some((before, error)) = refused.take()
            && before == tip
        {
            return Err(error);
        }
        git(dir, &["rebase", "--quiet", "--onto", &tip, &previous])?;
        match git(dir, &["push", "--quiet", "origin", "HEAD:refs/heads/main"]) {
            Ok(_) => return Ok(()),
            Err(error) => {
                previous.clone_from(&tip);
                refused = Some((tip, error));
            }
        }
    }
    match refused {
        Some((before, error)) if crate::git::main_tip(dir)? == before => Err(error),
        Some(_) | None => Err(Error::Input(
            "main moved on every push: try again".to_owned(),
        )),
    }
}

fn commit_revision(commit: String) -> types::RevisionBody {
    types::RevisionBody::CommitBody(types::RevisionBodyCommitBody {
        commit,
        kind: types::RevisionBodyCommitBodyKind::Commit,
    })
}

pub async fn submit(ctx: &Ctx, args: SubmitArgs) -> Result<(), Error> {
    let held = Held::new(ctx, &args.holder)?;
    let (revision, adopts) = match (&held, &args.commit) {
        (Held::Worktree { dir, .. }, Some(commit)) => (
            commit_revision(crate::git::published(dir, commit)?),
            Vec::new(),
        ),
        (Held::Bare { .. }, Some(commit)) => (commit_revision(commit.clone()), Vec::new()),
        (Held::Worktree { dir, file }, None) => match file.kind {
            Kind::Work => worked(dir, file, &args).await?,
            Kind::Gate | Kind::Made => {
                return Err(Error::Input(
                    "this claim is not a work card's: post a verdict or a bug card's result"
                        .to_owned(),
                ));
            }
        },
        (Held::Bare { .. }, None) => {
            return Err(Error::Input(
                "without --worktree, name the submission with --commit".to_owned(),
            ));
        }
    };
    let body = types::ResultBody::Submission(types::ResultBodySubmission {
        adopts,
        kind: types::ResultBodySubmissionKind::Submission,
        revision,
        usage: usage(&args.usage)?,
    });
    ctx.answer(&report!(&held, submit_result, body)?)
}

#[derive(clap::Args)]
pub struct VerdictArgs {
    #[command(flatten)]
    holder: Holder,
    #[arg(long, value_enum)]
    verdict: Verdict,
    /// One finding, `<rubric row or new>=<text>`. Repeatable.
    #[arg(long)]
    finding: Vec<String>,
    /// For a ship gate: the merge commit the forge reports.
    #[arg(long)]
    merge_commit: Option<String>,
    /// For a ship gate: the target it merged into.
    #[arg(long)]
    target: Option<String>,
    #[arg(long)]
    usage: Option<String>,
}

/// A gate's verdict holds only while the worktree is still on the commit it judged.
fn still_on(dir: &std::path::Path, file: &ClaimFile) -> Result<(), Error> {
    let Checkout::Detached { commit } = &file.checkout else {
        return Err(Error::Input(
            "this claim is a work card's: submit it".to_owned(),
        ));
    };
    let head = git(dir, &["rev-parse", "HEAD"])?;
    match head == *commit {
        true => Ok(()),
        false => Err(Error::Input(format!(
            "HEAD moved to {head} from the judged {commit}"
        ))),
    }
}

pub async fn verdict(ctx: &Ctx, args: VerdictArgs) -> Result<(), Error> {
    let held = Held::new(ctx, &args.holder)?;
    if let Held::Worktree { dir, file } = &held {
        still_on(dir, file)?;
    }
    let findings = args
        .finding
        .iter()
        .map(|f| {
            let (row, text) = f
                .split_once('=')
                .ok_or(Error::Input(format!("--finding {f}: <row>=<text>")))?;
            Ok(types::FindingBody {
                row: row.to_owned(),
                text: text.to_owned(),
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let body = types::ResultBody::VerdictBody(types::ResultBodyVerdictBody {
        findings,
        kind: types::ResultBodyVerdictBodyKind::Verdict,
        merge_commit: args.merge_commit,
        target: args.target,
        usage: usage(&args.usage)?,
        verdict: args.verdict.into(),
    });
    ctx.answer(&report!(&held, submit_result, body)?)
}

#[derive(clap::Args)]
pub struct BugResultArgs {
    #[command(flatten)]
    holder: Holder,
    /// `resume` or `replace`; neither for a lane's bug card.
    #[arg(value_enum)]
    result: Option<Remedy>,
    /// The commit the result was made at; in a worktree, its HEAD by default, and refused
    /// unless origin/main holds it after a fetch, since the gate that judges it fetches it.
    #[arg(long)]
    commit: Option<String>,
    #[arg(long)]
    usage: Option<String>,
}

pub async fn bug_result(ctx: &Ctx, args: BugResultArgs) -> Result<(), Error> {
    let held = Held::new(ctx, &args.holder)?;
    let commit = match (&held, args.commit) {
        (Held::Worktree { dir, .. }, commit) => {
            crate::git::published(dir, commit.as_deref().unwrap_or("HEAD"))?
        }
        (Held::Bare { .. }, Some(commit)) => commit,
        (Held::Bare { .. }, None) => {
            return Err(Error::Input(
                "without --worktree, name the commit with --commit".to_owned(),
            ));
        }
    };
    let body = types::ResultBody::BugResult(types::ResultBodyBugResult {
        adopts: Vec::new(),
        kind: types::ResultBodyBugResultKind::Result,
        result: args.result.map(Into::into),
        revision: commit_revision(commit),
        usage: usage(&args.usage)?,
    });
    ctx.answer(&report!(&held, submit_result, body)?)
}

#[derive(clap::Args)]
pub struct CloseArgs {
    #[command(flatten)]
    holder: Holder,
    #[arg(long)]
    reason: String,
    #[arg(long)]
    usage: Option<String>,
}

#[derive(clap::Args)]
pub struct ReleaseArgs {
    #[command(flatten)]
    close: CloseArgs,
    /// Send it with the run token: the runner giving back a claim whose start it recorded.
    #[arg(long)]
    run: bool,
}

pub enum Closing {
    Ask(CloseArgs),
    Release(ReleaseArgs),
}

pub async fn close(ctx: &Ctx, closing: Closing) -> Result<(), Error> {
    let (args, signer) = match closing {
        Closing::Ask(args) => (args, None),
        Closing::Release(ReleaseArgs { close, run: false }) => (close, Some(Signer::Lane)),
        Closing::Release(ReleaseArgs { close, run: true }) => (close, Some(Signer::Run)),
    };
    let held = Held::new(ctx, &args.holder)?;
    let body = types::Closing {
        reason: args.reason,
        usage: usage(&args.usage)?,
    };
    let written = match signer {
        None => report!(&held, ask, body)?,
        Some(signer) => report!(&held, signer, release, body)?,
    };
    ctx.answer(&written)
}

#[derive(clap::Args)]
pub struct ChildArgs {
    #[command(flatten)]
    holder: Holder,
    /// The child's id; the file's name without its extension by default.
    #[arg(long)]
    card: Option<Id>,
    /// The child's lane.
    #[arg(long)]
    on: Id,
    #[arg(long)]
    file: PathBuf,
    #[arg(long)]
    at: String,
    /// Put the child in front of the bug card's subject: the subject waits for it.
    #[arg(long)]
    front: bool,
}

pub async fn child(ctx: &Ctx, args: ChildArgs) -> Result<(), Error> {
    let held = Held::new(ctx, &args.holder)?;
    let card = crate::stem(&args.file, args.card)?;
    let body = types::ChildBody {
        file: crate::git::registered(&args.file, &args.at)?,
        front: args.front,
        lane: args.on.to_string(),
    };
    let client = held.client(Signer::Lane)?;
    ctx.answer(&call!(
        client,
        create_child,
        held.epoch().as_str(),
        held.claim(),
        card.as_str(),
        &body
    )?)
}
