//! The forge as the ship script reads and writes it, through the `gh` on `PATH`. Every call
//! names the repository and the pull request's number from the claim; none relies on the
//! directory it runs in. The one call that can merge is `enqueuePullRequest` with the expected
//! head, and nothing here runs `gh pr merge` or arms auto-merge.

use std::path::Path;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::git::Oid;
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

const PULL: &str = "query Pull($owner: String!, $name: String!, $number: Int!) { viewer { login } \
repository(owner: $owner, name: $name) { pullRequest(number: $number) { id state mergeable \
baseRefName headRefOid isMergeQueueEnabled mergeCommit { oid } mergeQueueEntry { id state \
enqueuedAt headCommit { oid } enqueuer { login } } timelineItems(last: 20, itemTypes: \
[REMOVED_FROM_MERGE_QUEUE_EVENT]) { nodes { ... on RemovedFromMergeQueueEvent { createdAt reason } } } } } }";

const ENQUEUE: &str = "mutation Enqueue($id: ID!, $head: GitObjectID!) { enqueuePullRequest(input: \
{pullRequestId: $id, expectedHeadOid: $head}) { mergeQueueEntry { id } } }";

const DEQUEUE: &str = "mutation Dequeue($id: ID!) { dequeuePullRequest(input: {id: $id}) { mergeQueueEntry { id } } }";

/// The one status the ship script writes, on the reviewed head, before it enqueues it.
const STATUS: &str = "cm/ship";

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum State {
    Open,
    Closed,
    Merged,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Mergeable {
    #[serde(rename = "MERGEABLE")]
    Clean,
    Conflicting,
    Unknown,
}

#[derive(Deserialize)]
pub struct Login {
    pub login: String,
}

#[derive(Deserialize)]
pub struct Commit {
    pub oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    pub state: String,
    pub enqueued_at: String,
    pub head_commit: Option<Commit>,
    pub enqueuer: Login,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Removal {
    pub created_at: String,
    pub reason: Option<String>,
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

/// The pull request as one GraphQL read gives it, with the account `gh` is signed in as.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pull {
    pub id: String,
    pub state: State,
    pub mergeable: Mergeable,
    pub base_ref_name: String,
    pub head_ref_oid: String,
    pub is_merge_queue_enabled: bool,
    pub merge_commit: Option<Commit>,
    pub merge_queue_entry: Option<Entry>,
    timeline_items: Nodes<Removal>,
    #[serde(skip)]
    pub viewer: String,
}

impl Pull {
    /// The newest removal from the queue after `since`, in seconds since 1970.
    pub fn removed_after(&self, since: u64) -> Option<&Removal> {
        let after = |r: &&Removal| seconds(&r.created_at).is_some_and(|at| at > since);
        self.timeline_items.nodes.iter().rfind(after)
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullData {
    viewer: Login,
    repository: Repository,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    pull_request: Pull,
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Enqueued {
    enqueue_pull_request: Option<Queued>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Queued {
    merge_queue_entry: Option<EntryId>,
}

#[derive(Deserialize)]
struct EntryId {
    id: String,
}

/// One required check of the pull request's head, as `gh pr checks` gives it.
#[derive(Deserialize)]
pub struct Check {
    pub name: String,
    pub state: String,
    pub bucket: String,
    pub link: String,
}

impl Check {
    /// The id of the run the check belongs to, from its link.
    pub fn run(&self) -> Option<&str> {
        let id = self
            .link
            .split("/actions/runs/")
            .nth(1)?
            .split('/')
            .next()?;
        (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    database_id: u64,
    head_branch: String,
    created_at: String,
}

#[derive(Deserialize)]
struct Jobs {
    jobs: Vec<Job>,
}

/// One job of a merge-group run and how it concluded.
#[derive(Deserialize)]
pub struct Job {
    pub name: String,
    pub conclusion: Option<String>,
}

/// The repository and pull request every call names, and the checkout `gh` runs in.
pub struct Forge<'a> {
    pub dir: &'a Path,
    pub repo: String,
    pub number: u64,
}

fn read<T: DeserializeOwned>(text: &str, what: &str) -> Result<T, Failed> {
    serde_json::from_str(text)
        .map_err(|e| Failed::Other(format!("{what} answered what does not read: {e}")))
}

impl Forge<'_> {
    fn owner_name(&self) -> (&str, &str) {
        self.repo.split_once('/').unwrap_or((&self.repo, ""))
    }

    /// `gh` with `args`: its standard output when it exits 0.
    fn gh(&self, args: &[&str]) -> Result<String, Failed> {
        let (command, out) = gh_output(self.dir, args).map_err(|e| Failed::Other(e.to_string()))?;
        let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        match out.status.code() {
            Some(0) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
            Some(4) => Err(Failed::Auth(format!("{command}: {said}"))),
            _ if said.contains("HTTP 401") => Err(Failed::Auth(format!("{command}: {said}"))),
            _ => Err(Failed::Other(format!("{command}: {said}"))),
        }
    }

    fn graphql(&self, query: &str, vars: &[(&str, &str)]) -> Result<String, Failed> {
        let query = format!("query={query}");
        let mut args = vec!["api", "graphql", "-f", &query];
        let vars: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
        for var in &vars {
            let typed = var.starts_with("number=");
            args.extend([if typed { "-F" } else { "-f" }, var.as_str()]);
        }
        self.gh(&args)
    }

    pub fn pull(&self) -> Result<Pull, Failed> {
        let (owner, name) = self.owner_name();
        let number = self.number.to_string();
        let text = self.graphql(
            PULL,
            &[("owner", owner), ("name", name), ("number", &number)],
        )?;
        let data: Data<PullData> = read(&text, "the pull request's read")?;
        let mut pull = data.data.repository.pull_request;
        pull.viewer = data.data.viewer.login;
        Ok(pull)
    }

    /// The required checks of the pull request's head. `gh pr checks` exits 8 while one is
    /// pending and 1 when one failed, printing the list either way.
    pub fn checks(&self) -> Result<Vec<Check>, Failed> {
        let number = self.number.to_string();
        let args = [
            "pr",
            "checks",
            &number,
            "-R",
            &self.repo,
            "--required",
            "--json",
            "name,state,bucket,link",
        ];
        let (command, out) =
            gh_output(self.dir, &args).map_err(|e| Failed::Other(e.to_string()))?;
        let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        match out.status.code() {
            Some(4) => Err(Failed::Auth(format!("{command}: {said}"))),
            _ if said.contains("HTTP 401") => Err(Failed::Auth(format!("{command}: {said}"))),
            _ if said.contains("no required checks") => Ok(Vec::new()),
            Some(0 | 1 | 8) => read(&String::from_utf8_lossy(&out.stdout), "gh pr checks"),
            _ => Err(Failed::Other(format!("{command}: {said}"))),
        }
    }

    pub fn rerun(&self, run: &str) -> Result<(), Failed> {
        self.gh(&["run", "rerun", run, "-R", &self.repo, "--failed"])
            .map(drop)
    }

    /// `cm/ship` as `success` on the reviewed head.
    pub fn status(&self, head: &Oid) -> Result<(), Failed> {
        let path = format!("repos/{}/statuses/{head}", self.repo);
        self.gh(&[
            "api",
            "-X",
            "POST",
            &path,
            "-f",
            "state=success",
            "-f",
            &format!("context={STATUS}"),
            "-f",
            "description=The head both reviews accepted, put in the merge queue",
        ])
        .map(drop)
    }

    /// Enqueues the pull request only while its head is `head`, and returns the entry's id.
    pub fn enqueue(&self, pull: &str, head: &Oid) -> Result<String, Failed> {
        let text = self.graphql(ENQUEUE, &[("id", pull), ("head", head.as_str())])?;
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
        self.graphql(DEQUEUE, &[("id", pull)]).map(drop)
    }

    /// The jobs of the queue's runs for this pull request into `base` made after `since`.
    pub fn queue_jobs(&self, base: &str, since: u64) -> Result<Vec<Job>, Failed> {
        let list = self.gh(&[
            "run",
            "list",
            "-R",
            &self.repo,
            "--event",
            "merge_group",
            "--json",
            "databaseId,conclusion,name,headBranch,createdAt",
        ])?;
        let runs: Vec<Run> = read(&list, "gh run list")?;
        let branch = format!("gh-readonly-queue/{base}/pr-{}-", self.number);
        let mut jobs = Vec::new();
        for run in runs.iter().filter(|r| {
            r.head_branch.starts_with(&branch)
                && seconds(&r.created_at).is_some_and(|at| at > since)
        }) {
            let id = run.database_id.to_string();
            let view = self.gh(&["run", "view", &id, "-R", &self.repo, "--json", "jobs"])?;
            jobs.extend(read::<Jobs>(&view, "gh run view")?.jobs);
        }
        Ok(jobs)
    }
}

/// Days since 1970 of a civil date.
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// Seconds since 1970 of a time as the forge writes one, `2026-12-09T10:00:00Z`.
pub fn seconds(text: &str) -> Option<u64> {
    let part = |at: usize, len: usize| text.get(at..at + len)?.parse::<i64>().ok();
    let shape = text.len() >= 20 && text.ends_with('Z') && text.get(10..11) == Some("T");
    if !shape {
        return None;
    }
    let date = days(part(0, 4)?, part(5, 2)?, part(8, 2)?);
    let time = part(11, 2)? * 3600 + part(14, 2)? * 60 + part(17, 2)?;
    u64::try_from(date * 86_400 + time).ok()
}

/// A time in seconds since 1970, as the forge writes one.
pub fn stamp(at: u64) -> String {
    let (day, rest) = (i64::try_from(at / 86_400).unwrap_or(0), at % 86_400);
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_forge_time_reads_back_as_written() {
        for at in [0, 951_782_400, 1_765_274_400, 4_102_444_799] {
            assert_eq!(super::seconds(&super::stamp(at)), Some(at));
        }
        assert_eq!(super::seconds("2026-12-09T10:00:00Z"), Some(1_796_810_400));
        assert_eq!(
            super::seconds("2026-12-09T10:00:00.5Z"),
            Some(1_796_810_400)
        );
        assert_eq!(super::seconds("2026-12-09 10:00:00Z"), None);
    }
}
