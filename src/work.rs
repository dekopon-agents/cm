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
/// an id, and no name given twice, ids compared regardless of ASCII case as the API does.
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
        let same = |a: &Adopt| a.kind == kind && a.id.as_str().eq_ignore_ascii_case(id.as_str());
        if adopts.iter().any(same) {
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
/// pushed to main, with each adopted file registered there. Every refusal cm can make
/// comes before the push. After a direct push, a failure names the one command that
/// reports the pushed commit; a plain submit never picks up from an earlier one.
async fn worked(
    dir: &Path,
    file: &ClaimFile,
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
            if crate::git::head(dir)? == commit {
                return Err(Error::Input(
                    "the worktree has no commit beyond origin/main to submit".to_owned(),
                ));
            }
            let pushed = push_to_main(dir, file, &commit, adopts, args)?;
            let past = |error: Error| match error {
                Error::Stale(_) | Error::Unsent(_) => error,
                error => Error::Input(format!(
                    "{error}. {pushed} is on main: report it with `{}`",
                    report_command(dir, file, &pushed, args)
                )),
            };
            let head = crate::git::published(dir, pushed.as_str()).map_err(past)?;
            let pins = register(dir, file, adopts, &head).await.map_err(past)?;
            Ok((commit_revision(head.to_string()), pins))
        }
    }
}

/// The one command that reports `commit`, already on main, for this claim with what this
/// submit was given: what a failure past a direct push prints.
fn report_command(dir: &Path, file: &ClaimFile, commit: &Oid, args: &SubmitArgs) -> String {
    let quoted = |text: &str| match text
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_-./=:@%+~,".contains(&b))
    {
        true => text.to_owned(),
        false => format!("'{}'", text.replace('\'', r"'\''")),
    };
    let mut words = vec![
        "cm submit --worktree".to_owned(),
        quoted(&dir.display().to_string()),
        format!("--launch {} --commit {commit}", file.launch),
    ];
    for adopt in &args.adopt {
        words.push(format!("--adopt {}", quoted(adopt)));
    }
    if let Some(usage) = &args.usage {
        words.push(format!("--usage {}", quoted(usage)));
    }
    words.join(" ")
}

/// How a try to put the card on main ended without a push main took: with the worktree
/// put back on the commit it was found at, or left as it is, when a push may have landed or
/// the folder is no longer this claim's.
struct Stop {
    error: Error,
    put_back: bool,
}

fn back(error: Error) -> Stop {
    Stop {
        error,
        put_back: true,
    }
}

fn stay(error: Error) -> Stop {
    Stop {
        error,
        put_back: false,
    }
}

/// Puts the card's commits on main as a compare-and-swap: replayed onto the tip a fetch
/// read, and pushed only as a fast-forward of that tip while main still is it, three
/// times while main moves. The pushed commit is returned, with `HEAD` on it. On a failure
/// the worktree is put back on the commit it was found at, so the next try starts from the
/// card's own commits, unless a push may have landed, or a later claim holds the folder.
fn push_to_main(
    dir: &Path,
    file: &ClaimFile,
    claim_base: &Oid,
    adopts: &[Adopt],
    args: &SubmitArgs,
) -> Result<Oid, Error> {
    let found = crate::git::head(dir)?;
    let stop = match replay_and_push(dir, file, claim_base, adopts, args) {
        Ok(head) => return Ok(head),
        Err(stop) => stop,
    };
    if !stop.put_back {
        return Err(stop.error);
    }
    let error = stop.error;
    if let Err(Error::Stale(why)) = file.still_held(dir) {
        return Err(Error::Stale(format!("{error}; and {why}")));
    }
    match put_back(dir, &found) {
        Ok(()) => Err(error),
        Err(stuck) => Err(Error::Input(format!(
            "{error}; and the worktree could not be put back on {found}: {stuck}"
        ))),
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

/// The tries of [`push_to_main`]. Before each act on the folder after a wait, the claim
/// file must still be this claim's. A `HEAD` main already holds is refused at the first
/// try, naming the command that reports it. Each adopted file is read at the commit about
/// to be pushed. A push Git says failed is asked about with a fetch, and every later fetch
/// is asked about every commit tried.
fn replay_and_push(
    dir: &Path,
    file: &ClaimFile,
    claim_base: &Oid,
    adopts: &[Adopt],
    args: &SubmitArgs,
) -> Result<Oid, Stop> {
    let mut bases = vec![claim_base.clone()];
    let mut tried: Vec<Oid> = Vec::new();
    let mut refused: Option<(Oid, Error)> = None;
    let landed = |tip: &Oid, tried: &[Oid]| -> Result<Option<Oid>, Stop> {
        for commit in tried {
            if crate::git::ancestor(dir, commit, tip).map_err(back)? {
                return Ok(Some(commit.clone()));
            }
        }
        Ok(None)
    };
    for attempt in 0..3 {
        let tip = crate::git::main_tip(dir).map_err(back)?;
        if let Some(commit) = landed(&tip, &tried)? {
            return Ok(commit);
        }
        if let Some((before, error)) = refused.take()
            && before == tip
        {
            return Err(back(error));
        }
        file.still_held(dir).map_err(stay)?;
        let head = crate::git::head(dir).map_err(back)?;
        if attempt == 0 && crate::git::ancestor(dir, &head, &tip).map_err(back)? {
            return Err(stay(Error::Input(format!(
                "main already holds {head}: if it is the card's work, report it with `{}`",
                report_command(dir, file, &head, args)
            ))));
        }
        bases.push(crate::git::merge_base(dir, &head, &tip).map_err(back)?);
        let previous = nearest(dir, &head, &bases).map_err(back)?;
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
        )
        .map_err(back)?;
        let head = crate::git::head(dir).map_err(back)?;
        if head == tip {
            return Err(back(Error::Input(format!(
                "nothing of the card's is left to push: main already holds every change. If main's {tip} holds the card's work, report it with `{}`",
                report_command(dir, file, &tip, args)
            ))));
        }
        if !crate::git::ancestor(dir, &tip, &head).map_err(back)? {
            return Err(back(Error::Input(format!(
                "{head} does not descend from main's tip {tip}"
            ))));
        }
        for adopt in adopts {
            crate::git::revision(dir, &adopt.path, &head).map_err(|error| {
                back(Error::Input(format!(
                    "{error}: that is the card's work replayed onto main's {tip}, so main renamed or removed it since the claim; adopt it as main has it"
                )))
            })?;
        }
        let lease = format!("--force-with-lease=refs/heads/main:{tip}");
        let to = format!("{head}:refs/heads/main");
        tried.push(head.clone());
        let sent = git(
            dir,
            &["push", "--quiet", "--no-follow-tags", &lease, "origin", &to],
        );
        let error = match sent {
            Ok(_) => return Ok(head),
            Err(error) => error,
        };
        match crate::git::main_tip(dir).and_then(|now| crate::git::ancestor(dir, &head, &now)) {
            Ok(true) => return Ok(head),
            Ok(false) => {}
            Err(asked) => {
                return Err(stay(Error::Input(format!(
                    "{error}; and whether the push of {head} landed is not known ({asked}), so the worktree is left on it: submit again"
                ))));
            }
        }
        bases.push(tip.clone());
        refused = Some((tip, error));
    }
    let tip = crate::git::main_tip(dir).map_err(back)?;
    if let Some(commit) = landed(&tip, &tried)? {
        return Ok(commit);
    }
    match refused {
        Some((before, error)) if tip == before => Err(back(error)),
        Some(_) | None => Err(back(Error::Input(
            "main moved on every push: try again".to_owned(),
        ))),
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
    let held = Held::new(ctx, &args.holder)?;
    let (revision, adopts) = match (&held, &args.commit) {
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
