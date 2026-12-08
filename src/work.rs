//! The work commands. Given `--worktree`, `claim` lays the worktree out for the card,
//! and the reports read the claim from `.cm/claim.json` there, do the Git and forge
//! work the report needs, clean up, and send it, again while the API gives no answer.

use std::future::Future;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::Ctx;
use crate::api::{self, Client, types};
use crate::error::Error;
use crate::git::{Oid, git};
use crate::id::Id;
use crate::plan::{RecipeKind, Remedy, Verdict, call, with};
use crate::worktree::{self, Checkout, ClaimFile, Kind, Pushed, Signer};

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
                crate::git::top(dir)?;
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
    let tip = match &args.worktree {
        Some(dir) => Some(crate::git::main_tip(dir)?),
        None => None,
    };
    let base = tip.as_ref().map(Oid::to_string).or(args.base.clone());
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
    if let (Some(dir), Some(base)) = (&args.worktree, &tip) {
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
            pushed: None,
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
    #[arg(long, requires = "worktree")]
    adopt: Vec<String>,
    /// Submit this commit, already on the target's main, instead of the worktree's work.
    /// In a worktree it is refused unless origin/main holds it after a fetch.
    #[arg(long)]
    commit: Option<String>,
    /// <input>/<cached input>/<output> tokens the harness reported for the claim.
    #[arg(long)]
    usage: Option<String>,
}

/// A file `--adopt` names: the revision of `kind`/`id` the result makes the accepted one.
struct Adopt {
    kind: &'static str,
    id: Id,
    path: String,
}

/// Every `--adopt`, read whole before anything is written: its kind a recipe kind, its id
/// an id, and no name given twice.
fn adoptions(checkout: &Checkout, given: &[String]) -> Result<Vec<Adopt>, Error> {
    if !given.is_empty() && matches!(checkout, Checkout::Branch { .. }) {
        return Err(Error::Input(
            "--adopt needs a repository that takes no pull requests".to_owned(),
        ));
    }
    let mut adopts: Vec<Adopt> = Vec::new();
    for adopt in given {
        let bad = |why: &str| Error::Input(format!("--adopt {adopt}: {why}"));
        let form = "<kind>/<id>=<path>";
        let (name, path) = adopt.split_once('=').ok_or_else(|| bad(form))?;
        let (kind, id) = name.split_once('/').ok_or_else(|| bad(form))?;
        let kind = <RecipeKind as clap::ValueEnum>::from_str(kind, false)
            .map_err(|_| bad("the kind is template, rule or skill"))?
            .word();
        let id: Id = id.parse().map_err(|why: String| bad(&why))?;
        if adopts.iter().any(|a| a.kind == kind && a.id == id) {
            return Err(bad("that name is adopted twice"));
        }
        adopts.push(Adopt {
            kind,
            id,
            path: path.to_owned(),
        });
    }
    Ok(adopts)
}

/// Registers each adopted file as `at`, a commit main holds, holds it, sending each again
/// while the API gives no answer: a registration of a revision the store holds is repeated.
/// Every file is read before the first is sent.
async fn register(
    dir: &Path,
    file: &ClaimFile,
    adopts: &[Adopt],
    at: &Oid,
) -> Result<Vec<types::Pin>, Error> {
    let bodies = adopts
        .iter()
        .map(|adopt| crate::git::revision(dir, &adopt.path, at))
        .collect::<Result<Vec<_>, Error>>()?;
    let mut pins = Vec::new();
    for (adopt, body) in adopts.iter().zip(bodies) {
        let registered = api::patiently(api::PATIENCE, || {
            let work = with(&file.epoch, file.lane.as_str())?;
            let (kind, id, claim, body) = (
                adopt.kind,
                adopt.id.clone(),
                file.claim.clone(),
                body.clone(),
            );
            Ok(async move {
                call!(
                    work,
                    register_revision,
                    kind,
                    id.as_str(),
                    Some(claim.as_str()),
                    &body
                )
            })
        })
        .await?;
        pins.push(types::Pin {
            hash: registered.hash,
            reference: registered.reference,
        });
    }
    Ok(pins)
}

/// What a worktree's work card submits: in a repository that takes pull requests, its
/// pushed branch, the pull request and the change's patch id; otherwise its commit,
/// pushed to main, with each adopted file registered there. Every refusal comes before the
/// push; after it, only steps that a second run picks up again.
async fn worked(
    dir: &Path,
    file: &mut ClaimFile,
    args: &SubmitArgs,
    adopts: &[Adopt],
) -> Result<(types::RevisionBody, Vec<types::Pin>), Error> {
    let summary = args.summary.as_deref().ok_or(Error::Input(
        "a work card's submission needs --summary".to_owned(),
    ))?;
    let title = summary.lines().next().unwrap_or_default();
    if title.trim().is_empty() {
        return Err(Error::Input(
            "--summary needs a first line: it is the commit's and the pull request's title"
                .to_owned(),
        ));
    }
    worktree::idle(dir, &file.checkout)?;
    match file.checkout.clone() {
        Checkout::Branch { name, base } => {
            let repo = worktree::forge_repo(dir)?;
            worktree::commit_all(dir, summary)?;
            let head = crate::git::head(dir)?;
            if git(dir, &["rev-list", "--count", &format!("{base}..{head}")])? == "0" {
                return Err(Error::Input(format!(
                    "{name} has no commit beyond its base: if the work is already merged, submit with --commit"
                )));
            }
            let tip = crate::git::main_tip(dir)?;
            let merge_base = crate::git::merge_base(dir, &tip, &head)?;
            let patch = worktree::patch_id(dir, &merge_base, &head)?;
            let listed = worktree::proposed(dir, &repo, &name, &head)?;
            git(
                dir,
                &[
                    "push",
                    "--quiet",
                    "--no-follow-tags",
                    "origin",
                    &format!("{head}:refs/heads/{name}"),
                ],
            )?;
            let pull = worktree::opened(dir, &repo, &name, &head, listed, title, summary)?;
            Ok((
                types::RevisionBody::PullBody(types::RevisionBodyPullBody {
                    head: head.to_string(),
                    kind: types::RevisionBodyPullBodyKind::Pull,
                    patch: patch.to_string(),
                    pull,
                }),
                Vec::new(),
            ))
        }
        Checkout::Detached { commit } => {
            worktree::direct_destination(dir)?;
            worktree::commit_all(dir, summary)?;
            let head = crate::git::head(dir)?;
            let pushed = match resumed(dir, file, &head)? {
                Some(pushed) => pushed,
                None => {
                    if head == commit {
                        return Err(Error::Input(
                            "the worktree has no commit beyond origin/main to submit".to_owned(),
                        ));
                    }
                    for adopt in adopts {
                        crate::git::revision(dir, &adopt.path, &head)?;
                    }
                    push_to_main(dir, file, &commit)?
                }
            };
            let head = crate::git::published(dir, pushed.as_str())?;
            let pins = register(dir, file, adopts, &head).await?;
            Ok((commit_revision(head.to_string()), pins))
        }
    }
}

/// The commit an earlier run of this claim pushed, when this run picks up from it: main
/// holds it, and `HEAD` is it or the commit it was replayed from. When the worker has gone
/// on working since, what is new is pushed instead. A push that never landed is forgotten.
/// One that landed and that main no longer holds was taken off main by someone, and is not
/// pushed again.
fn resumed(dir: &Path, file: &mut ClaimFile, head: &Oid) -> Result<Option<Oid>, Error> {
    let (commit, found, landed) = match &file.pushed {
        None => return Ok(None),
        Some(Pushed::Sending { commit, found }) => (commit.clone(), found.clone(), false),
        Some(Pushed::Landed { commit, found }) => (commit.clone(), found.clone(), true),
    };
    let tip = crate::git::main_tip(dir)?;
    match (crate::git::ancestor(dir, &commit, &tip)?, landed) {
        (true, _) if *head == commit || *head == found => Ok(Some(commit)),
        (false, true) => Err(Error::Input(format!(
            "main no longer holds {commit}, which this claim pushed: someone took it off main. If that was meant, give the claim back with `cm release --worktree {} --launch {} --reason <why>`; if it should land, push it to main yourself and submit with --commit {commit}",
            dir.display(),
            file.launch
        ))),
        (true, _) | (false, false) => {
            file.record(dir, None)?;
            Ok(None)
        }
    }
}

/// Puts the card's commits on main as a compare-and-swap: replayed onto the tip a fetch
/// read, and pushed only as a fast-forward of that tip while main still is it, three
/// times while main moves. A refusal while main stayed put is its own error. On any
/// failure the worktree is put back on the commit it was found at, so the next try starts
/// from the card's own commits. The pushed commit is returned.
fn push_to_main(dir: &Path, file: &mut ClaimFile, claim_base: &Oid) -> Result<Oid, Error> {
    let found = crate::git::head(dir)?;
    let pushed = replay_and_push(dir, file, claim_base, &found);
    match pushed {
        Ok(head) => Ok(head),
        Err(error) => match put_back(dir, &found) {
            Ok(()) => Err(error),
            Err(stuck) => Err(Error::Input(format!(
                "{error}; and the worktree could not be put back on {found}: {stuck}"
            ))),
        },
    }
}

fn put_back(dir: &Path, found: &Oid) -> Result<(), Error> {
    for state in ["rebase-merge", "rebase-apply"] {
        let path = git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-path", state],
        )?;
        if Path::new(&path).exists() {
            git(dir, &["rebase", "--abort"])?;
        }
    }
    git(dir, &["checkout", "--quiet", "--detach", found.as_str()]).map(|_| ())
}

/// Each push is recorded in the claim file before it is sent, and marked landed once main
/// holds it. A push Git says failed is asked about with a fetch: one that landed anyway is
/// the push, and one that did not is forgotten.
fn replay_and_push(
    dir: &Path,
    file: &mut ClaimFile,
    claim_base: &Oid,
    found: &Oid,
) -> Result<Oid, Error> {
    let mut bases = vec![claim_base.clone()];
    let mut refused: Option<(Oid, Error)> = None;
    for _ in 0..3 {
        let tip = crate::git::main_tip(dir)?;
        if let Some((before, error)) = refused.take()
            && before == tip
        {
            return Err(error);
        }
        let head = crate::git::head(dir)?;
        bases.push(crate::git::merge_base(dir, &head, &tip)?);
        let previous = nearest(dir, &head, &bases)?;
        git(
            dir,
            &[
                "rebase",
                "--quiet",
                "--no-rebase-merges",
                "--no-update-refs",
                "--no-autostash",
                "--onto",
                tip.as_str(),
                previous.as_str(),
            ],
        )?;
        let head = crate::git::head(dir)?;
        if head == tip {
            return Err(Error::Input(
                "nothing of the card's is left to push: main already holds every change".to_owned(),
            ));
        }
        if !crate::git::ancestor(dir, &tip, &head)? {
            return Err(Error::Input(format!(
                "{head} does not descend from main's tip {tip}"
            )));
        }
        let lease = format!("--force-with-lease=refs/heads/main:{tip}");
        let to = format!("{head}:refs/heads/main");
        let push = ["push", "--quiet", "--no-follow-tags", &lease, "origin", &to];
        let sending = Pushed::Sending {
            commit: head.clone(),
            found: found.clone(),
        };
        file.record(dir, Some(sending))?;
        let sent = git(dir, &push);
        if sent.is_ok() || crate::git::ancestor(dir, &head, &crate::git::main_tip(dir)?)? {
            let landed = Pushed::Landed {
                commit: head.clone(),
                found: found.clone(),
            };
            file.record(dir, Some(landed))?;
            return Ok(head);
        }
        file.record(dir, None)?;
        if let Err(error) = sent {
            bases.push(tip.clone());
            refused = Some((tip, error));
        }
    }
    match refused {
        Some((before, error)) if crate::git::main_tip(dir)? == before => Err(error),
        Some(_) | None => Err(Error::Input(
            "main moved on every push: try again".to_owned(),
        )),
    }
}

/// Of the candidate bases below `head`, the one every other is below: the claim's base, a
/// tip an earlier try was put on, or the merge base Git derives. Commits after it are the
/// card's.
fn nearest(dir: &Path, head: &Oid, bases: &[Oid]) -> Result<Oid, Error> {
    let mut below = Vec::new();
    for base in bases {
        if crate::git::ancestor(dir, base, head)? {
            below.push(base.as_str());
        }
    }
    let mut args = vec!["merge-base", "--independent"];
    args.extend(below);
    let printed = git(dir, &args)?;
    match printed.lines().collect::<Vec<_>>()[..] {
        [one] => Oid::parse(one).map_err(Error::Input),
        _ => Err(Error::Input(format!(
            "the card's commits under {head} have no one base: {}",
            printed.replace('\n', " ")
        ))),
    }
}

fn commit_revision(commit: String) -> types::RevisionBody {
    types::RevisionBody::CommitBody(types::RevisionBodyCommitBody {
        commit,
        kind: types::RevisionBodyCommitBodyKind::Commit,
    })
}

/// A named commit submits a work card's work: beyond the claim's base, not the base itself
/// or a commit main held before the claim.
fn beyond(dir: &Path, checkout: &Checkout, at: &Oid) -> Result<(), Error> {
    let base = match checkout {
        Checkout::Branch { base, .. } => base,
        Checkout::Detached { commit } => commit,
    };
    match at != base && crate::git::ancestor(dir, base, at)? {
        true => Ok(()),
        false => Err(Error::Input(format!(
            "{at} is not beyond the claim's base {base}: name the commit on main that holds the card's work"
        ))),
    }
}

/// Everything the command is given is read, and the claim's kind checked, before either arm
/// writes anything: a commit, a push, a pull request or a registration.
pub async fn submit(ctx: &Ctx, args: SubmitArgs) -> Result<(), Error> {
    let usage = usage(&args.usage)?;
    let mut held = Held::new(ctx, &args.holder)?;
    let (revision, adopts) = match (&mut held, &args.commit) {
        (Held::Worktree { file, .. }, _) if file.kind != Kind::Work => {
            return Err(Error::Input(
                "this claim is not a work card's: post a verdict or a bug card's result".to_owned(),
            ));
        }
        (Held::Worktree { dir, file }, Some(commit)) => {
            let adopts = adoptions(&file.checkout, &args.adopt)?;
            let at = crate::git::published(dir, commit)?;
            beyond(dir, &file.checkout, &at)?;
            let pins = register(dir, file, &adopts, &at).await?;
            (commit_revision(at.to_string()), pins)
        }
        (Held::Worktree { dir, file }, None) => {
            let adopts = adoptions(&file.checkout, &args.adopt)?;
            worked(dir, file, &args, &adopts).await?
        }
        (Held::Bare { .. }, Some(commit)) => (commit_revision(commit.clone()), Vec::new()),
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
        usage,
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
fn still_on(dir: &Path, file: &ClaimFile) -> Result<(), Error> {
    let Checkout::Detached { commit } = &file.checkout else {
        return Err(Error::Input(
            "this claim is a work card's: submit it".to_owned(),
        ));
    };
    let head = crate::git::head(dir)?;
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
            crate::git::published(dir, commit.as_deref().unwrap_or("HEAD"))?.to_string()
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
