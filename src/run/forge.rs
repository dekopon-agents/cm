//! The forge as the ship script reads and writes it, through the `gh` on `PATH`. Every call
//! names the repository and the pull request's number from the claim; none relies on the
//! directory it runs in. The one call that can merge is `enqueuePullRequest` with the expected
//! head, and nothing here runs `gh pr merge` or arms auto-merge. A direct landing pushes with
//! Git, and here only reads main and closes the pull request.

mod poll;

pub(super) use poll::{Hint, Poll};

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::git::{Oid, unsigned};
use crate::spawn::Class;
use crate::worktree::gh_output;

/// How a forge call failed: refused for authentication (`gh` exits 4, or the forge answers
/// 401), which only a renewed login changes, or any other way.
pub enum Failed {
    Auth(String),
    Other(String),
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(why) => write!(f, "refused for authentication: {why}"),
            Self::Other(why) => f.write_str(why),
        }
    }
}

const PULL: &str = "query Pull($owner: String!, $name: String!, $number: Int!, $cursor: String) { viewer { login } \
repository(owner: $owner, name: $name) { databaseId pullRequest(number: $number) { id title state mergeable \
baseRefName baseRef { branchProtectionRule { requiredStatusCheckContexts } \
refUpdateRule { requiredStatusCheckContexts } } \
headRefOid isMergeQueueEnabled mergeCommit { oid } mergeQueueEntry { id state \
headCommit { oid } enqueuer { __typename login } } timelineItems(last: 1, itemTypes: \
[REMOVED_FROM_MERGE_QUEUE_EVENT]) { nodes { ... on RemovedFromMergeQueueEvent { id reason \
actor { login } beforeCommit { statusCheckRollup { contexts(first: 100, after: $cursor) { \
pageInfo { hasNextPage endCursor } nodes { __typename \
... on CheckRun { name conclusion detailsUrl isRequired(pullRequestNumber: $number) } \
... on StatusContext { context state targetUrl isRequired(pullRequestNumber: $number) } \
} } } } } } } } } }";

const ENQUEUE: &str = "mutation Enqueue($id: ID!, $head: GitObjectID!) { enqueuePullRequest(input: \
{pullRequestId: $id, expectedHeadOid: $head}) { mergeQueueEntry { id } } }";

const DEQUEUE: &str = "mutation Dequeue($id: ID!) { dequeuePullRequest(input: {id: $id}) { mergeQueueEntry { id } } }";

/// The one status the ship script writes, on the reviewed head, before it enqueues it.
const STATUS: &str = "cm/ship";

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum State {
    Open,
    Closed,
    Merged,
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Mergeable {
    #[serde(rename = "MERGEABLE")]
    Clean,
    Conflicting,
    Unknown,
}

#[derive(Deserialize, Serialize)]
pub struct Login {
    pub login: String,
    #[serde(rename = "__typename")]
    kind: Option<String>,
}

impl Login {
    pub(super) fn is_viewer(&self, viewer: &str) -> bool {
        self.login == viewer
            || (self.kind.as_deref() == Some("Bot")
                && viewer.strip_suffix("[bot]") == Some(self.login.as_str()))
    }
}

#[derive(Deserialize, Serialize)]
pub struct Commit {
    pub oid: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    pub state: String,
    pub head_commit: Option<Commit>,
    pub enqueuer: Login,
}

/// The newest removal of the pull request from the queue: the forge's id for it, its reason
/// in the forge's words (`merged`, `failed_checks`, `merge_conflict`), and who removed it.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Removal {
    pub id: String,
    pub reason: Option<String>,
    pub actor: Option<Login>,
    before_commit: Option<Group>,
    /// Each required check that ended without passing, across all pages of the queue's merge
    /// commit.
    #[serde(skip)]
    unpassed: Vec<Ended>,
}

/// A required check that ended without passing on the queue's merge.
#[derive(Clone)]
pub struct Ended {
    pub name: String,
    /// In the forge's words: `FAILURE`, `TIMED_OUT`, `CANCELLED`.
    state: String,
    /// Where it ran, when the forge says: an Actions check's is its job's, under its run's.
    address: Option<String>,
}

impl Ended {
    pub fn run(&self) -> Option<&str> {
        let (run, _) = ids(self.address.as_deref()?)?;
        Some(run)
    }

    /// What the note of a head's one more entry says of it, so a reader of the notes counts
    /// which checks fail by chance and can open the run.
    pub fn told(&self) -> String {
        let Self { name, state, .. } = self;
        match &self.address {
            Some(address) => format!("{name} {state} at {address}"),
            None => format!("{name} {state}"),
        }
    }
}

/// What the required checks on the queue's merge say of a removal.
pub enum Cause {
    /// Those that failed.
    Failed(Vec<Ended>),
    /// None failed, and at least one timed out or was cancelled.
    Late(Vec<Ended>),
    /// They don't say.
    Unknown,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Group {
    status_check_rollup: Option<Rollup>,
}

#[derive(Deserialize, Serialize)]
struct Rollup {
    contexts: Contexts,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Contexts {
    nodes: Vec<Option<Context>>,
    page_info: PageInfo,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "__typename", rename_all_fields = "camelCase")]
enum Context {
    CheckRun {
        name: String,
        conclusion: Option<String>,
        details_url: Option<String>,
        is_required: bool,
    },
    StatusContext {
        context: String,
        state: String,
        target_url: Option<String>,
        is_required: bool,
    },
}

impl Removal {
    /// A failed_checks removal can also mean a timeout or cancellation. Only the queue's
    /// own removal and an explicit failure on the merge it built establish a broken merge.
    fn queue_checks(&self) -> Option<&Contexts> {
        if self.reason.as_deref() != Some("failed_checks")
            || self.actor.as_ref()?.login != "github-merge-queue"
        {
            return None;
        }
        let group = self.before_commit.as_ref()?;
        Some(&group.status_check_rollup.as_ref()?.contexts)
    }

    pub fn cause(&self) -> Cause {
        let named = || (self.unpassed.iter()).filter(|c| !c.name.trim().is_empty());
        let failed: Vec<_> = named().filter(|c| c.state == "FAILURE").cloned().collect();
        if !failed.is_empty() {
            return Cause::Failed(failed);
        }
        let late = |c: &Ended| c.state == "TIMED_OUT" || c.state == "CANCELLED";
        if named().next().is_none() || !self.unpassed.iter().all(late) {
            return Cause::Unknown;
        }
        Cause::Late(named().cloned().collect())
    }
}

impl Context {
    /// A required check that ended without passing.
    fn unpassed(&self) -> Option<Ended> {
        match self {
            Self::CheckRun {
                name,
                conclusion: Some(state),
                details_url: address,
                is_required: true,
            }
            | Self::StatusContext {
                context: name,
                state,
                target_url: address,
                is_required: true,
            } => match state.as_str() {
                "SUCCESS" | "NEUTRAL" | "SKIPPED" | "PENDING" | "EXPECTED" => None,
                _ => Some(Ended {
                    name: name.clone(),
                    state: state.clone(),
                    address: address.clone().filter(|a| !a.is_empty()),
                }),
            },
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Base {
    branch_protection_rule: Option<Rule>,
    ref_update_rule: Option<Rule>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Rule {
    required_status_check_contexts: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
struct BranchRule {
    #[serde(rename = "type")]
    kind: String,
    parameters: Option<Parameters>,
}

#[derive(Deserialize, Serialize)]
struct Parameters {
    required_status_checks: Option<Vec<RequiredCheck>>,
}

#[derive(Deserialize, Serialize)]
struct RequiredCheck {
    context: String,
}

/// The pull request as one GraphQL read gives it, with the account `gh` is signed in as.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pull {
    pub id: String,
    /// Read only by a direct landing, for its commit's subject.
    pub title: Option<String>,
    pub state: State,
    pub mergeable: Mergeable,
    pub base_ref_name: String,
    base_ref: Option<Base>,
    pub head_ref_oid: String,
    pub is_merge_queue_enabled: bool,
    pub merge_commit: Option<Commit>,
    pub merge_queue_entry: Option<Entry>,
    timeline_items: Nodes<Removal>,
    #[serde(skip)]
    pub viewer: String,
    #[serde(skip)]
    repository_id: Option<u64>,
}

impl Pull {
    pub(super) fn merge_oid(&self) -> Result<Oid, String> {
        let commit = self
            .merge_commit
            .as_ref()
            .ok_or_else(|| "the forge names no merge commit".to_owned())?;
        Oid::parse(&commit.oid)
    }

    /// The viewer's update rule can be empty even when branch protection names checks
    /// the merge queue requires.
    fn protection_checks(&self) -> BTreeSet<String> {
        let Some(base) = &self.base_ref else {
            return BTreeSet::new();
        };
        [&base.branch_protection_rule, &base.ref_update_rule]
            .into_iter()
            .flatten()
            .filter_map(|rule| rule.required_status_check_contexts.as_ref())
            .flatten()
            .cloned()
            .collect()
    }

    /// The newest removal from the queue, if the pull request has one.
    pub fn removal(&self) -> Option<&Removal> {
        self.timeline_items.nodes.last()
    }

    /// The pull request and its queue entry, as a note and an ask give them.
    pub fn described(&self) -> String {
        let entry = match &self.merge_queue_entry {
            Some(e) => format!(
                "queue entry {} {} at {} by {}",
                e.id,
                e.state,
                e.head_commit
                    .as_ref()
                    .map_or("no commit", |c| c.oid.as_str()),
                e.enqueuer.login
            ),
            None => "no queue entry".to_owned(),
        };
        format!(
            "the pull request is {:?} at {}, {:?}, {entry}",
            self.state, self.head_ref_oid, self.mergeable
        )
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PullData {
    viewer: Login,
    repository: Repository,
}

#[derive(Deserialize, Serialize)]
struct PullErrors {
    #[serde(default)]
    errors: Vec<Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    database_id: Option<u64>,
    pull_request: Pull,
}

#[derive(Deserialize, Serialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Enqueued {
    enqueue_pull_request: Option<Queued>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Queued {
    merge_queue_entry: Option<EntryId>,
}

#[derive(Deserialize, Serialize)]
struct EntryId {
    id: String,
}

/// What the base branch's rules ask of a pull request's checks.
#[derive(PartialEq, Eq)]
pub enum Rules {
    /// The checks they require, by name.
    Required(BTreeSet<String>),
    /// GitHub gives a private repository on its free plan no branch rules, so none of its checks
    /// can be required: the ones the head reported are judged instead.
    Unavailable,
}

impl Rules {
    /// The checks that must report, whether or not they have.
    pub fn required(&self) -> BTreeSet<String> {
        match self {
            Self::Required(names) => names.clone(),
            Self::Unavailable => BTreeSet::new(),
        }
    }
}

/// GitHub's own words for a branch rules read its plan does not allow. Any other 403 is a token
/// or a limit, and says nothing of the rules.
fn no_rules(said: &str) -> bool {
    said.contains("Upgrade to GitHub Pro or make this repository public")
        && said.contains("HTTP 403")
}

/// One check of the pull request's head, as `gh pr checks` gives it.
#[derive(Deserialize, Serialize)]
pub struct Check {
    pub name: String,
    pub state: String,
    pub bucket: String,
    pub link: String,
}

impl Check {
    /// The ids of the run and the job the check is, from its link, `…/actions/runs/<run>/job/<job>`.
    /// A re-run gives each job a new id under the same run.
    pub fn ids(&self) -> Option<(&str, &str)> {
        ids(&self.link)
    }
}

fn ids(link: &str) -> Option<(&str, &str)> {
    let number = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    let (run, job) = link.split_once("/actions/runs/")?.1.split_once("/job/")?;
    let job = job.split(['/', '?', '#']).next()?;
    (number(run) && number(job)).then_some((run, job))
}

/// The attempt advances even if the required checks still show the old jobs.
#[derive(Deserialize, Serialize)]
pub struct Run {
    pub status: String,
    pub attempt: u64,
}

#[derive(Deserialize, Serialize)]
pub struct Jobs {
    jobs: Vec<Job>,
}

#[derive(Deserialize, Serialize)]
struct Job {
    id: u64,
    name: String,
    conclusion: Option<String>,
    steps: Option<Vec<serde_json::Value>>,
    runner_id: Option<u64>,
    runner_name: Option<String>,
}

impl Job {
    fn unassigned(&self) -> bool {
        self.conclusion.as_deref() == Some("cancelled")
            && self.steps.as_ref().is_some_and(Vec::is_empty)
            && self.runner_id == Some(0)
            && self.runner_name.as_deref() == Some("")
    }
}

const RUN_LIMIT: usize = 100;

/// An Actions run, as `gh run list --json` gives it. `conclusion` is empty until
/// the run completes.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Listed {
    pub database_id: u64,
    pub workflow_name: String,
    pub status: String,
    pub conclusion: String,
}

/// What the jobs behind a failed summary show, with those that did not pass besides the
/// summary itself.
pub enum Summary {
    /// A job failed, or the summary failed with no cancellation or timeout behind it.
    Failed(Vec<Unpassed>),
    Pending,
    /// Only cancellations or timeouts behind the summary.
    Late(Vec<Unpassed>),
    Unassigned(Vec<Unpassed>),
}

/// A job that did not pass, and how it ended in the forge's words: `failure`, `cancelled`,
/// `timed_out`.
pub struct Unpassed {
    pub name: String,
    pub conclusion: String,
}

/// What the latest attempt shows for a required job when the pass ends.
pub enum Latest {
    Passed,
    Unassigned,
    Other,
}

impl Jobs {
    /// The jobs API can answer with the attempt before the one a check already names.
    pub fn holds(&self, id: &str) -> bool {
        self.jobs.iter().any(|job| job.id.to_string() == id)
    }

    pub fn unassigned(&self, id: &str) -> bool {
        self.jobs
            .iter()
            .any(|job| job.id.to_string() == id && job.unassigned())
    }

    /// At the deadline the run can have finished before the check's link updates.
    pub fn latest(&self, name: &str, summary: Option<&str>) -> Latest {
        let Some(job) = self.jobs.iter().find(|job| job.name == name) else {
            return Latest::Other;
        };
        if matches!(
            job.conclusion.as_deref(),
            Some("success" | "skipped" | "neutral")
        ) {
            return Latest::Passed;
        }
        let unassigned = if Some(name) == summary {
            matches!(self.summary(&job.id.to_string()), Summary::Unassigned(_))
        } else {
            job.unassigned()
        };
        match unassigned {
            true => Latest::Unassigned,
            false => Latest::Other,
        }
    }

    /// Only the summary itself may report failure. A job still running could yet
    /// fail independently. Require the summary itself before inferring a machine wait.
    /// A summary that was itself cancelled counts among the jobs that did not pass.
    pub fn summary(&self, summary: &str) -> Summary {
        let mut found = false;
        let mut unassigned = true;
        let mut failed = false;
        let mut pending = false;
        let mut missed = Vec::new();
        for job in &self.jobs {
            let Some(conclusion) = &job.conclusion else {
                pending = true;
                continue;
            };
            let own = job.id.to_string() == summary;
            found |= own;
            match conclusion.as_str() {
                "failure" if own => continue,
                "success" | "skipped" | "neutral" => continue,
                "cancelled" | "timed_out" => {}
                _ => failed = true,
            }
            unassigned &= job.unassigned();
            missed.push(Unpassed {
                name: job.name.clone(),
                conclusion: conclusion.clone(),
            });
        }
        if !found || failed || missed.is_empty() {
            Summary::Failed(missed)
        } else if pending {
            Summary::Pending
        } else if unassigned {
            Summary::Unassigned(missed)
        } else {
            Summary::Late(missed)
        }
    }
}

/// The repository and pull request every call names, and the checkout `gh` runs in.
pub struct Forge<'a> {
    pub dir: &'a Path,
    pub repo: String,
    pub number: u64,
}

pub(super) fn read<T: DeserializeOwned + Serialize>(text: &str, what: &str) -> Result<T, Failed> {
    crate::strict::subset(text.as_bytes())
        .map_err(|e| Failed::Other(format!("{what} answered what does not read: {e}")))
}

/// `gh` with `args`, run in `dir`: its standard output when it exits 0. What it says of a
/// failure is kept in journals and told to people, so its URLs are [`unsigned`].
pub(super) fn call(dir: &Path, class: Class, args: &[&str]) -> Result<String, Failed> {
    invoke(dir, class, args)?.success()
}

/// A read may be abandoned. Writes use `call` and always wait for an answer.
pub(super) fn read_until(
    class: Class,
    args: &[&str],
    cancelled: &AtomicBool,
) -> Result<String, Failed> {
    reply(crate::worktree::gh_fed(
        Path::new("."),
        class,
        args,
        None,
        cancelled,
    ))?
    .success()
}

/// On exit 1, `gh api graphql` can still give us a partial answer.
struct Reply {
    text: String,
    failure: Option<String>,
}

fn invoke(dir: &Path, class: Class, args: &[&str]) -> Result<Reply, Failed> {
    reply(gh_output(dir, class, args))
}

pub(super) async fn query<T: DeserializeOwned + Serialize>(args: &[&str]) -> Result<T, Failed> {
    let owned = args.iter().map(|s| s.to_string()).collect();
    let text = query_reply(owned).await?.success()?;
    read(&text, &args.join(" "))
}

/// A read on the blocking pool. Dropping the future on Stop or timeout
/// tells the process runner to terminate and reap the command group.
async fn query_reply(owned: Vec<String>) -> Result<Reply, Failed> {
    struct Cancel(Arc<AtomicBool>);
    impl Drop for Cancel {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let cancel = Cancel(Arc::default());
    let flag = cancel.0.clone();
    tokio::task::spawn_blocking(move || {
        let args: Vec<_> = owned.iter().map(String::as_str).collect();
        reply(crate::worktree::gh_fed(
            Path::new("."),
            Class::Local,
            &args,
            None,
            &flag,
        ))
    })
    .await
    .map_err(|e| Failed::Other(format!("reading the forge: {e}")))?
}

fn reply(output: Result<(String, std::process::Output), crate::Error>) -> Result<Reply, Failed> {
    let (command, out) = output.map_err(|e| Failed::Other(unsigned(&e.to_string())))?;
    let said = unsigned(String::from_utf8_lossy(&out.stderr).trim());
    let failure = match out.status.code() {
        Some(0) => None,
        Some(4) => return Err(Failed::Auth(format!("{command}: {said}"))),
        _ if said.contains("HTTP 401") => return Err(Failed::Auth(format!("{command}: {said}"))),
        Some(1) if !out.stdout.is_empty() => Some(format!("{command}: {said}")),
        _ => return Err(Failed::Other(format!("{command}: {said}"))),
    };
    Ok(Reply {
        text: String::from_utf8_lossy(&out.stdout).into_owned(),
        failure,
    })
}

impl Reply {
    fn success(self) -> Result<String, Failed> {
        match self.failure {
            Some(why) => Err(Failed::Other(why)),
            None => Ok(self.text),
        }
    }

    fn pull(self) -> Result<Pull, Failed> {
        let what = "the pull request's read";
        let PullErrors { errors } = read(&self.text, what).map_err(|e| match &self.failure {
            Some(why) => Failed::Other(format!("{why}: {e}")),
            None => e,
        })?;
        let data: Data<PullData> = if errors.is_empty() {
            read(&self.success()?, what)?
        } else {
            // An App can read the viewer's update rule even when GitHub refuses
            // the classic protection rule. Keep the paths even if data is incomplete.
            let why = self.failure.as_deref().unwrap_or("gh api graphql");
            let refused = || {
                let fields = errors
                    .iter()
                    .map(|e| format!("{}: {}", e["path"], e["message"]))
                    .collect::<Vec<_>>()
                    .join(", ");
                unsigned(&format!("{why}: {fields}"))
            };
            let path = serde_json::json!([
                "repository",
                "pullRequest",
                "baseRef",
                "branchProtectionRule"
            ]);
            if errors
                .iter()
                .any(|e| e["type"] != "FORBIDDEN" || e["path"] != path)
            {
                return Err(Failed::Other(refused()));
            }
            let data: Data<PullData> =
                read(&self.text, what).map_err(|e| Failed::Other(format!("{}: {e}", refused())))?;
            let base = &data.data.repository.pull_request.base_ref;
            if base.as_ref().is_none_or(|b| b.ref_update_rule.is_none()) {
                return Err(Failed::Other(refused()));
            }
            data
        };
        let mut pull = data.data.repository.pull_request;
        pull.viewer = data.data.viewer.login;
        pull.repository_id = data.data.repository.database_id;
        Ok(pull)
    }
}

/// Only a completed comparison can show that `head` lacks `commit`.
/// A 404 can also mean the head itself could not be read.
pub(super) fn holds(dir: &Path, repo: &str, head: &str, commit: &Oid) -> Result<bool, Failed> {
    let compare = format!("repos/{repo}/compare/{commit}...{head}");
    let status = call(dir, Class::Local, &["api", &compare, "--jq", ".status"])?;
    match status.trim() {
        "identical" | "ahead" => Ok(true),
        "behind" | "diverged" => Ok(false),
        other => Err(Failed::Other(format!(
            "{compare} returned unexpected status {other:?}"
        ))),
    }
}

/// A pull request as the commit it merged as lists it.
#[derive(Deserialize, Serialize)]
struct Landing {
    html_url: String,
    merge_commit_sha: Option<String>,
}

/// The number of a pull request of `repo`, from its address.
pub(crate) fn number(pull: &str, repo: &str) -> Option<u64> {
    let (at, number) = pull.rsplit_once("/pull/")?;
    let (at, repo) = (at.to_ascii_lowercase(), repo.to_ascii_lowercase());
    at.ends_with(&format!("/{repo}"))
        .then(|| number.parse().ok())
        .flatten()
}

/// The address of the pull request of `repo` that merged as `commit`, if one did.
pub(crate) fn landed_by(dir: &Path, repo: &str, commit: &Oid) -> Result<Option<String>, Failed> {
    let path = format!("repos/{repo}/commits/{commit}/pulls");
    let text = call(dir, Class::Local, &["api", &path])?;
    let pulls: Vec<Landing> = read(&text, &path)?;
    Ok(pulls
        .into_iter()
        .find(|p| p.merge_commit_sha.as_deref() == Some(commit.as_str()))
        .map(|p| p.html_url))
}

impl Forge<'_> {
    fn owner_name(&self) -> (&str, &str) {
        self.repo.split_once('/').unwrap_or((&self.repo, ""))
    }

    /// `gh` with `args`: its standard output when it exits 0.
    fn gh(&self, class: Class, args: &[&str]) -> Result<String, Failed> {
        call(self.dir, class, args)
    }

    fn graphql_args(query: &str, vars: &[(&str, &str)]) -> Vec<String> {
        let mut args = vec![
            "api".into(),
            "graphql".into(),
            "-f".into(),
            format!("query={query}"),
        ];
        for (key, value) in vars {
            let flag = if *key == "number" { "-F" } else { "-f" };
            args.extend([flag.into(), format!("{key}={value}")]);
        }
        args
    }

    fn graphql(&self, class: Class, query: &str, vars: &[(&str, &str)]) -> Result<Reply, Failed> {
        let args = Self::graphql_args(query, vars);
        invoke(
            self.dir,
            class,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )
    }

    fn pull_args(&self, cursor: Option<&str>) -> Vec<String> {
        let (owner, name) = self.owner_name();
        let number = self.number.to_string();
        let mut vars = vec![
            ("owner", owner),
            ("name", name),
            ("number", number.as_str()),
        ];
        if let Some(cursor) = cursor {
            vars.push(("cursor", cursor));
        }
        Self::graphql_args(PULL, &vars)
    }

    /// The loop only needs the first page. Ship reads the tree after resume.
    pub(super) async fn read_pull(&self) -> Result<Pull, Failed> {
        query_reply(self.pull_args(None)).await?.pull()
    }

    fn pull_page(&self, cursor: Option<&str>) -> Result<Pull, Failed> {
        let args = self.pull_args(cursor);
        invoke(
            self.dir,
            Class::Local,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )?
        .pull()
    }

    /// Keep the latest pull state, but never combine checks from different removals.
    pub fn pull(&self) -> Result<Pull, Failed> {
        let mut pull = self.pull_page(None)?;
        let mut unpassed = Vec::new();
        let mut cursors = std::collections::HashSet::new();
        while let Some(removal) = pull.timeline_items.nodes.last_mut()
            && let Some(checks) = removal.queue_checks()
        {
            unpassed.extend(checks.nodes.iter().flatten().filter_map(Context::unpassed));
            if !checks.page_info.has_next_page {
                removal.unpassed = unpassed;
                break;
            }
            let cursor = checks.page_info.end_cursor.as_deref().ok_or_else(|| {
                Failed::Other("the queue's checks have another page but no cursor".to_owned())
            })?;
            if !cursors.insert(cursor.to_owned()) {
                return Err(Failed::Other(
                    "the queue's checks repeated a page cursor".to_owned(),
                ));
            }
            let next = self.pull_page(Some(cursor))?;
            if next
                .removal()
                .is_none_or(|r| r.id != removal.id || r.queue_checks().is_none())
            {
                return Err(Failed::Other(
                    "the queue removal changed while reading its checks".to_owned(),
                ));
            }
            pull = next;
        }
        Ok(pull)
    }

    fn rules_path(&self, pull: &Pull) -> String {
        let branch = utf8_percent_encode(&pull.base_ref_name, NON_ALPHANUMERIC);
        format!("repos/{}/rules/branches/{branch}", self.repo)
    }

    /// Rulesets can require checks even when both GraphQL rules are null. Read the
    /// rules in force on the base branch, including checks that have yet to report.
    pub fn rules(&self, pull: &Pull) -> Result<Rules, Failed> {
        let path = self.rules_path(pull);
        let text = match self.gh(Class::Local, &["api", &path, "--paginate", "--slurp"]) {
            Err(Failed::Other(said)) if no_rules(&said) => return Ok(Rules::Unavailable),
            read => read?,
        };
        let pages: Vec<Vec<BranchRule>> = read(&text, &path)?;
        let mut required = pull.protection_checks();
        required.extend(Self::contexts(pages, &path)?);
        Ok(Rules::Required(required))
    }

    fn contexts(pages: Vec<Vec<BranchRule>>, path: &str) -> Result<BTreeSet<String>, Failed> {
        let mut required = BTreeSet::new();
        for rule in pages.into_iter().flatten() {
            if rule.kind != "required_status_checks" {
                continue;
            }
            let Some(checks) = rule.parameters.and_then(|p| p.required_status_checks) else {
                return Err(Failed::Other(format!(
                    "{path}: required_status_checks rule has no check list"
                )));
            };
            required.extend(checks.into_iter().map(|check| check.context));
        }
        Ok(required)
    }

    /// The checks reported so far on the pull request's head: the required ones, or every one
    /// where the repository can't have rules. `gh pr checks` exits
    /// 8 while one is pending and 1 when one failed, printing the list either way. A head just
    /// pushed, or one that conflicts with its base, can have no check of any kind yet.
    pub fn checks(&self, rules: &Rules) -> Result<Vec<Check>, Failed> {
        let number = self.number.to_string();
        let mut args = vec!["pr", "checks", &number, "-R", &self.repo];
        if let Rules::Required(_) = rules {
            args.push("--required");
        }
        args.extend(["--json", "name,state,bucket,link"]);
        let (command, out) =
            gh_output(self.dir, Class::Local, &args).map_err(|e| Failed::Other(e.to_string()))?;
        let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        match out.status.code() {
            Some(4) => Err(Failed::Auth(format!("{command}: {said}"))),
            _ if said.contains("HTTP 401") => Err(Failed::Auth(format!("{command}: {said}"))),
            _ if said.contains("no required checks") || said.contains("no checks reported") => {
                Ok(Vec::new())
            }
            Some(0 | 1 | 8) => read(&String::from_utf8_lossy(&out.stdout), "gh pr checks"),
            _ => Err(Failed::Other(format!("{command}: {said}"))),
        }
    }

    /// Every page of the latest attempt, including jobs behind a required summary.
    pub fn jobs(&self, run: &str) -> Result<Jobs, Failed> {
        let path = format!("repos/{}/actions/runs/{run}/jobs", self.repo);
        let text = self.gh(Class::Local, &["api", &path, "--paginate", "--slurp"])?;
        let pages: Vec<Jobs> = read(&text, &path)?;
        Ok(Jobs {
            jobs: pages.into_iter().flat_map(|page| page.jobs).collect(),
        })
    }

    pub fn run(&self, run: &str) -> Result<Run, Failed> {
        let text = self.gh(
            Class::Local,
            &[
                "run",
                "view",
                run,
                "-R",
                &self.repo,
                "--json",
                "status,attempt",
            ],
        )?;
        read(&text, "gh run view")
    }

    /// The required job may only summarize the failure of another job in this run.
    pub fn failed_steps(&self, run: &str) -> Result<String, Failed> {
        self.gh(
            Class::Local,
            &["run", "view", run, "-R", &self.repo, "--log-failed"],
        )
    }

    pub fn rerun(&self, run: &str) -> Result<(), Failed> {
        self.gh(
            Class::Network,
            &["run", "rerun", run, "-R", &self.repo, "--failed"],
        )
        .map(drop)
    }

    /// `cm/ship` as `success` on the reviewed head.
    pub fn status(&self, head: &Oid) -> Result<(), Failed> {
        let path = format!("repos/{}/statuses/{head}", self.repo);
        self.gh(
            Class::Network,
            &[
                "api",
                "-X",
                "POST",
                &path,
                "-f",
                "state=success",
                "-f",
                &format!("context={STATUS}"),
                "-f",
                "description=The accepted head, put in the merge queue",
            ],
        )
        .map(drop)
    }

    /// Runs on the given commit.
    pub fn runs(&self, commit: &Oid) -> Result<Vec<Listed>, Failed> {
        self.list_runs(&["--commit", commit.as_str()])
    }

    /// Recent Actions runs, newest first.
    fn list_runs(&self, filters: &[&str]) -> Result<Vec<Listed>, Failed> {
        let limit = RUN_LIMIT.to_string();
        let mut args = vec!["run", "list", "-R", self.repo.as_str()];
        args.extend_from_slice(filters);
        args.extend([
            "--limit",
            &limit,
            "--json",
            "databaseId,workflowName,status,conclusion",
        ]);
        let text = self.gh(Class::Local, &args)?;
        read(&text, "gh run list")
    }

    /// A full page of recent runs can hide an older one. In that case
    /// look through the active statuses before declaring the branch idle.
    pub fn blocking_run(
        &self,
        branch: &str,
        workflows: &[String],
    ) -> Result<Option<Listed>, Failed> {
        let active =
            |run: &Listed| run.status != "completed" && workflows.contains(&run.workflow_name);
        let runs = self.list_runs(&["--branch", branch])?;
        let full = runs.len() == RUN_LIMIT;
        let found = runs.into_iter().find(active);
        if found.is_some() || !full {
            return Ok(found);
        }
        for status in ["requested", "waiting", "pending", "queued", "in_progress"] {
            let runs = self.list_runs(&["--branch", branch, "--status", status])?;
            let full = runs.len() == RUN_LIMIT;
            if let Some(run) = runs.into_iter().find(active) {
                return Ok(Some(run));
            }
            if full {
                return Err(Failed::Other(format!(
                    "at least {RUN_LIMIT} runs on {branch} are {status}. Check for older runs before retrying the landing."
                )));
            }
        }
        Ok(None)
    }

    pub fn holds(&self, branch: &str, commit: &Oid) -> Result<bool, Failed> {
        holds(self.dir, &self.repo, branch, commit)
    }

    /// Closes the pull request with `comment`.
    pub fn close(&self, comment: &str) -> Result<(), Failed> {
        let number = self.number.to_string();
        self.gh(
            Class::Network,
            &[
                "pr",
                "close",
                &number,
                "-R",
                &self.repo,
                "--comment",
                comment,
            ],
        )
        .map(drop)
    }

    /// Enqueues the pull request only while its head is `head`, and returns the entry's id.
    pub fn enqueue(&self, pull: &str, head: &Oid) -> Result<String, Failed> {
        let text = self
            .graphql(
                Class::Network,
                ENQUEUE,
                &[("id", pull), ("head", head.as_str())],
            )?
            .success()?;
        let data: Data<Enqueued> = read(&text, "the enqueue")?;
        data.data
            .enqueue_pull_request
            .and_then(|q| q.merge_queue_entry)
            .map(|e| e.id)
            .ok_or(Failed::Other(
                "the enqueue answered with no entry".to_owned(),
            ))
    }

    /// Takes the pull request out of the queue: the call names the pull request, not an entry.
    pub fn dequeue(&self, pull: &str) -> Result<(), Failed> {
        self.graphql(Class::Network, DEQUEUE, &[("id", pull)])?
            .success()
            .map(drop)
    }
}
