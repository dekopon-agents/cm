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
use crate::plan::{Remedy, Verdict, call, with};
use crate::worktree::{self, ClaimFile, Place, Signer};
use types::{CardKind, RecipeKind};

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
            eprintln!(
                "cm: claiming as launch {launch}: if this stops before it says what it claimed, claim again with --launch {launch}"
            );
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
        Err(Error::Refused(types::Problem::Plain(problem)))
            if problem.code == types::ProblemPlainCode::NothingClaimable =>
        {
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
    if let (Some(dir), Some(tip)) = (&args.worktree, tip) {
        let laid = ClaimFile::read(dir).is_ok_and(|file| file.claim == claimed.claim);
        // A repeated work claim's client base is the tip its first request sent, which main
        // may have passed since: that stays the floor.
        let base = claimed.target.as_ref().and_then(|t| t.base.as_ref());
        let tip = match (claimed.repeated, claimed.card_kind, base) {
            (true, CardKind::Work, Some(types::TargetBase::ClientBase(base))) => {
                Oid::parse(&base.commit).unwrap_or(tip)
            }
            _ => tip,
        };
        let mut file = ClaimFile {
            epoch: epoch.clone(),
            lane: args.lane.clone(),
            launch: launch.clone(),
            reap: args.reap.clone(),
            tip,
            direct: args.direct,
            card: claimed.card.clone(),
            claim: claimed.claim.clone(),
            card_kind: claimed.card_kind,
            generation: claimed.generation,
            lease_until: claimed.lease_until,
            target: claimed.target.clone(),
            judges: claimed.judges.clone(),
            pins: claimed.pins.clone(),
        };
        // Laid out for this claim already, so a worker may be in it: never set up again, and
        // never give it back for a packet there that is not the claim's.
        let (packet, hash) = (claimed.packet.as_deref().unwrap_or_default(), &claimed.hash);
        if laid {
            let held = dir.join(worktree::PACKET);
            let text = std::fs::read_to_string(&held).map_err(|e| Error::io(&held, e))?;
            handed(&text, hash, &held.display().to_string())?;
        }
        let set_up = match laid {
            true => Ok(()),
            false => handed(packet, hash, "the claim's packet")
                .and_then(|()| worktree::check_out(dir, &file))
                .and_then(|()| worktree::lay_out(dir, &file, packet)),
        };
        if let Err(error) = set_up {
            eprintln!(
                "cm: claim {} of launch {launch}: the worktree could not be set up, so it is given back: {error}",
                claimed.claim
            );
            // Nothing to reap: the claim file is written last, so it never named this claim.
            file.reap.clear();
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

/// The packet text cm holds for a claim must be the one the reply's `hash` names, the
/// SHA-256 of the text the claim was handed.
fn handed(text: &str, hash: &Option<String>, held: &str) -> Result<(), Error> {
    match hash {
        Some(hash) if !crate::git::sha256(text.as_bytes()).eq_ignore_ascii_case(hash) => {
            Err(Error::Input(format!(
                "{held} is not the packet the claim was handed, whose sha256 is {hash}"
            )))
        }
        Some(_) | None => Ok(()),
    }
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
    kind: RecipeKind,
    id: Id,
    path: String,
}

/// Every `--adopt`, read whole before anything is written: its kind a recipe kind, its id
/// an id, and no name given twice, ids compared regardless of ASCII case as the API does.
fn adoptions(file: &ClaimFile, given: &[String]) -> Result<Vec<Adopt>, Error> {
    if !given.is_empty() && !file.direct {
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
        let kind: RecipeKind = kind
            .parse()
            .map_err(|_| bad("the kind is template, rule or skill"))?;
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

/// An adopted file, and its revision as the commit submitted holds it.
type Adopted = (Adopt, types::FileBody);

/// Each adopted file as `at`, a commit main holds, holds it, read before anything is sent.
fn read(dir: &Path, adopts: Vec<Adopt>, at: &Oid) -> Result<Vec<Adopted>, Error> {
    adopts
        .into_iter()
        .map(|adopt| {
            let body = crate::git::revision(dir, &adopt.path, at)?;
            Ok((adopt, body))
        })
        .collect()
}

/// The pin a report names for an adopted file: the API's reference for that revision and the
/// file's hash, both from the commit itself, so a report sent again is the same body.
fn pin((adopt, body): &Adopted) -> types::Pin {
    types::Pin {
        hash: body.hash.clone(),
        reference: format!("cmrn::{}/{}@{}", adopt.kind, adopt.id, body.commit),
    }
}

/// Sends the submission. The API answers `unregistered` only to the card's open claim, and
/// writes nothing then: each adopted file is registered under the claim, sending each again
/// while the API gives no answer, and the same body is sent again. A registration refused
/// `not_holder` means the claim closed in between, perhaps on another finisher's same report,
/// so the body is sent once more then and its answer is the answer.
async fn reported(
    held: &Held,
    files: &[Adopted],
    body: types::ResultBody,
) -> Result<types::Written, Error> {
    match report!(held, submit_result, body.clone()) {
        Err(Error::Refused(types::Problem::Plain(problem)))
            if problem.code == types::ProblemPlainCode::Unregistered && !files.is_empty() =>
        {
            for (adopt, file) in files {
                let registered = api::patiently(api::PATIENCE, || {
                    let work = held.client(Signer::Lane)?;
                    let (kind, id, claim, file) = (
                        adopt.kind,
                        adopt.id.clone(),
                        held.claim().to_owned(),
                        file.clone(),
                    );
                    Ok(async move {
                        call!(
                            work,
                            register_revision,
                            kind,
                            id.as_str(),
                            Some(claim.as_str()),
                            &file
                        )
                    })
                })
                .await;
                match registered {
                    Err(Error::Refused(types::Problem::Plain(problem)))
                        if problem.code == types::ProblemPlainCode::NotHolder =>
                    {
                        break;
                    }
                    registered => registered?,
                };
            }
            report!(held, submit_result, body)
        }
        sent => sent,
    }
}

/// What a worktree's work card submits: in a repository that takes pull requests, its
/// pushed branch, the pull request and the change's patch id; otherwise its commit,
/// pushed to main, and each adopted file as that commit holds it. Every refusal cm can make
/// comes before the push. Once a direct push may have landed, a failure ends with the one
/// command that finishes; a plain submit never picks up from an earlier one.
fn worked(
    dir: &Path,
    file: &ClaimFile,
    args: &SubmitArgs,
    adopts: Vec<Adopt>,
) -> Result<(types::RevisionBody, Vec<Adopted>, Option<Oid>), Error> {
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
    let place = file.place()?;
    let branch = match &place {
        Place::Branch(target) => Some(target.branch.as_str()),
        Place::Detached { .. } => None,
    };
    worktree::idle(dir, branch)?;
    match place {
        Place::Branch(target) => {
            let name = target.branch.as_str();
            crate::git::resets_push_urls(dir)?;
            let repo = worktree::forge_repo(dir)?;
            worktree::commit_all(dir, summary)?;
            let head = file.head(dir)?;
            let tip = crate::git::main_tip(dir)?;
            let merge_base = crate::git::merge_base(dir, &tip, &head)?;
            let patch = worktree::patch_id(dir, &merge_base, &head)?;
            let listed = match target.pull {
                Some(number) => Some(worktree::adopted(dir, &repo.shown, number, name)?),
                None => worktree::proposed(dir, &repo.shown, name, &head)?,
            };
            worktree::push_to(dir, &repo, &format!("{head}:refs/heads/{name}"))?;
            let pull = worktree::opened(dir, &repo.shown, name, &head, listed, title, summary)?;
            Ok((
                types::RevisionBody::PullBody(types::RevisionBodyPullBody {
                    head: head.to_string(),
                    kind: types::RevisionBodyPullBodyKind::Pull,
                    patch: patch.to_string(),
                    pull,
                }),
                Vec::new(),
                None,
            ))
        }
        Place::Detached { commit, .. } => {
            worktree::direct_destination(dir)?;
            worktree::commit_all(dir, summary)?;
            if file.head(dir)? == commit {
                return Err(Error::Input(
                    "the worktree has no commit beyond origin/main to submit".to_owned(),
                ));
            }
            let pushed = push_to_main(dir, file, &adopts, args)?;
            let files =
                read(dir, adopts, &pushed).map_err(|e| on_main(e, dir, file, &pushed, args))?;
            Ok((commit_revision(pushed.to_string()), files, Some(pushed)))
        }
    }
}

/// A failure after a direct push put `pushed` on main. Where the same call sent again may be
/// answered otherwise (no answer, a token or an upgrade refusal), it ends with the one command
/// that finishes the submit; after a final refusal it says what is true and names none. It
/// never says the claim has not reported: an earlier send whose reply was lost may have
/// landed, and the store refuses a closed epoch before it looks for that send's receipt.
fn on_main(error: Error, dir: &Path, file: &ClaimFile, pushed: &Oid, args: &SubmitArgs) -> Error {
    let then = match error {
        Error::Refused(_) => format!(
            "{pushed} is on main, and the API refused this attempt to report it: the refusal is final, so sending the same report again cannot change it"
        ),
        _ => format!(
            "{pushed} is on main; this finishes the submit:\n{}",
            finishing(dir, file, pushed, args)
        ),
    };
    Error::Input(format!("{error}\n{then}"))
}

/// The one command that reports `commit`, on main, for this claim with what this submit
/// was given: the last line of a direct submit that stopped once its push may have landed.
fn finishing(dir: &Path, file: &ClaimFile, commit: &Oid, args: &SubmitArgs) -> String {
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

/// Puts the card's commits on main: rebased onto the tip a fetch read, then pushed without
/// force, again only while Git refuses the push as no fast-forward because main moved, three
/// tries. `HEAD` is never moved back. A push that fails any other way may have landed, so the
/// submit stops there, `HEAD` on the pushed commit, with the command that finishes.
fn push_to_main(
    dir: &Path,
    file: &ClaimFile,
    adopts: &[Adopt],
    args: &SubmitArgs,
) -> Result<Oid, Error> {
    for _ in 0..3 {
        let tip = crate::git::main_tip(dir)?;
        let head = file.head(dir)?;
        if crate::git::ancestor(dir, &head, &tip)? {
            return Err(Error::Input(format!(
                "main already holds {head}; if it is the card's work, this finishes the submit:\n{}",
                finishing(dir, file, &head, args)
            )));
        }
        git(
            dir,
            &[
                "rebase",
                "--quiet",
                "--reapply-cherry-picks",
                "--no-rebase-merges",
                "--no-update-refs",
                "--no-autostash",
                tip.as_str(),
            ],
        )
        .map_err(|error| {
            Error::Input(format!(
                "{error}\nthe rebase onto main's {tip} stopped: finish it with Git (`git rebase --continue` or `git rebase --abort`), then submit again"
            ))
        })?;
        let head = file.head(dir)?;
        if head == tip {
            return Err(Error::Input(format!(
                "nothing of the card's is left to push: main already holds every change. If main's {tip} holds the card's work, this finishes the submit:\n{}",
                finishing(dir, file, &tip, args)
            )));
        }
        for adopt in adopts {
            crate::git::revision(dir, &adopt.path, &head).map_err(|error| {
                Error::Input(format!(
                    "{error}: that is the card's work rebased onto main's {tip}, so main renamed or removed it since the claim; adopt it as main has it"
                ))
            })?;
        }
        match crate::git::push_main(dir, &head) {
            Ok(crate::git::Pushed::Landed) => return Ok(head),
            Ok(crate::git::Pushed::Moved) => {}
            Err(error) => {
                return Err(Error::Input(format!(
                    "{error}\nthe push of {head} may have landed, and HEAD stays on it. If main holds it, this finishes the submit; if this says main does not, submit again as before:\n{}",
                    finishing(dir, file, &head, args)
                )));
            }
        }
    }
    Err(Error::Input(
        "main moved on every push: submit again".to_owned(),
    ))
}

fn commit_revision(commit: String) -> types::RevisionBody {
    types::RevisionBody::CommitBody(types::RevisionBodyCommitBody {
        commit,
        kind: types::RevisionBodyCommitBodyKind::Commit,
    })
}

/// A named commit submits a work card's work: beyond main's tip when the claim was made, not
/// that tip itself or a commit main held before the claim.
fn beyond(dir: &Path, tip: &Oid, at: &Oid) -> Result<(), Error> {
    match at != tip && crate::git::ancestor(dir, tip, at)? {
        true => Ok(()),
        false => Err(Error::Input(format!(
            "{at} is not beyond main's {tip} when the claim was made, so this claim cannot report it: what it holds is on main already. If that is the card's work, say so with `cm ask`"
        ))),
    }
}

/// Everything the command is given is read, and the claim's kind checked, before either arm
/// writes anything: a commit, a push, a pull request or a report.
pub async fn submit(ctx: &Ctx, args: SubmitArgs) -> Result<(), Error> {
    let usage = usage(&args.usage)?;
    let held = Held::new(ctx, &args.holder)?;
    let (revision, files, pushed) = match (&held, &args.commit) {
        (Held::Worktree { file, .. }, _) if file.card_kind != CardKind::Work => {
            return Err(Error::Input(
                "this claim is not a work card's: post a verdict or a bug card's result".to_owned(),
            ));
        }
        (Held::Worktree { dir, file }, Some(commit)) => {
            let adopts = adoptions(file, &args.adopt)?;
            let at = crate::git::published(dir, commit)?;
            beyond(dir, &file.tip, &at)?;
            (
                commit_revision(at.to_string()),
                read(dir, adopts, &at)?,
                None,
            )
        }
        (Held::Worktree { dir, file }, None) => {
            let adopts = adoptions(file, &args.adopt)?;
            worked(dir, file, &args, adopts)?
        }
        (Held::Bare { .. }, Some(commit)) => (commit_revision(commit.clone()), Vec::new(), None),
        (Held::Bare { .. }, None) => {
            return Err(Error::Input(
                "without --worktree, name the submission with --commit".to_owned(),
            ));
        }
    };
    let body = types::ResultBody::Submission(types::ResultBodySubmission {
        adopts: files.iter().map(pin).collect(),
        kind: types::ResultBodySubmissionKind::Submission,
        revision,
        usage,
    });
    match (reported(&held, &files, body).await, &held, pushed) {
        (Err(error), Held::Worktree { dir, file }, Some(pushed))
            if !matches!(error, Error::Unsent(_)) =>
        {
            Err(on_main(error, dir, file, &pushed, &args))
        }
        (sent, _, _) => ctx.answer(&sent?),
    }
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
    /// Without --worktree, for a preflight: the commit of the target repository it read. In a
    /// worktree a preflight sends the commit the claim put it on.
    #[arg(long, conflicts_with = "worktree")]
    target: Option<String>,
    #[arg(long)]
    usage: Option<String>,
}

/// A gate's verdict holds only while the worktree is still on the commit it judged, which
/// it returns.
fn still_on(dir: &Path, file: &ClaimFile) -> Result<Oid, Error> {
    let (false, Place::Detached { commit, .. }) = (file.card_kind == CardKind::Work, file.place()?)
    else {
        return Err(Error::Input(
            "this claim is a work card's: submit it".to_owned(),
        ));
    };
    let head = crate::git::head(dir)?;
    match head == commit {
        true => Ok(commit),
        false => Err(Error::Input(format!(
            "HEAD moved to {head} from the judged {commit}"
        ))),
    }
}

pub async fn verdict(ctx: &Ctx, args: VerdictArgs) -> Result<(), Error> {
    let held = Held::new(ctx, &args.holder)?;
    let target = match &held {
        Held::Worktree { dir, file } => {
            let on = still_on(dir, file)?;
            (file.card_kind == CardKind::Preflight).then(|| on.to_string())
        }
        Held::Bare { .. } => args.target,
    };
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
        target,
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
pub struct LapseArgs {
    #[command(flatten)]
    holder: Holder,
    /// Send it with the run token: the runner cutting a claim whose start it recorded.
    #[arg(long)]
    run: bool,
}

/// A lapse ends no claim, so a worktree is left as it is. Sent again while the API gives no
/// answer: a second lapse of the same lease is repeated.
pub async fn lapse(ctx: &Ctx, args: LapseArgs) -> Result<(), Error> {
    let held = Held::new(ctx, &args.holder)?;
    let signer = match args.run {
        true => Signer::Run,
        false => Signer::Lane,
    };
    let (epoch, claim) = (held.epoch().to_string(), held.claim().to_owned());
    let written = api::patiently(api::PATIENCE, || {
        let (client, epoch, claim) = (held.client(signer)?, epoch.clone(), claim.clone());
        Ok(async move { call!(client, lapse, &epoch, &claim) })
    })
    .await?;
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
