//! The work commands. Given `--worktree`, `claim` lays the worktree out for the card,
//! and the reports read the claim from `.cm/claim.json` there, do the Git and forge
//! work the report needs, clean up, and send it, again while the API gives no answer.
//! `work` is one worker start to finish: the claim, the worker's command, and the report.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Ctx;
use crate::api::{self, Client, types};
use crate::error::{DIRECT_GRANT, Error, GrantProblem};
use crate::git::{Oid, git};
use crate::harness::{self, Outcome, Ran};
use crate::id::{Id, same};
use crate::plan::{Remedy, call, with};
use crate::worktree::{self, ClaimFile, Place};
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
    /// For a work card, work detached and commit straight to main. Requires a matching
    /// .cm-direct.toml on origin/main.
    #[arg(long, requires = "worktree")]
    direct: bool,
}

/// Which claim a report is for: the one `.cm/claim.json` in a worktree holds for a
/// launch, or one named outright.
#[derive(clap::Args, Default)]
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
                worktree::waiting(dir)?;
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

    pub(crate) fn claim(&self) -> &str {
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

    async fn add_note(&self, note: String) -> Result<types::Written, Error> {
        let body = types::NoteBody { note };
        call!(
            self.client(Signer::Lane)?,
            add_note,
            self.epoch().as_str(),
            self.claim(),
            &body
        )
    }
}

/// Whose token a report goes with: the lane's worker's, or the runner's, which may give
/// back a claim whose start it recorded. An unsent report keeps it, so it is sent again
/// with the same token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Signer {
    Lane,
    Run,
}

/// A report that ends the claim, whole: a submission keeps the files it adopts, to register
/// when the API answers `unregistered`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "route", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Report {
    SubmitResult {
        body: types::ResultBody,
        files: Vec<Adopted>,
    },
    Release {
        body: types::Closing,
    },
    Ask {
        body: types::Closing,
    },
}

impl Report {
    pub(crate) fn result(body: types::ResultBody) -> Self {
        Self::SubmitResult {
            body,
            files: Vec::new(),
        }
    }

    fn route(&self) -> &'static str {
        match self {
            Self::SubmitResult { .. } => "submit_result",
            Self::Release { .. } => "release",
            Self::Ask { .. } => "ask",
        }
    }
}

/// `.cm/unsent.json`: a report that never reached the API, with the claim and token it goes
/// with, kept until `cm work --resend` gets an answer.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Unsent {
    signer: Signer,
    epoch: Id,
    lane: Id,
    claim: String,
    launch: Id,
    card: String,
    report: Report,
}

impl Unsent {
    fn read(dir: &Path) -> Result<Self, Error> {
        let path = dir.join(worktree::UNSENT);
        let text = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        crate::strict::from_slice(&text)
            .map_err(|e| Error::Input(format!("{}: {e}", path.display())))
    }

    /// Writes the report beside its place, then publishes the synced file without replacing
    /// a prior report. A partial write does not stop the folder from being used again.
    fn keep(&self, dir: &Path) -> Result<PathBuf, Error> {
        let cm = dir.join(".cm");
        match std::fs::create_dir(&cm) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(&cm).map_err(|e| Error::io(&cm, e))?;
                if !meta.is_dir() {
                    return Err(Error::Input(format!("{} is not a directory", cm.display())));
                }
            }
            Err(error) => return Err(Error::io(&cm, error)),
        }
        let path = dir.join(worktree::UNSENT);
        save_json(&path, self, |part, path| std::fs::hard_link(part, path))?;
        Ok(path)
    }
}

fn save_json(
    path: &Path,
    value: &impl Serialize,
    publish: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), Error> {
    let name = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let part = path.with_extension(format!("json.cm-{name}"));
    let text = serde_json::to_vec_pretty(value).map_err(|e| Error::Input(e.to_string()))?;
    let mut file = std::fs::File::create_new(&part).map_err(|e| Error::io(&part, e))?;
    let saved = std::io::Write::write_all(&mut file, &text)
        .and_then(|()| file.sync_all())
        .map_err(|e| Error::io(&part, e))
        .and_then(|()| publish(&part, path).map_err(|e| Error::io(path, e)));
    if let Err(error) = std::fs::remove_file(&part)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("cm: {}: {error}", part.display());
    }
    saved
}

/// Says what a report that did not land leaves, for a person or the runner to record: the
/// card, and what a submission pushed or a release's reason. The first send and the resend
/// both print it, whatever stopped the report.
fn left(card: &str, report: &Report) {
    let said = match report {
        Report::SubmitResult {
            body: types::ResultBody::Submission(submission),
            ..
        } => match &submission.revision {
            types::RevisionBody::PullBody(pull) => format!(
                "{} is pushed, with the pull request {}",
                pull.head, pull.pull
            ),
            types::RevisionBody::CommitBody(commit) => format!("{} is on main", commit.commit),
        },
        Report::Release { body } => format!("the release's reason: {}", body.reason),
        Report::SubmitResult { .. } | Report::Ask { .. } => return,
    };
    eprintln!("cm: card {card}: {said}");
}

/// Sends `report` until the API answers it, each call for up to the patience. A submission
/// naming adopted files the store was not given is answered `unregistered`, which the API
/// gives only to the card's open claim and which writes nothing: each file is registered under
/// the claim, and the same body is sent again. A registration refused `not_holder` means the
/// claim closed in between, perhaps on another finisher's same report, so the body is sent
/// once more then and its answer is the answer.
async fn answered(held: &Held, signer: Signer, report: &Report) -> Result<types::Written, Error> {
    let (epoch, claim) = (held.epoch().to_string(), held.claim().to_owned());
    let once = || {
        api::patiently(|| {
            let (client, epoch, claim) = (held.client(signer)?, epoch.clone(), claim.clone());
            let report = report.clone();
            Ok(async move {
                match &report {
                    Report::SubmitResult { body, .. } => {
                        call!(client, submit_result, &epoch, &claim, body)
                    }
                    Report::Release { body } => call!(client, release, &epoch, &claim, body),
                    Report::Ask { body } => call!(client, ask, &epoch, &claim, body),
                }
            })
        })
    };
    let files = match report {
        Report::SubmitResult { files, .. } => files.as_slice(),
        Report::Release { .. } | Report::Ask { .. } => &[],
    };
    match once().await {
        Err(Error::Refused(types::Problem::Plain(problem)))
            if problem.code == types::ProblemPlainCode::Unregistered && !files.is_empty() =>
        {
            for adopted in files {
                let registered = api::patiently(|| {
                    let work = held.client(Signer::Lane)?;
                    let (claim, adopted) = (claim.clone(), adopted.clone());
                    Ok(async move {
                        call!(
                            work,
                            register_revision,
                            adopted.kind,
                            adopted.id.as_str(),
                            Some(claim.as_str()),
                            &adopted.file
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
            once().await
        }
        sent => sent,
    }
}

/// Sends a report that ends the claim. In a worktree it cleans up first, and a report that
/// never got an answer is kept in `.cm/unsent.json`, whole.
pub(crate) async fn deliver(
    held: &Held,
    signer: Signer,
    report: Report,
) -> Result<types::Written, Error> {
    delivered(held, signer, report, Error::retried).await
}

/// [`deliver`], keeping the report on each failure `kept` names. In a worktree, a report that
/// did not land says what it leaves.
async fn delivered(
    held: &Held,
    signer: Signer,
    report: Report,
    kept: fn(&Error) -> bool,
) -> Result<types::Written, Error> {
    let Held::Worktree { dir, file } = held else {
        return answered(held, signer, &report).await;
    };
    worktree::reap(dir, file, crate::tokens::now);
    let site = ReportSite {
        dir,
        launch: &file.launch,
        card: &file.card,
    };
    delivered_in(held, signer, report, kept, site).await
}

/// A launch can keep its release after cloning, even before checkout or packet layout.
struct ReportSite<'a> {
    dir: &'a Path,
    launch: &'a Id,
    card: &'a str,
}

async fn delivered_in(
    held: &Held,
    signer: Signer,
    report: Report,
    kept: fn(&Error) -> bool,
    site: ReportSite<'_>,
) -> Result<types::Written, Error> {
    let error = match answered(held, signer, &report).await {
        Err(error) => error,
        answer => return answer,
    };
    left(site.card, &report);
    if !kept(&error) {
        return Err(error);
    }
    let route = report.route();
    let unsent = Unsent {
        signer,
        epoch: held.epoch().clone(),
        lane: held.lane().clone(),
        claim: held.claim().to_owned(),
        launch: site.launch.clone(),
        card: site.card.to_owned(),
        report,
    };
    eprintln!("cm: {error}");
    let path = unsent.keep(site.dir)?;
    Err(Error::Unsent(format!(
        "{route} got no final answer; kept in {}",
        path.display()
    )))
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
    take(ctx, args, None, Error::retried).await.map(drop)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectGrant {
    repository: String,
}

/// Read the grant from the fetched commit's root, before trusting the worktree or its changes.
fn direct_grant(dir: &Path, file: &ClaimFile, main: &Oid) -> Result<(), Error> {
    let target = file.target.as_ref().ok_or_else(|| Error::BadReply {
        operation: "claim",
        why: "a direct work card's claim names no target".to_owned(),
    })?;
    let refusal = |why| Error::DirectGrant {
        repository: target.repository.clone(),
        why,
    };
    let unreadable = |error| refusal(GrantProblem::Read(Box::new(error)));
    let entry = crate::git::literal(
        dir,
        &[
            "ls-tree",
            "--full-tree",
            "--format=%(objectmode)",
            main.as_str(),
            "--",
            DIRECT_GRANT,
        ],
    )
    .map_err(unreadable)?;
    if !matches!(entry.as_slice(), b"100644\n" | b"100755\n") {
        return Err(refusal(GrantProblem::Missing));
    }
    let text = crate::git::bytes(
        dir,
        &["cat-file", "blob", &format!("{main}:{DIRECT_GRANT}")],
    )
    .map_err(unreadable)?;
    let grant: DirectGrant =
        toml::from_slice(&text).map_err(|error| refusal(GrantProblem::Invalid(Box::new(error))))?;
    if grant.repository != target.repository {
        return Err(refusal(GrantProblem::OtherRepository(grant.repository)));
    }
    Ok(())
}

/// The runner's validated origins for this launch, passed to its own executable.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct CloneOrigins {
    pub(crate) fallback: String,
    pub(crate) repositories: BTreeMap<String, String>,
}

impl CloneOrigins {
    fn parse(arg: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(arg)
    }

    fn mapped(&self, target: &types::Target) -> Option<&str> {
        self.repositories
            .get(&target.repository.to_ascii_lowercase())
            .map(String::as_str)
    }
}

struct ClaimRequest<'a> {
    epoch: &'a Id,
    lane: &'a Id,
    launch: &'a Id,
    card: Option<&'a Id>,
}

enum CheckoutTip {
    BeforeClaim(Oid),
    AfterClaim(Oid),
}

impl ClaimRequest<'_> {
    async fn send(&self, base: Option<String>) -> Result<Option<types::ClaimReply>, Error> {
        let body = types::ClaimBody {
            base,
            card: self.card.map(Id::to_string),
            launch: self.launch.to_string(),
        };
        let reply = api::patiently(|| {
            let work = with(self.epoch, self.lane.as_str())?;
            let body = &body;
            Ok(async move { call!(work, claim, self.epoch.as_str(), self.lane.as_str(), body) })
        })
        .await;
        match reply {
            Err(Error::Refused(types::Problem::Plain(problem)))
                if problem.code == types::ProblemPlainCode::NothingClaimable =>
            {
                Ok(None)
            }
            reply => reply.map(Some),
        }
    }

    async fn claim_then_clone(
        &self,
        dir: &Path,
        reap: &[String],
        origins: &CloneOrigins,
    ) -> Result<(Option<types::ClaimReply>, Option<CheckoutTip>), Error> {
        let (reply, fallback) = match self.send(None).await {
            Err(Error::Refused(types::Problem::Plain(problem)))
                if problem.code == types::ProblemPlainCode::NoBase =>
            {
                // The refusal wrote nothing. Keep the launch and retry with a client base.
                eprintln!(
                    "cm: launch {}: {}; retrying the claim with the lane's main tip",
                    self.launch,
                    types::Problem::Plain(problem)
                );
                let existing = self.merge_checkout(dir, &origins.fallback)?;
                if existing.is_none() {
                    crate::git::clone_into(dir, &origins.fallback)?;
                }
                let main = ready_tip(dir, reap)?;
                let base = existing.as_ref().map_or(&main, |file| &file.tip);
                (
                    self.send(Some(base.to_string())).await?,
                    Some((main, existing)),
                )
            }
            reply => (reply?, None),
        };
        let Some(types::ClaimReply::Claimed(claimed)) = &reply else {
            return Ok((reply, None));
        };
        let target = claimed.target.as_ref();
        let mapped = target.and_then(|target| origins.mapped(target));
        let origin = mapped.unwrap_or(&origins.fallback);
        // A repeated merge can already have a saved submission here. Check its identity
        // and destination before fetching, without giving back an existing worker's claim.
        if let Some((main, Some(file))) = &fallback {
            self.check_repeated_merge(file, claimed)?;
            check_clone_origin(dir, origin)?;
            return Ok((reply, Some(CheckoutTip::BeforeClaim(main.clone()))));
        }
        if fallback.is_none()
            && claimed.repeated
            && let Some(file) = self.merge_checkout(dir, origin)?
        {
            self.check_repeated_merge(&file, claimed)?;
            return Ok((reply, Some(CheckoutTip::AfterClaim(ready_tip(dir, reap)?))));
        }
        let clone_setup = |why| Error::CloneSetup {
            destination: match target {
                Some(target) => format!("repository {}", target.repository),
                None => format!("lane {}", self.lane),
            },
            origin: worktree::uncredentialed(origin),
            why: Box::new(why),
        };
        let prepared = match fallback {
            Some((main, _)) => match target {
                Some(target) if origin != origins.fallback => Err((
                    Error::BaseOriginMismatch {
                        repository: target.repository.clone(),
                        base_origin: worktree::uncredentialed(&origins.fallback),
                        target_origin: worktree::uncredentialed(origin),
                    },
                    Some(dir),
                )),
                _ => Ok(CheckoutTip::BeforeClaim(main)),
            },
            None => match clone_after_claim(dir, origin) {
                Ok(()) => ready_tip(dir, reap)
                    .map(CheckoutTip::AfterClaim)
                    .map_err(|why| (clone_setup(why), Some(dir))),
                Err((why, site)) => Err((clone_setup(why), site)),
            },
        };
        match prepared {
            Ok(main) => Ok((reply, Some(main))),
            Err((error, cloned)) => {
                eprintln!("cm: claim {}: {error}", claimed.claim);
                let held = Held::Bare {
                    epoch: self.epoch.clone(),
                    lane: self.lane.clone(),
                    claim: claimed.claim.clone(),
                };
                let site = cloned.map(|dir| ReportSite {
                    dir,
                    launch: self.launch,
                    card: &claimed.card,
                });
                stopped(&held, error, None, site).await
            }
        }
    }

    fn merge_checkout(&self, dir: &Path, origin: &str) -> Result<Option<ClaimFile>, Error> {
        if !same(self.lane.as_str(), worktree::MERGE) {
            return Ok(None);
        }
        match dir.symlink_metadata() {
            Ok(meta) if meta.is_dir() => (),
            Ok(_) => {
                return Err(Error::Input(format!(
                    "{} is not a launch directory",
                    dir.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::io(dir, error)),
        }
        let file = ClaimFile::held(dir, self.launch)?;
        if &file.epoch != self.epoch || &file.lane != self.lane {
            return Err(Error::Stale(format!(
                "{} belongs to another epoch or worker",
                dir.display()
            )));
        }
        check_clone_origin(dir, origin)?;
        Ok(Some(file))
    }

    fn check_repeated_merge(
        &self,
        file: &ClaimFile,
        claimed: &types::ClaimReplyClaimed,
    ) -> Result<(), Error> {
        if claimed.repeated
            && &file.epoch == self.epoch
            && &file.lane == self.lane
            && &file.launch == self.launch
            && file.claim == claimed.claim
            && file.generation == claimed.generation
            && same(&file.card, &claimed.card)
            && claimed.card_kind == CardKind::Work
            && let (
                Place::Branch {
                    target,
                    accepted: Some(accepted),
                },
                Some(given),
            ) = (file.place()?, &claimed.target)
            && target.repository == given.repository
            && target.branch == given.branch
            && target.pull == given.pull
            && matches!(&given.base, Some(types::TargetBase::AcceptedBase(base))
                if base.commit.eq_ignore_ascii_case(accepted.as_str()))
        {
            return Ok(());
        }
        Err(Error::Stale(format!(
            "launch {}'s checkout does not hold the repeated claim {}",
            self.launch, claimed.claim
        )))
    }
}

fn check_clone_origin(dir: &Path, origin: &str) -> Result<(), Error> {
    crate::git::top(dir)?;
    let configured = git(
        dir,
        &["config", "--local", "--get-all", "remote.origin.url"],
    )?;
    if configured != origin {
        return Err(Error::Input(format!(
            "{} did not clone the selected origin {}",
            dir.display(),
            worktree::uncredentialed(origin)
        )));
    }
    Ok(())
}

/// Git can leave a clone when it fails to check out files. Only use a directory
/// that appeared at this launch's path during the clone, without following links.
fn clone_after_claim<'a>(dir: &'a Path, origin: &str) -> Result<(), (Error, Option<&'a Path>)> {
    let metadata = || {
        match dir.symlink_metadata() {
            Ok(meta) => Ok(Some(meta)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(Error::io(dir, error)),
        }
        .inspect_err(|error| eprintln!("cm: could not inspect the launch directory: {error}"))
    };
    let fresh = matches!(metadata(), Ok(None));
    crate::git::clone_into(dir, origin).map_err(|error| {
        let safe = fresh && matches!(metadata(), Ok(Some(meta)) if meta.is_dir());
        (error, safe.then_some(dir))
    })
}

fn ready_tip(dir: &Path, reap: &[String]) -> Result<Oid, Error> {
    worktree::ready(dir, reap)?;
    crate::git::main_tip(dir)
}

fn merge_push_note(target: &types::Target, accepted: &Oid, head: &Oid) -> String {
    format!(
        "cm merge push: {accepted} -> {head} on {}:{}",
        target.repository, target.branch
    )
}

/// A later claim can start from a published resolution, or from the exact revision cm
/// noted before an interrupted push. Ancestry alone would also admit unrelated branch moves.
async fn merge_start(dir: &Path, file: &ClaimFile) -> Result<Option<Oid>, Error> {
    let Place::Branch {
        target,
        accepted: Some(accepted),
    } = file.place()?
    else {
        return Ok(None);
    };
    let tip = crate::git::remote_tip(dir, &target.branch)?;
    if tip == accepted {
        return Ok(Some(tip));
    }
    if worktree::merge_history(dir, &accepted, &tip, &file.tip)? {
        let card = api::patiently(|| {
            let read = with(&file.epoch, "read")?;
            Ok(async move { call!(read, get_card, file.epoch.as_str(), &file.card) })
        })
        .await?;
        let submitted = card
            .history
            .iter()
            .filter_map(|row| match &row.event {
                Some(types::EventView::SubmitView(submission))
                    if same(&submission.card, &file.card)
                        && submission.generation < file.generation =>
                {
                    Some((row.seq, submission))
                }
                _ => None,
            })
            .max_by_key(|(seq, _)| *seq)
            .map(|(_, submission)| submission);
        let latest = submitted.is_some_and(|submission| {
            matches!(&submission.revision, types::RevisionBody::PullBody(pull)
                if pull.head.eq_ignore_ascii_case(tip.as_str()))
        });
        let note = merge_push_note(target, &accepted, &tip);
        let interrupted = card.detail.notes.iter().any(|entry| {
            entry.generation < file.generation
                && submitted.is_none_or(|submission| entry.generation > submission.generation)
                && entry.note == note
        });
        if latest || interrupted {
            return Ok(Some(tip));
        }
    }
    Err(Error::Input(format!(
        "origin's {} is at {tip}, different from the accepted head {accepted} and any recorded merge resolution",
        target.branch
    )))
}

/// Steps 1 to 4: claims, and given a worktree puts it on the card's commit and lays out
/// `.cm/` there, giving the claim back if it cannot. Prints what it claimed, or that it
/// claimed nothing, and says whether it holds a claim. A give-back is kept on each failure
/// `kept` names.
async fn take(
    ctx: &Ctx,
    args: ClaimArgs,
    origins: Option<&CloneOrigins>,
    kept: fn(&Error) -> bool,
) -> Result<bool, Error> {
    let epoch = ctx.epoch()?;
    if same(args.lane.as_str(), worktree::MERGE) && (args.worktree.is_none() || args.direct) {
        return Err(Error::Input(
            "a merge claim needs a pull request worktree".to_owned(),
        ));
    }
    let clone = args.worktree.as_deref().zip(origins);
    let tip = match (&args.worktree, clone) {
        (Some(dir), None) => Some(ready_tip(dir, &args.reap)?),
        _ => None,
    };
    let launch = match args.launch {
        Some(launch) => launch,
        None => {
            let launch = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
            let body = types::StartBody {
                launch: launch.to_string(),
            };
            let work = with(epoch, args.lane.as_str())?;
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
    let request = ClaimRequest {
        epoch,
        lane: &args.lane,
        launch: &launch,
        card: args.card.as_ref(),
    };
    let acquired = match clone {
        Some((dir, origins)) => request.claim_then_clone(dir, &args.reap, origins).await,
        None => {
            let base = tip.as_ref().map(Oid::to_string).or(args.base);
            request
                .send(base)
                .await
                .map(|reply| (reply, tip.map(CheckoutTip::BeforeClaim)))
        }
    };
    let (reply, tip) = acquired?;
    let Some(reply) = reply else {
        return ctx
            .show(
                &serde_json::json!({"claimed": null, "launch": launch}),
                || format!("nothing claimable on {}", args.lane),
            )
            .map(|()| false);
    };
    let claimed = match reply {
        types::ClaimReply::Claimed(claimed) => claimed,
        types::ClaimReply::Capped(capped) => {
            return ctx
                .show(&capped, || {
                    format!(
                        "nothing claimed: only cards at their attempt cap, filed {}",
                        capped.bugs.join(" ")
                    )
                })
                .map(|()| false);
        }
    };
    if let (Some(dir), Some(tip)) = (&args.worktree, tip) {
        let (main, claimed_before_clone) = match tip {
            CheckoutTip::BeforeClaim(main) => (main, false),
            CheckoutTip::AfterClaim(main) => (main, true),
        };
        let laid = ClaimFile::read(dir)
            .ok()
            .filter(|file| file.claim == claimed.claim);
        // A repeated work claim's client base is the tip its first request sent, which main
        // may have passed since: that stays the floor.
        let base = claimed.target.as_ref().and_then(|t| t.base.as_ref());
        let tip = match (claimed.repeated, claimed.card_kind, base) {
            (true, CardKind::Work, Some(types::TargetBase::ClientBase(base))) => {
                Oid::parse(&base.commit).unwrap_or(main.clone())
            }
            _ => main.clone(),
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
            merge_start: None,
            preflight_at_tip: claimed_before_clone
                && claimed.card_kind == CardKind::Preflight
                && claimed
                    .target
                    .as_ref()
                    .is_some_and(|target| target.base.is_none()),
        };
        // Laid out for this claim already, so a worker may be in it: never set up again, and
        // never give it back for a packet there that is not the claim's.
        let (packet, hash) = (claimed.packet.as_deref().unwrap_or_default(), &claimed.hash);
        if let Some(laid) = &laid {
            let held = dir.join(worktree::PACKET);
            let text = std::fs::read_to_string(&held).map_err(|e| Error::io(&held, e))?;
            handed(&text, hash, &held.display().to_string())?;
            if same(file.lane.as_str(), worktree::MERGE) {
                request.check_repeated_merge(laid, &claimed)?;
                let saved = MergeSubmission::read(dir, laid)?;
                worktree::verify_merge_start(dir, laid, &main, saved.as_ref().map(|s| &s.head))?;
            }
        }
        let set_up: Result<(), Error> = async {
            if laid.is_none() {
                handed(packet, hash, "the claim's packet")?;
            }
            if args.direct && file.card_kind == CardKind::Work {
                direct_grant(dir, &file, &main)?;
            }
            if laid.is_none() {
                file.merge_start = merge_start(dir, &file).await?;
                worktree::check_out(dir, &file)?;
                worktree::lay_out(dir, &file, packet)?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = set_up {
            eprintln!(
                "cm: claim {} of launch {launch}: the worktree could not be set up, so it is given back: {error}",
                claimed.claim
            );
            // Setup may not have written the claim file. Leave any existing work alone.
            file.reap.clear();
            let held = Held::Worktree {
                dir: dir.clone(),
                file: Box::new(file),
            };
            let body = types::Closing {
                reason: format!("the worktree could not be set up for the claim: {error}"),
                usage: None,
            };
            delivered(&held, Signer::Lane, Report::Release { body }, kept).await?;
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
    )?;
    Ok(true)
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
    ctx.answer(&held.add_note(note).await?)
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

/// Parses every adoption before any commit: a recipe kind, an id and a nonempty path.
/// No name is given twice, with ids compared regardless of ASCII case as the API does.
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
        if path.is_empty() {
            return Err(bad(form));
        }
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

/// An adopted file's revision as the commit submitted holds it.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Adopted {
    kind: RecipeKind,
    id: Id,
    file: types::FileBody,
}

/// Each adopted file as `at`, a commit main holds, holds it, read before anything is sent.
fn read(dir: &Path, adopts: Vec<Adopt>, at: &Oid) -> Result<Vec<Adopted>, Error> {
    adopts
        .into_iter()
        .map(|adopt| {
            let file = crate::git::revision(dir, &adopt.path, at)?;
            Ok(Adopted {
                kind: adopt.kind,
                id: adopt.id,
                file,
            })
        })
        .collect()
}

/// The pin a report names for an adopted file: the API's reference for that revision and the
/// file's hash, both from the commit itself, so a report sent again is the same body.
fn pin(adopted: &Adopted) -> types::Pin {
    types::Pin {
        hash: adopted.file.hash.clone(),
        reference: format!(
            "cmrn::{}/{}@{}",
            adopted.kind, adopted.id, adopted.file.commit
        ),
    }
}

/// Why a submit stopped and whether a push may have landed before the report.
enum Pushing {
    Stop(Error),
    Unsure {
        said: Error,
        head: Oid,
    },
    /// The exact merge submission is kept and its push may have landed.
    MergePending(Error),
}

impl From<Error> for Pushing {
    fn from(error: Error) -> Self {
        Self::Stop(error)
    }
}

/// What a submit's work comes to: the revision, each adopted file, and the commit a direct
/// push put on main.
type Worked = (types::RevisionBody, Vec<Adopted>, Option<Oid>);

/// A submission ready to send: its body, each adopted file, and the commit a direct push put
/// on main.
type Ready = (types::ResultBody, Vec<Adopted>, Option<Oid>);

fn summary(args: &SubmitArgs) -> Result<(&str, &str), Error> {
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
    public(summary)?;
    Ok((title, summary))
}

/// Push a work card's branch and find its pull request, or push its commit to main and read
/// the adopted files as that commit holds them.
fn worked(
    dir: &Path,
    file: &ClaimFile,
    args: &SubmitArgs,
    adopts: Vec<Adopt>,
) -> Result<Worked, Pushing> {
    let (title, summary) = summary(args)?;
    let place = file.place()?;
    let branch = match &place {
        Place::Branch { target, .. } => Some(target.branch.as_str()),
        Place::Detached { .. } => None,
    };
    worktree::idle(dir, branch)?;
    match place {
        Place::Branch { target, .. } => {
            let name = target.branch.as_str();
            crate::git::resets_push_urls(dir)?;
            let repo = worktree::forge_repo(dir)?;
            worktree::commit_all(dir, summary)?;
            let head = file.head(dir)?;
            let tip = crate::git::main_tip(dir)?;
            let merge_base = crate::git::merge_base(dir, &tip, &head)?;
            let patch = worktree::patch_id(dir, &merge_base, &head, false)?;
            let listed = match target.pull {
                Some(number) => Some(worktree::adopted(dir, &repo.shown, number, name)?),
                None => worktree::proposed(dir, &repo.shown, name, &head)?,
            };
            let refspec = format!("{head}:refs/heads/{name}");
            worktree::push_to(dir, &repo, &refspec)?;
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
                )
                .into());
            }
            let pushed = push_to_main(dir, file, &adopts, args)?;
            let files = read(dir, adopts, &pushed)
                .map_err(|e| Pushing::Stop(on_main(e, dir, file, &pushed, args)))?;
            Ok((commit_revision(pushed.to_string()), files, Some(pushed)))
        }
    }
}

/// The exact report prepared before pushing. A repeat of this claim can confirm and send
/// it even after main moves or the worker's result file is lost. A later claim does its
/// own work from the branch history, whether the previous report landed or expired.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeSubmission {
    epoch: Id,
    launch: Id,
    claim: String,
    head: Oid,
    patch: Oid,
    pull: String,
    usage: Option<types::Usage>,
}

impl MergeSubmission {
    const FILE: &str = ".cm/merge-submission.json";

    fn read(dir: &Path, file: &ClaimFile) -> Result<Option<Self>, Error> {
        let path = dir.join(Self::FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::io(&path, error)),
        };
        let saved: Self = crate::strict::from_slice(&bytes)
            .map_err(|error| Error::Input(format!("{}: {error}", path.display())))?;
        Ok(
            (saved.epoch == file.epoch && saved.launch == file.launch && saved.claim == file.claim)
                .then_some(saved),
        )
    }

    fn keep(&self, dir: &Path) -> Result<(), Error> {
        save_json(&dir.join(Self::FILE), self, |part, path| {
            std::fs::rename(part, path)
        })
    }
}

async fn merge_submission(
    held: &Held,
    dir: &Path,
    file: &ClaimFile,
    args: &SubmitArgs,
    usage: Option<types::Usage>,
) -> Result<Ready, Pushing> {
    let Place::Branch {
        target,
        accepted: Some(accepted),
    } = file.place()?
    else {
        return Err(
            Error::Input("a merge submission needs a pull request branch".to_owned()).into(),
        );
    };
    let name = &target.branch;
    let start = file.merge_start.as_ref().unwrap_or(&accepted);
    worktree::clean_merge(dir, name)?;
    crate::git::resets_push_urls(dir)?;
    let repo = worktree::forge_repo(dir)?;
    repo.confirm_merge_on_origin(dir)?;
    let head = file.head(dir)?;
    let saved = MergeSubmission::read(dir, file)?;
    let pending = |error| Pushing::MergePending(merge_pending(dir, file, error));
    let resuming = saved.is_some();
    let saved = match saved {
        Some(saved) if saved.head == head => saved,
        Some(saved) => {
            return Err(Error::Input(format!(
                "the kept merge submission is at {}, but HEAD is {head}",
                saved.head
            ))
            .into());
        }
        None => {
            summary(args)?;
            let main = crate::git::main_tip(dir)?;
            if !worktree::merge_resolution(dir, &accepted, start, &head, &main)? {
                return Err(Error::Input(format!(
                    "{head} must fast-forward {start} and retain a merge of main whose first parent is the accepted head {accepted}"
                )).into());
            }
            let base = crate::git::merge_base(dir, &main, &head)?;
            let patch = worktree::patch_id(dir, &base, &head, true)?;
            let pull = match target.pull {
                Some(number) => worktree::adopted(dir, &repo.shown, number, name)?,
                None => worktree::proposed(dir, &repo.shown, name, &head)?.ok_or_else(|| {
                    Error::Input(format!("the merge branch {name} has no open pull request"))
                })?,
            };
            MergeSubmission {
                epoch: file.epoch.clone(),
                launch: file.launch.clone(),
                claim: file.claim.clone(),
                head: head.clone(),
                patch,
                pull,
                usage,
            }
        }
    };
    let remote = crate::git::remote_tip(dir, name).map_err(|error| {
        if resuming {
            pending(error)
        } else {
            Pushing::Stop(error)
        }
    })?;
    if remote != *start && !(resuming && remote == head) {
        return Err(Error::Input(format!(
            "origin's {name} moved from {start} to {remote} during the merge claim"
        ))
        .into());
    }
    if !resuming {
        saved.keep(dir)?;
    }
    if remote != head {
        held.add_note(merge_push_note(target, &accepted, &head))
            .await
            .map_err(pending)?;
        worktree::require_open_merge_pull(dir, &repo.shown, name, &saved.pull)?;
        let refspec = format!("{head}:refs/heads/{name}");
        if let Err(push) = worktree::push_to(dir, &repo, &refspec) {
            match crate::git::remote_tip(dir, name) {
                Ok(tip) if tip == head => eprintln!("cm: {push}. Origin holds the merge {head}"),
                Ok(_) => return Err(push.into()),
                Err(read) => {
                    return Err(pending(Error::Input(format!(
                        "{push}. Could not confirm the push: {read}"
                    ))));
                }
            }
        }
    }
    worktree::confirmed_pull(dir, &repo.shown, name, &head, &saved.pull).map_err(pending)?;
    let revision = types::RevisionBody::PullBody(types::RevisionBodyPullBody {
        head: saved.head.to_string(),
        kind: types::RevisionBodyPullBodyKind::Pull,
        patch: saved.patch.to_string(),
        pull: saved.pull,
    });
    Ok(submission((revision, Vec::new(), None), saved.usage))
}

fn merge_pending(dir: &Path, file: &ClaimFile, error: Error) -> Error {
    Error::Input(format!(
        "{error}\nThe merge submission is kept in {}. Retry with `cm submit --worktree {} --launch {}`.",
        dir.join(MergeSubmission::FILE).display(),
        quoted(&dir.display().to_string()),
        file.launch
    ))
}

/// Text `cm` puts on the public forge (a commit message, a pull request's title and body) never
/// holds a CMRN. Checked before anything is committed, so no commit `cm` makes holds one.
fn public(text: &str) -> Result<(), Error> {
    match text.to_ascii_lowercase().contains("cmrn:") {
        false => Ok(()),
        true => Err(Error::Input(
            "the summary holds a `cmrn:` reference, which never goes on the public forge: say what changed and how it was tested without it".to_owned(),
        )),
    }
}

/// A failure after a direct push put `pushed` on main that the same call sent again may meet
/// otherwise (no answer, a token or an upgrade refusal, a file that could not be read): it
/// ends with the one command that finishes the submit. A final refusal names none: the report
/// says what it leaves ([`left`]). It never says the claim has not reported: an earlier send
/// whose reply was lost may have landed, and the store refuses a closed epoch before it looks
/// for that send's receipt.
fn on_main(error: Error, dir: &Path, file: &ClaimFile, pushed: &Oid, args: &SubmitArgs) -> Error {
    Error::Input(format!(
        "{error}\n{pushed} is on main; this finishes the submit:\n{}",
        finishing(dir, file, pushed, args)
    ))
}

/// The one command that reports `commit`, on main, for this claim with what this submit
/// was given: the last line of a direct submit that stopped once its push may have landed.
fn finishing(dir: &Path, file: &ClaimFile, commit: &Oid, args: &SubmitArgs) -> String {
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

fn quoted(text: &str) -> String {
    match text
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_-./=:@%+~,".contains(&b))
    {
        true => text.to_owned(),
        false => format!("'{}'", text.replace('\'', r"'\''")),
    }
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
) -> Result<Oid, Pushing> {
    for _ in 0..3 {
        let tip = crate::git::main_tip(dir)?;
        let head = file.head(dir)?;
        if crate::git::ancestor(dir, &head, &tip)? {
            return Err(Error::Input(format!(
                "main already holds {head}; if it is the card's work, this finishes the submit:\n{}",
                finishing(dir, file, &head, args)
            )).into());
        }
        direct_grant(dir, file, &tip)?;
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
            )).into());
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
                let said = Error::Input(format!(
                    "{error}\nthe push of {head} may have landed, and HEAD stays on it. If main holds it, this finishes the submit; if this says main does not, submit again as before:\n{}",
                    finishing(dir, file, &head, args)
                ));
                return Err(Pushing::Unsure { said, head });
            }
        }
    }
    Err(Pushing::Stop(Error::Input(
        "main moved on every push: submit again".to_owned(),
    )))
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

/// Checks the claim's kind and parses adoptions before committing. Each adopted file is read
/// from the rebased commit before pushing and from the published commit before reporting.
async fn prepared(
    held: &Held,
    args: &SubmitArgs,
    usage: Option<types::Usage>,
) -> Result<Ready, Pushing> {
    if same(held.lane().as_str(), worktree::MERGE) {
        return match (held, &args.commit) {
            (Held::Worktree { dir, file }, None) => {
                adoptions(file, &args.adopt)?;
                merge_submission(held, dir, file, args, usage).await
            }
            _ => Err(
                Error::Input("submit the merge from its worktree with --summary".to_owned()).into(),
            ),
        };
    }
    let worked = match (held, &args.commit) {
        (Held::Worktree { file, .. }, _) if file.card_kind != CardKind::Work => {
            return Err(Pushing::Stop(Error::Input(
                "this claim is not a work card's: post a verdict or a bug card's result".to_owned(),
            )));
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
            worked(dir, file, args, adopts)?
        }
        (Held::Bare { .. }, Some(commit)) => (commit_revision(commit.clone()), Vec::new(), None),
        (Held::Bare { .. }, None) => {
            return Err(Pushing::Stop(Error::Input(
                "without --worktree, name the submission with --commit".to_owned(),
            )));
        }
    };
    Ok(submission(worked, usage))
}

fn submission((revision, files, pushed): Worked, usage: Option<types::Usage>) -> Ready {
    let body = types::ResultBody::Submission(types::ResultBodySubmission {
        adopts: files.iter().map(pin).collect(),
        kind: types::ResultBodySubmissionKind::Submission,
        revision,
        usage,
    });
    (body, files, pushed)
}

/// Sends a prepared submission, keeping it on each failure `kept` names. A failure after a
/// direct push, but for a final refusal or one kept unsent, says what finishes it.
async fn sent(
    held: &Held,
    (body, files, pushed): Ready,
    args: &SubmitArgs,
    kept: fn(&Error) -> bool,
) -> Result<types::Written, Error> {
    let report = Report::SubmitResult { body, files };
    match (
        delivered(held, Signer::Lane, report, kept).await,
        held,
        pushed,
    ) {
        (Err(error), Held::Worktree { dir, file }, Some(pushed))
            if !matches!(error, Error::Unsent(_) | Error::Refused(_)) =>
        {
            Err(on_main(error, dir, file, &pushed, args))
        }
        (sent, _, _) => sent,
    }
}

pub async fn submit(ctx: &Ctx, args: SubmitArgs) -> Result<(), Error> {
    let usage = usage(&args.usage)?;
    let held = Held::new(ctx, &args.holder)?;
    match prepared(&held, &args, usage).await {
        Ok(ready) => ctx.answer(&sent(&held, ready, &args, Error::retried).await?),
        Err(
            Pushing::Stop(error)
            | Pushing::Unsure { said: error, .. }
            | Pushing::MergePending(error),
        ) => Err(error),
    }
}

#[derive(clap::Args)]
pub struct VerdictArgs {
    #[command(flatten)]
    holder: Holder,
    /// A conflict verdict is available for a ship claim.
    #[arg(
        value_enum,
        value_name = "VERDICT",
        required_unless_present = "verdict"
    )]
    word: Option<types::VerdictWord>,
    #[arg(long, value_enum, conflicts_with = "word")]
    verdict: Option<types::VerdictWord>,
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

/// A verdict to post: in a worktree, only while it is still on the judged commit, which a
/// preflight names as the commit it read.
pub(crate) fn judged(
    held: &Held,
    verdict: types::VerdictWord,
    findings: Vec<types::FindingBody>,
    merge_commit: Option<String>,
    target: Option<String>,
    usage: Option<types::Usage>,
) -> Result<types::ResultBody, Error> {
    if verdict == types::VerdictWord::Conflict
        && (!same(held.lane().as_str(), crate::run::SHIP)
            || matches!(held, Held::Worktree { file, .. } if file.card_kind != CardKind::Ship))
    {
        return Err(Error::Input(
            "only a ship claim can give a conflict verdict".to_owned(),
        ));
    }
    let target = match held {
        Held::Worktree { dir, file } => {
            let on = still_on(dir, file)?;
            (file.card_kind == CardKind::Preflight).then(|| on.to_string())
        }
        Held::Bare { .. } => target,
    };
    Ok(types::ResultBody::VerdictBody(
        types::ResultBodyVerdictBody {
            findings,
            kind: types::ResultBodyVerdictBodyKind::Verdict,
            merge_commit,
            target,
            usage,
            verdict,
        },
    ))
}

pub async fn verdict(ctx: &Ctx, args: VerdictArgs) -> Result<(), Error> {
    let held = Held::new(ctx, &args.holder)?;
    let verdict = args
        .word
        .or(args.verdict)
        .ok_or_else(|| Error::Input("name a verdict".to_owned()))?;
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
    let usage = usage(&args.usage)?;
    let body = judged(
        &held,
        verdict,
        findings,
        args.merge_commit,
        args.target,
        usage,
    )?;
    ctx.answer(&deliver(&held, Signer::Lane, Report::result(body)).await?)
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

/// A bug card's result to post, at a commit origin's main holds.
fn remedied(
    held: &Held,
    result: Option<types::RemedyWord>,
    commit: Option<String>,
    usage: Option<types::Usage>,
) -> Result<types::ResultBody, Error> {
    let commit = match (held, commit) {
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
    Ok(types::ResultBody::BugResult(types::ResultBodyBugResult {
        adopts: Vec::new(),
        kind: types::ResultBodyBugResultKind::Result,
        result,
        revision: commit_revision(commit),
        usage,
    }))
}

pub async fn bug_result(ctx: &Ctx, args: BugResultArgs) -> Result<(), Error> {
    let usage = usage(&args.usage)?;
    let held = Held::new(ctx, &args.holder)?;
    let body = remedied(&held, args.result.map(Into::into), args.commit, usage)?;
    ctx.answer(&deliver(&held, Signer::Lane, Report::result(body)).await?)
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
    let (signer, report) = match signer {
        None => (Signer::Lane, Report::Ask { body }),
        Some(signer) => (signer, Report::Release { body }),
    };
    ctx.answer(&deliver(&held, signer, report).await?)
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
    let written = api::patiently(|| {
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

#[derive(clap::Args)]
pub struct WorkArgs {
    /// The card's own worktree: one lane's, holding its newest claim in `.cm/claim.json`.
    #[arg(long)]
    worktree: PathBuf,
    /// Send the report kept in the worktree's `.cm/unsent.json`, and nothing else. A receipt
    /// or a refusal removes the file; with no answer it stays.
    #[arg(long, conflicts_with = "worker")]
    resend: bool,
    #[command(flatten)]
    worker: Option<Worker>,
}

#[derive(clap::Args)]
#[group(id = "worker")]
pub struct Worker {
    /// The lane the card is claimed on.
    #[arg(long)]
    lane: Id,
    /// The launch a start recorded for this worker.
    #[arg(long)]
    launch: Id,
    /// Only this card, or a gate, bug or child card under it.
    #[arg(long)]
    card: Id,
    /// The runner's best-effort note for the named work card.
    #[arg(long, hide = true)]
    start_note: Option<String>,
    /// A folder inside the worktree to delete when the claim ends. Repeatable.
    #[arg(long)]
    reap: Vec<String>,
    /// For a work card, work detached and commit straight to main. Requires a matching
    /// .cm-direct.toml on origin/main.
    #[arg(long)]
    direct: bool,
    #[arg(long, hide = true, value_parser = CloneOrigins::parse)]
    clone_origins: Option<CloneOrigins>,
    /// The lane's harness, run in the worktree with the packet on its standard input. It
    /// leaves its result in `.cm/result.json`, as `.cm/result.schema.json` describes it.
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

pub async fn work(ctx: &Ctx, args: WorkArgs) -> Result<(), Error> {
    let worker = match (args.resend, args.worker) {
        (true, _) => return resend(ctx, &args.worktree).await,
        (false, Some(worker)) => worker,
        (false, None) => {
            return Err(Error::Input(
                "name the claim with --lane, --launch, --card and `-- <command>`, or give --resend"
                    .to_owned(),
            ));
        }
    };
    let dir = args.worktree;
    let claim = ClaimArgs {
        lane: worker.lane,
        launch: Some(worker.launch.clone()),
        card: Some(worker.card.clone()),
        base: None,
        worktree: Some(dir.clone()),
        reap: worker.reap,
        direct: worker.direct,
    };
    if !take(ctx, claim, worker.clone_origins.as_ref(), Error::unfinal).await? {
        return Ok(());
    }
    let file = ClaimFile::held(&dir, &worker.launch)?;
    let resume_merge =
        same(file.lane.as_str(), worktree::MERGE) && MergeSubmission::read(&dir, &file)?.is_some();
    let lease_until = file.lease_until;
    let kind = file.card_kind;
    let note = worker
        .start_note
        .filter(|_| kind == CardKind::Work && same(&file.card, worker.card.as_str()));
    let held = Held::Worktree {
        dir: dir.clone(),
        file: Box::new(file),
    };
    if resume_merge {
        return submitted(ctx, &held, None, Vec::new(), None).await;
    }
    // One send with the lane token. A warning note cannot stop the harness.
    if let Some(note) = note
        && let Err(error) = held.add_note(note).await
    {
        eprintln!(
            "cm work: {}: could not leave review note: {error}",
            worker.card
        );
    }
    let (ran, usage) = match harness::ran(&dir, &worker.command, lease_until) {
        Ok(ran) => ran,
        Err(error) => {
            let stop = Error::Input(format!("the worker's command did not run: {error}"));
            return stopped(&held, stop, None, None).await;
        }
    };
    let closing = |reason: String| types::Closing {
        reason,
        usage: usage.clone(),
    };
    let report = match harness::said(&dir, kind) {
        Outcome::Release(problem) => {
            let ended = match ran {
                Ran::Exited(status) if !status.success() => {
                    format!("the worker's command failed: {status}")
                }
                Ran::Exited(status) => format!("the worker's command ended with {status}"),
                Ran::Cut => {
                    "the claim's lease had ten minutes left, so cm killed the worker's command"
                        .to_owned()
                }
            };
            Ok(Report::Release {
                body: closing(format!("{ended}, and {problem}")),
            })
        }
        Outcome::Ask(ask) => Ok(Report::Ask { body: closing(ask) }),
        Outcome::Submit { summary, adopt } => {
            return submitted(ctx, &held, Some(summary), adopt, usage).await;
        }
        Outcome::Verdict(verdict) => judged(
            &held,
            verdict.verdict,
            verdict.findings,
            None,
            None,
            usage.clone(),
        )
        .map(Report::result),
        Outcome::Result(result) => remedied(&held, result, None, usage.clone()).map(Report::result),
    };
    match report {
        Ok(report) => ctx.answer(&delivered(&held, Signer::Lane, report, Error::unfinal).await?),
        Err(stop) => stopped(&held, stop, usage, None).await,
    }
}

/// Step 7 for a work card: commit, push and submit as `cm submit` does. Where the direct push
/// may have landed, cm runs the `--commit` submit that line names itself (ruling 160).
async fn submitted(
    ctx: &Ctx,
    held: &Held,
    summary: Option<String>,
    adopt: Vec<String>,
    usage: Option<types::Usage>,
) -> Result<(), Error> {
    let mut args = SubmitArgs {
        holder: Holder::default(),
        summary,
        adopt,
        commit: None,
        usage: usage.as_ref().map(|u| {
            format!(
                "{}/{}/{}",
                u.input_tokens, u.cached_input_tokens, u.output_tokens
            )
        }),
    };
    let ready = match prepared(held, &args, usage.clone()).await {
        Err(Pushing::Unsure { said, head }) => {
            eprintln!("cm: {said}");
            args.commit = Some(head.to_string());
            prepared(held, &args, usage.clone()).await
        }
        ready => ready,
    };
    match ready {
        Ok(ready) => ctx.answer(&sent(held, ready, &args, Error::unfinal).await?),
        Err(Pushing::MergePending(error)) => Err(error),
        Err(Pushing::Stop(stop) | Pushing::Unsure { said: stop, .. }) => {
            stopped(held, stop, usage, None).await
        }
    }
}

/// Step 9: `cm work` has no agent to hand Git to, so a stop before any report is sent gives
/// the claim back with Git's words rather than holding the lease until it lapses.
async fn stopped<T>(
    held: &Held,
    stop: Error,
    usage: Option<types::Usage>,
    site: Option<ReportSite<'_>>,
) -> Result<T, Error> {
    let report = Report::Release {
        body: types::Closing {
            reason: stop.to_string(),
            usage,
        },
    };
    match site {
        Some(site) => delivered_in(held, Signer::Lane, report, Error::unfinal, site).await?,
        None => delivered(held, Signer::Lane, report, Error::unfinal).await?,
    };
    eprintln!(
        "cm: claim {} is given back with what stopped it",
        held.claim()
    );
    Err(stop)
}

/// `cm work --resend`: the report kept in `.cm/unsent.json`, sent as it was kept. A receipt or
/// a refusal is the API's final answer: the file goes and the answer is printed, a refused
/// submission with what it left pushed. With no answer, or a refusal a renewed token or a
/// newer cm may change, the file stays.
async fn resend(ctx: &Ctx, dir: &Path) -> Result<(), Error> {
    let kept = Unsent::read(dir)?;
    let held = Held::Bare {
        epoch: kept.epoch.clone(),
        lane: kept.lane.clone(),
        claim: kept.claim.clone(),
    };
    let path = dir.join(worktree::UNSENT);
    let remove = || std::fs::remove_file(&path).map_err(|e| Error::io(&path, e));
    let answer = answered(&held, kept.signer, &kept.report).await;
    if answer.is_err() {
        left(&kept.card, &kept.report);
    }
    match answer {
        Ok(written) => {
            remove()?;
            ctx.answer(&written)
        }
        Err(Error::Refused(problem)) => {
            remove()?;
            Err(Error::Input(format!(
                "refused {problem}: the answer is final, so {} is removed",
                path.display(),
            )))
        }
        Err(error) => {
            eprintln!("cm: {error}");
            Err(Error::Unsent(format!(
                "{} got no final answer; still kept in {}",
                kept.report.route(),
                path.display()
            )))
        }
    }
}
