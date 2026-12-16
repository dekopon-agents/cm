//! The deploy of the loop's newest release, once it is ready: no one approves it, and there is
//! no window. The deploy repository's own workflow makes every write there: `open` a pull
//! request pinning the release, `update` it when `main` moved, and `merge` it at its head once
//! its render check passed. cm only dispatches it and reads the forge back.
//!
//! After the merge, the live check, all within [`DEADLINE`] of the pull request's merge, the
//! turn held no longer than what is left of it: the parent Argo app is Synced at
//! the merge commit (refreshed once after a minute); the deployed app is Synced there, Healthy
//! and its last operation ran on the new chart (an operation stuck on the old chart for two
//! minutes is terminated once); every pod in its resource tree runs the pinned digest; the
//! probe workflow's push run for the merge commit succeeded; and one signed turn through the
//! gateway's check transport answered. Only then is the release deployed.
//!
//! Each pass makes at most one write, a dispatch, a refresh, a terminate or the turn, and reads
//! the rest back. `deploy.json` in the state directory keeps the deploy in flight, each write
//! recorded before it is made, and the deploys that ended, with any line the webhook has not
//! taken yet.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use percent_encoding::utf8_percent_encode;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::task::JoinHandle;

use super::turn::{self, Heard};
use super::{Answer, Failed, Gh, GitRef, PART, Run, Runs, UNSEEN, now, post};
use crate::id::Id;

/// The live check, from the pull request's merge, and any wait for its render check.
const DEADLINE: Duration = Duration::from_secs(30 * 60);
/// The parent app is refreshed once if it is not Synced at the merge commit by then.
const REFRESH: Duration = Duration::from_secs(60);
/// An operation on the old chart while the spec names the new one is terminated once after this.
const STUCK: Duration = Duration::from_secs(2 * 60);
/// The ended deploys `deploy.json` keeps.
const ENDED: usize = 20;

/// The `[release.deploy]` table. Off unless `enabled = true`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    #[serde(default)]
    pub(super) enabled: bool,
    /// The deploy repository, `owner/name`.
    repository: String,
    /// Its deploy workflow, which takes `action`, `file`, `branch`, `lines`, `expected_head` and
    /// `rollback`, and names its runs `deploy <branch> <action> <expected_head>`.
    workflow: String,
    /// The pin file the workflow writes.
    file: String,
    /// The branch, and each new pin line: templates filled with `{core}`, `{chart}` and
    /// `{digest}`.
    branch: String,
    lines: Vec<String>,
    /// The name of the check that renders the pull request's head.
    render_check: String,
    /// The workflow whose push run for the merge commit probes the deploy.
    probe_workflow: String,
    /// The image tag whose digest the release names under "Container images", a template
    /// filled with `{core}` and `{chart}`.
    image: String,
    argo_url: String,
    /// A file holding the Argo CD token.
    argo_token_file: PathBuf,
    /// Files each holding one more header for Argo CD, `Name: value`, for an access proxy.
    #[serde(default)]
    argo_header_files: Vec<PathBuf>,
    /// The parent app, then the deployed app.
    argo_apps: [String; 2],
    /// The gateway's check transport, ending in `/webhooks/check`.
    check_url: String,
    /// A file holding the check's shared secret.
    check_secret_file: PathBuf,
    /// The message the check's turn is asked.
    check_text: String,
}

/// What the deploy fills its templates with.
struct Pins<'a> {
    core: &'a str,
    chart: &'a str,
    digest: &'a str,
}

impl Pins<'_> {
    fn fill(&self, template: &str) -> String {
        template
            .replace("{core}", self.core)
            .replace("{chart}", self.chart)
            .replace("{digest}", self.digest)
    }
}

/// The digest the release names for `image` under its "Container images" heading: on the line
/// with a word that is exactly `image`, the `sha256:` digest written after it or beside it. A
/// tag that only starts with `image` is another image.
fn digest(body: &str, image: &str) -> Option<String> {
    let is_digest = |word: &str| {
        word.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    };
    body.lines()
        .skip_while(|line| !line.contains("Container images"))
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('#'))
        .find_map(|line| {
            let words: Vec<&str> = line
                .split(|c: char| c.is_whitespace() || "`|,;()[]<>*".contains(c))
                .filter(|word| !word.is_empty())
                .collect();
            let named = words
                .iter()
                .any(|word| word.split('@').next() == Some(image));
            named
                .then(|| {
                    words
                        .iter()
                        .filter_map(|word| word.rsplit('@').next())
                        .find(|word| is_digest(word))
                })
                .flatten()
                .map(str::to_owned)
        })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Open,
    Update,
    Merge,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Update => "update",
            Self::Merge => "merge",
        }
    }

    /// The action a run's name gives.
    fn named(word: &str) -> Option<Self> {
        [Self::Open, Self::Update, Self::Merge]
            .into_iter()
            .find(|action| action.as_str() == word)
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A run of the deploy workflow, as its name tells it: `deploy <branch> <action> <head>`.
fn titled(run: &Run) -> Option<(&str, &str, &str)> {
    let mut words = run.display_title.split_whitespace();
    if words.next()? != "deploy" {
        return None;
    }
    let named = (words.next()?, words.next()?, words.next()?);
    words.next().is_none().then_some(named)
}

/// A run of the workflow for `branch` that is queued or running.
fn in_flight<'a>(runs: &'a [Run], branch: &str) -> Option<&'a Run> {
    runs.iter()
        .filter(|run| run.ended().is_none())
        .find(|run| titled(run).is_some_and(|(b, ..)| b == branch))
}

/// The deploy of one release, kept until it ends.
#[derive(Clone, Deserialize, Serialize)]
struct Flight {
    /// The release's core tag.
    core: String,
    /// The chart version the deployed app must run on.
    chart_version: String,
    /// `sha256:<hex>`, the image the pods must run.
    digest: String,
    branch: String,
    lines: Vec<String>,
    stage: Stage,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// A dispatch of `action` with `head` as `expected_head`, recorded at `at` before it is
    /// made, on a branch made from `main` at `base`.
    Run {
        action: Action,
        head: String,
        base: String,
        at: u64,
    },
    /// The pull request, its branch made from `main` at `base`, waits for its render check.
    Pull {
        base: String,
        since: u64,
    },
    Live(Live),
}

/// The live check after the merge.
#[derive(Clone, Deserialize, Serialize)]
struct Live {
    merge: String,
    /// When the pull request merged: the live check's [`DEADLINE`] runs from here.
    since: u64,
    /// The parent app's one refresh was made.
    refreshed: bool,
    /// Since when the deployed app's operation was seen stuck on the old chart.
    stuck: Option<u64>,
    /// Its one terminate was made.
    terminated: bool,
    /// When the turn was sent.
    sent: Option<u64>,
}

/// A step of the live check.
#[derive(Clone, Copy)]
enum Check {
    Parent = 1,
    App = 2,
    Pods = 3,
    Probe = 4,
    Turn = 5,
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Parent => "the parent app",
            Self::App => "the deployed app",
            Self::Pods => "the pods",
            Self::Probe => "the probe",
            Self::Turn => "one real turn",
        };
        write!(f, "step {} ({name})", *self as u8)
    }
}

/// Why a deploy ended without the new version serving.
enum Failure {
    NoDigest {
        tag: String,
        image: String,
    },
    /// The forge refused a dispatch.
    Rejected {
        action: Action,
        why: String,
    },
    Unseen {
        action: Action,
        head: String,
    },
    Ended {
        action: Action,
        run: u64,
        conclusion: String,
    },
    NoPull {
        branch: String,
    },
    Render {
        head: String,
        conclusion: String,
    },
    RenderLate {
        head: String,
    },
    Unmerged {
        branch: String,
    },
    Live {
        check: Check,
        saw: String,
    },
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDigest { tag, image } => write!(
                f,
                "the release {tag} names no digest for {image} under Container images"
            ),
            Self::Rejected { action, why } => {
                write!(f, "the forge refused the {action} dispatch: {why}")
            }
            Self::Unseen { action, head } => write!(
                f,
                "the {action} dispatch at {head} showed no run in {} minutes",
                UNSEEN.as_secs() / 60
            ),
            Self::Ended {
                action,
                run,
                conclusion,
            } => write!(f, "the {action} run {run} ended {conclusion}"),
            Self::NoPull { branch } => write!(f, "no pull request is open from {branch}"),
            Self::Render { head, conclusion } => write!(
                f,
                "the render check on {head} ended {conclusion}; the release may need a config \
                 change in the deploy repository"
            ),
            Self::RenderLate { head } => write!(
                f,
                "the render check on {head} did not finish in {} minutes",
                DEADLINE.as_secs() / 60
            ),
            Self::Unmerged { branch } => {
                write!(
                    f,
                    "the merge run succeeded and no pull request from {branch} is merged"
                )
            }
            Self::Live { check, saw } => write!(f, "at {check}: {saw}"),
        }
    }
}

/// Where a pass stopped.
enum Step {
    InFlight {
        run: u64,
        branch: String,
    },
    Dispatched {
        action: Action,
        branch: String,
        head: String,
    },
    Unlisted {
        action: Action,
        head: String,
    },
    /// A run of the dispatch it would make was already made, and is followed instead.
    Made {
        action: Action,
        run: u64,
    },
    Running {
        action: Action,
        run: u64,
    },
    Render {
        head: String,
    },
    Waiting {
        check: Check,
        saw: String,
    },
    Refreshed(String),
    Terminated {
        app: String,
        chart: String,
    },
    Sent,
    Answering {
        seconds: u64,
    },
    /// The deploy ended, and its line was logged.
    Ended,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InFlight { run, branch } => write!(
                f,
                "deploy run {run} for {branch} is queued or running; waiting for it"
            ),
            Self::Dispatched {
                action,
                branch,
                head,
            } => write!(f, "dispatched {action} of {branch} at {head}"),
            Self::Unlisted { action, head } => write!(
                f,
                "made the {action} dispatch at {head}, and the forge does not show it yet"
            ),
            Self::Made { action, run } => {
                write!(f, "the {action} run {run} was already made; following it")
            }
            Self::Running { action, run } => write!(f, "waiting for the {action} run {run}"),
            Self::Render { head } => write!(f, "waiting for the render check on {head}"),
            Self::Waiting { check, saw } => write!(f, "waiting at {check}: {saw}"),
            Self::Refreshed(app) => write!(f, "refreshed the parent app {app}"),
            Self::Terminated { app, chart } => {
                write!(
                    f,
                    "terminated the operation of {app} stuck on chart {chart}"
                )
            }
            Self::Sent => f.write_str("sent the check's turn; waiting for its answer"),
            Self::Answering { seconds } => {
                write!(
                    f,
                    "waiting for the check's answer, sent {seconds} seconds ago"
                )
            }
            Self::Ended => f.write_str("the deploy ended"),
        }
    }
}

/// Why a pass could not tell where the deploy stands, or could not move it.
enum Problem {
    Forge(Failed),
    /// A dispatch that may have been made: its run is waited for.
    Unanswered {
        action: Action,
        failed: Failed,
    },
    Argo(String),
    /// A file the settings name.
    File(String),
    State {
        path: PathBuf,
        why: String,
    },
}

impl From<Failed> for Problem {
    fn from(failed: Failed) -> Self {
        Self::Forge(failed)
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forge(failed) => write!(f, "{failed}"),
            Self::Unanswered { action, failed } => write!(
                f,
                "the {action} dispatch got no clear answer ({failed}); waiting for its run"
            ),
            Self::Argo(why) => write!(f, "Argo CD: {why}"),
            Self::File(why) => f.write_str(why),
            Self::State { path, why } => write!(f, "{}: {why}", path.display()),
        }
    }
}

/// What `deploy.json` in the state directory keeps.
#[derive(Default, Deserialize, Serialize)]
struct Kept {
    flight: Option<Flight>,
    /// The newest deploys that ended, newest last.
    #[serde(default)]
    ended: Vec<Ended>,
}

#[derive(Deserialize, Serialize)]
struct Ended {
    /// The core tag of the release.
    tag: String,
    /// The line the webhook has not taken yet.
    untold: Option<String>,
}

struct Store {
    path: PathBuf,
    kept: Kept,
}

impl Store {
    fn open(epoch: &Id) -> Result<Self, Problem> {
        let path = crate::setup::state_dir(epoch)
            .map_err(|e| Problem::State {
                path: PathBuf::from("the state directory"),
                why: e.to_string(),
            })?
            .join("deploy.json");
        let kept = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| Problem::State {
                path: path.clone(),
                why: e.to_string(),
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Kept::default(),
            Err(e) => {
                return Err(Problem::State {
                    path,
                    why: e.to_string(),
                });
            }
        };
        Ok(Self { path, kept })
    }

    fn save(&self) -> Result<(), Problem> {
        let state = |e: &dyn fmt::Display| Problem::State {
            path: self.path.clone(),
            why: e.to_string(),
        };
        let text = serde_json::to_string_pretty(&self.kept).map_err(|e| state(&e))?;
        let part = self.path.with_extension("part");
        self.path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&part, text))
            .and_then(|()| fs::rename(&part, &self.path))
            .map_err(|e| state(&e))
    }

    fn keep(&mut self, flight: Flight) -> Result<(), Problem> {
        self.kept.flight = Some(flight);
        self.save()
    }

    /// Ends the deploy of `tag`: logs its line, and keeps it for the webhook when there is one.
    fn end(&mut self, release: &super::Settings, tag: &str, line: String) -> Result<Step, Problem> {
        tracing::info!("cm run: deploy: {line}");
        self.kept.flight = None;
        self.kept.ended.push(Ended {
            tag: tag.to_owned(),
            untold: release.webhook_file.is_some().then_some(line),
        });
        let over = self.kept.ended.len().saturating_sub(ENDED);
        self.kept.ended.drain(..over);
        self.save()?;
        Ok(Step::Ended)
    }

    fn fail(
        &mut self,
        release: &super::Settings,
        tag: &str,
        failure: Failure,
    ) -> Result<Step, Problem> {
        let repo = &release.repository;
        let line = match failure {
            Failure::Live { check, saw } => {
                format!("{repo}: the deploy of {tag} failed at {check}: {saw}")
            }
            other => format!("{repo}: the deploy of {tag} failed: {other}"),
        };
        self.end(release, tag, line)
    }
}

/// The bytes of a file a setting names, its trailing newline trimmed.
fn key(file: &Path) -> Result<Vec<u8>, Problem> {
    let mut bytes =
        fs::read(file).map_err(|e| Problem::File(format!("{}: {e}", file.display())))?;
    while bytes.last().is_some_and(|b| matches!(b, b'\n' | b'\r')) {
        bytes.pop();
    }
    Ok(bytes)
}

/// The text of a file a setting names, its trailing newline trimmed.
fn secret(file: &Path) -> Result<String, Problem> {
    String::from_utf8(key(file)?).map_err(|e| Problem::File(format!("{}: {e}", file.display())))
}

/// When a pull request merged, in Unix seconds and never later than now. A time that does not
/// read counts from now, and the log says so.
fn merged_since(repo: &str, merged_at: &str) -> u64 {
    let now = now();
    match OffsetDateTime::parse(merged_at, &Rfc3339) {
        Ok(at) => u64::try_from(at.unix_timestamp()).map_or(0, |at| at.min(now)),
        Err(e) => {
            tracing::info!(
                "cm run: deploy: {repo}: the merge time {merged_at:?} does not read ({e}); \
                 the live check's minutes run from now"
            );
            now
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Published {
    body: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Pull {
    number: u64,
    state: String,
    merged_at: Option<String>,
    merge_commit_sha: Option<String>,
    head: Head,
}

#[derive(Deserialize, Serialize)]
struct Head {
    sha: String,
}

#[derive(Deserialize, Serialize)]
struct CheckRuns {
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize, Serialize)]
struct CheckRun {
    id: u64,
    name: String,
    status: String,
    conclusion: Option<String>,
}

impl Gh<'_> {
    /// The body of the GitHub release of `tag`.
    fn published(&self, tag: &str) -> Result<String, Failed> {
        let tag = utf8_percent_encode(tag, PART);
        let path = format!("repos/{}/releases/tags/{tag}", self.repo);
        Ok(self.api::<Published>(&path)?.body.unwrap_or_default())
    }

    fn main(&self) -> Result<String, Failed> {
        let path = format!("repos/{}/git/ref/heads/{}", self.repo, super::MAIN);
        Ok(self.api::<GitRef>(&path)?.object.sha)
    }

    /// The newest pull requests from `branch`, open or not.
    fn pulls(&self, branch: &str) -> Result<Vec<Pull>, Failed> {
        let owner = self
            .repo
            .split_once('/')
            .map_or(self.repo, |(owner, _)| owner);
        let head = utf8_percent_encode(branch, PART);
        let path = format!(
            "repos/{}/pulls?head={owner}:{head}&state=all&per_page=10",
            self.repo
        );
        self.api(&path)
    }

    /// The newest check run named `name` on `sha`.
    fn check_run(&self, sha: &str, name: &str) -> Result<Option<CheckRun>, Failed> {
        let encoded = utf8_percent_encode(name, PART);
        let path = format!(
            "repos/{}/commits/{sha}/check-runs?check_name={encoded}&per_page=100",
            self.repo
        );
        let runs: CheckRuns = self.api(&path)?;
        Ok(runs
            .check_runs
            .into_iter()
            .filter(|run| run.name == name)
            .max_by_key(|run| run.id))
    }

    /// The newest push run of `workflow` for `sha`.
    fn push_run(&self, workflow: &str, sha: &str) -> Result<Option<Run>, Failed> {
        let workflow = utf8_percent_encode(workflow, PART);
        let path = format!(
            "repos/{}/actions/workflows/{workflow}/runs?event=push&head_sha={sha}&per_page=10",
            self.repo
        );
        let runs: Runs = self.api(&path)?;
        Ok(runs.workflow_runs.into_iter().max_by_key(|run| run.id))
    }
}

#[derive(Deserialize, Serialize)]
struct App {
    spec: Spec,
    status: Option<Status>,
}

#[derive(Deserialize, Serialize)]
struct Spec {
    source: Option<Source>,
    #[serde(default)]
    sources: Vec<Source>,
}

impl Spec {
    fn chart(&self) -> Option<&str> {
        chart(self.source.as_ref(), &self.sources)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Source {
    chart: Option<String>,
    target_revision: Option<String>,
}

/// The version of the chart a source names: the first with a `chart`.
fn chart<'a>(source: Option<&'a Source>, sources: &'a [Source]) -> Option<&'a str> {
    source
        .into_iter()
        .chain(sources)
        .find(|s| s.chart.as_deref().is_some_and(|c| !c.is_empty()))?
        .target_revision
        .as_deref()
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    sync: Option<Sync>,
    health: Option<Health>,
    operation_state: Option<OperationState>,
}

#[derive(Deserialize, Serialize)]
struct Sync {
    status: String,
    revision: Option<String>,
    #[serde(default)]
    revisions: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Health {
    status: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct OperationState {
    phase: String,
    operation: Option<Operation>,
    sync_result: Option<Sources>,
}

impl OperationState {
    /// The chart version the operation runs on: its own sources, else its result's.
    fn chart(&self) -> Option<&str> {
        let own = self.operation.as_ref().and_then(|o| o.sync.as_ref());
        own.and_then(Sources::chart)
            .or_else(|| self.sync_result.as_ref().and_then(Sources::chart))
    }
}

#[derive(Deserialize, Serialize)]
struct Operation {
    sync: Option<Sources>,
}

#[derive(Deserialize, Serialize)]
struct Sources {
    source: Option<Source>,
    #[serde(default)]
    sources: Vec<Source>,
}

impl Sources {
    fn chart(&self) -> Option<&str> {
        chart(self.source.as_ref(), &self.sources)
    }
}

impl App {
    fn sync(&self) -> Option<&Sync> {
        self.status.as_ref()?.sync.as_ref()
    }

    fn operation(&self) -> Option<&OperationState> {
        self.status.as_ref()?.operation_state.as_ref()
    }

    fn synced_at(&self, commit: &str) -> bool {
        self.sync().is_some_and(|sync| {
            sync.status == "Synced"
                && (sync.revision.as_deref() == Some(commit)
                    || sync.revisions.iter().any(|r| r == commit))
        })
    }

    fn healthy(&self) -> bool {
        let health = self.status.as_ref().and_then(|s| s.health.as_ref());
        health.is_some_and(|h| h.status == "Healthy")
    }

    /// Its last operation succeeded on `chart`.
    fn ran(&self, chart: &str) -> bool {
        self.operation()
            .is_some_and(|op| op.phase == "Succeeded" && op.chart() == Some(chart))
    }

    /// The chart an operation still running is stuck on while the spec names `chart`.
    fn stuck(&self, chart: &str) -> Option<&str> {
        let op = self.operation()?;
        let on = op.chart()?;
        (self.spec.chart() == Some(chart) && op.phase == "Running" && on != chart).then_some(on)
    }

    /// What it shows, for a notice.
    fn saw(&self, name: &str) -> String {
        let sync = self.sync();
        let revisions = sync.map_or_else(Vec::new, |s| {
            s.revision.iter().chain(&s.revisions).cloned().collect()
        });
        let health = self.status.as_ref().and_then(|s| s.health.as_ref());
        let op = self.operation();
        format!(
            "{name} is {} at {}, {}; its last operation {} on chart {}; the spec names chart {}",
            sync.map_or("unsynced", |s| s.status.as_str()),
            if revisions.is_empty() {
                "no revision".to_owned()
            } else {
                revisions.join(" and ")
            },
            health.map_or("no health", |h| h.status.as_str()),
            op.map_or("none", |o| o.phase.as_str()),
            op.and_then(OperationState::chart).unwrap_or("none"),
            self.spec.chart().unwrap_or("none"),
        )
    }
}

#[derive(Deserialize, Serialize)]
struct Tree {
    #[serde(default)]
    nodes: Vec<Node>,
}

#[derive(Deserialize, Serialize)]
struct Node {
    kind: String,
    name: String,
    #[serde(default)]
    images: Vec<String>,
}

impl Tree {
    /// What runs other than `digest`, in the first pod that does; none when every pod, and
    /// at least one, runs only it.
    fn unpinned(&self, app: &str, digest: &str) -> Option<String> {
        let pinned = format!("@{digest}");
        let mut pods = self.nodes.iter().filter(|n| n.kind == "Pod").peekable();
        if pods.peek().is_none() {
            return Some(format!("{app}'s resource tree has no pods"));
        }
        pods.find_map(
            |pod| match pod.images.iter().find(|i| !i.ends_with(&pinned)) {
                Some(image) => Some(format!("pod {} runs {image}, not {digest}", pod.name)),
                None if pod.images.is_empty() => Some(format!("pod {} lists no images", pod.name)),
                None => None,
            },
        )
    }
}

/// Argo CD's REST API, with the bearer token and any headers the settings name.
struct Argo {
    http: reqwest::Client,
    base: String,
}

impl Argo {
    fn new(s: &Settings) -> Result<Self, Problem> {
        let mut headers = HeaderMap::new();
        let file = |path: &Path, why: &dyn fmt::Display| {
            Problem::File(format!("{}: {why}", path.display()))
        };
        let token = secret(&s.argo_token_file)?;
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", token.trim()))
            .map_err(|e| file(&s.argo_token_file, &e))?;
        bearer.set_sensitive(true);
        headers.insert(AUTHORIZATION, bearer);
        for path in &s.argo_header_files {
            let text = secret(path)?;
            let (name, value) = text
                .trim()
                .split_once(':')
                .ok_or_else(|| file(path, &"not Name: value"))?;
            let name =
                HeaderName::from_bytes(name.trim().as_bytes()).map_err(|e| file(path, &e))?;
            let mut value = HeaderValue::from_str(value.trim()).map_err(|e| file(path, &e))?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        // The token and headers go to `argo_url` alone: a redirect is an answer, not followed.
        let http = reqwest::Client::builder()
            .user_agent(concat!("cm/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Problem::Argo(e.to_string()))?;
        Ok(Self {
            http,
            base: s.argo_url.trim_end_matches('/').to_owned(),
        })
    }

    fn path(app: &str, rest: &str) -> String {
        format!(
            "/api/v1/applications/{}{rest}",
            utf8_percent_encode(app, PART)
        )
    }

    async fn send(&self, request: reqwest::RequestBuilder, path: &str) -> Result<Vec<u8>, Problem> {
        let failed = |e: reqwest::Error| Problem::Argo(format!("{path}: {}", e.without_url()));
        let response = request.send().await.map_err(failed)?;
        let status = response.status();
        let body = response.bytes().await.map_err(failed)?;
        if !status.is_success() {
            return Err(Problem::Argo(format!(
                "{path} answered HTTP {}",
                status.as_u16()
            )));
        }
        Ok(body.to_vec())
    }

    async fn get<T: DeserializeOwned + Serialize>(&self, path: &str) -> Result<T, Problem> {
        let body = self
            .send(self.http.get(format!("{}{path}", self.base)), path)
            .await?;
        crate::strict::subset(&body)
            .map_err(|e| Problem::Argo(format!("{path} answered what does not read: {e}")))
    }

    async fn app(&self, app: &str) -> Result<App, Problem> {
        self.get(&Self::path(app, "")).await
    }

    async fn tree(&self, app: &str) -> Result<Tree, Problem> {
        self.get(&Self::path(app, "/resource-tree")).await
    }

    async fn refresh(&self, app: &str) -> Result<(), Problem> {
        let path = Self::path(app, "?refresh=normal");
        let url = format!("{}{path}", self.base);
        self.send(self.http.get(url), &path).await.map(drop)
    }

    async fn terminate(&self, app: &str) -> Result<(), Problem> {
        let path = Self::path(app, "/operation");
        let url = format!("{}{path}", self.base);
        self.send(self.http.delete(url), &path).await.map(drop)
    }
}

/// What the loop keeps between passes besides `deploy.json`: the turn in flight, for the
/// release's core tag.
#[derive(Default)]
pub(super) struct Deployer {
    turn: Option<(String, JoinHandle<Heard>)>,
}

impl Deployer {
    /// One pass of the deploy of `released`, the newest release's core and chart tags: reads,
    /// at most one write, and a line in the log saying where it stopped. An ended deploy is
    /// logged once and posted to the webhook until it takes it.
    pub(super) async fn pass(
        &mut self,
        epoch: &Id,
        release: &super::Settings,
        s: &Settings,
        dir: &Path,
        released: Option<&[String; 2]>,
    ) {
        let repo = &release.repository;
        let mut store = match Store::open(epoch) {
            Ok(store) => store,
            Err(problem) => {
                tracing::info!("cm run: deploy: {repo}: {problem}");
                return;
            }
        };
        match self.step(release, s, dir, &mut store, released).await {
            Ok(Some(Step::Ended) | None) => {}
            Ok(Some(step)) => tracing::info!("cm run: deploy: {repo}: {step}"),
            Err(problem) => tracing::info!("cm run: deploy: {repo}: {problem}"),
        }
        tell(release, &mut store).await;
    }

    async fn step(
        &mut self,
        release: &super::Settings,
        s: &Settings,
        dir: &Path,
        store: &mut Store,
        released: Option<&[String; 2]>,
    ) -> Result<Option<Step>, Problem> {
        let gh = Gh {
            dir,
            repo: &s.repository,
        };
        let Some(mut flight) = store.kept.flight.clone() else {
            let Some([core, chart]) = released else {
                return Ok(None);
            };
            if store.kept.ended.iter().any(|e| e.tag == *core) {
                return Ok(None);
            }
            let source = Gh {
                dir,
                repo: &release.repository,
            };
            return start(release, s, &source, &gh, store, core, chart).map(Some);
        };
        let tag = flight.core.clone();
        // Each stage either moves on, reading only, or stops the pass.
        loop {
            match flight.stage.clone() {
                Stage::Run {
                    action,
                    head,
                    base,
                    at,
                } => {
                    let runs = gh.runs(&s.workflow)?;
                    let wanted = (flight.branch.as_str(), action.as_str(), head.as_str());
                    let run = runs
                        .iter()
                        .filter(|run| titled(run) == Some(wanted))
                        .max_by_key(|run| run.id);
                    let Some(run) = run else {
                        if now().saturating_sub(at) < UNSEEN.as_secs() {
                            return Ok(Some(Step::Unlisted { action, head }));
                        }
                        let failure = Failure::Unseen { action, head };
                        return store.fail(release, &tag, failure).map(Some);
                    };
                    match run.ended() {
                        None => {
                            return Ok(Some(Step::Running {
                                action,
                                run: run.id,
                            }));
                        }
                        Some("success") => {}
                        Some(conclusion) => {
                            let failure = Failure::Ended {
                                action,
                                run: run.id,
                                conclusion: conclusion.to_owned(),
                            };
                            return store.fail(release, &tag, failure).map(Some);
                        }
                    }
                    flight.stage = match action {
                        Action::Open | Action::Update => Stage::Pull { base, since: now() },
                        Action::Merge => {
                            // The pull request merged at the head the merge was made with.
                            let pulls = gh.pulls(&flight.branch)?;
                            let merged =
                                pulls.iter().filter(|p| p.head.sha == head).find_map(|p| {
                                    Some((p.merge_commit_sha.clone()?, p.merged_at.as_deref()?))
                                });
                            let Some((merge, merged_at)) = merged else {
                                let failure = Failure::Unmerged {
                                    branch: flight.branch.clone(),
                                };
                                return store.fail(release, &tag, failure).map(Some);
                            };
                            Stage::Live(Live {
                                merge,
                                since: merged_since(&s.repository, merged_at),
                                refreshed: false,
                                stuck: None,
                                terminated: false,
                                sent: None,
                            })
                        }
                    };
                    store.keep(flight.clone())?;
                }
                Stage::Pull { base, since } => {
                    let pulls = gh.pulls(&flight.branch)?;
                    let open = pulls
                        .iter()
                        .filter(|p| p.state == "open")
                        .max_by_key(|p| p.number);
                    let Some(pull) = open else {
                        let failure = Failure::NoPull {
                            branch: flight.branch.clone(),
                        };
                        return store.fail(release, &tag, failure).map(Some);
                    };
                    let head = pull.head.sha.clone();
                    let main = gh.main()?;
                    if main != base {
                        return dispatch(
                            release,
                            s,
                            &gh,
                            store,
                            flight,
                            Action::Update,
                            head,
                            main,
                        )
                        .map(Some);
                    }
                    let render = gh.check_run(&head, &s.render_check)?;
                    match render.as_ref().and_then(|r| {
                        (r.status == "completed")
                            .then(|| r.conclusion.as_deref().unwrap_or("no conclusion"))
                    }) {
                        Some("success") => {
                            return dispatch(
                                release,
                                s,
                                &gh,
                                store,
                                flight,
                                Action::Merge,
                                head,
                                base,
                            )
                            .map(Some);
                        }
                        Some(conclusion) => {
                            let failure = Failure::Render {
                                head,
                                conclusion: conclusion.to_owned(),
                            };
                            return store.fail(release, &tag, failure).map(Some);
                        }
                        None if now().saturating_sub(since) >= DEADLINE.as_secs() => {
                            let failure = Failure::RenderLate { head };
                            return store.fail(release, &tag, failure).map(Some);
                        }
                        None => return Ok(Some(Step::Render { head })),
                    }
                }
                Stage::Live(live) => {
                    return self
                        .live(release, s, &gh, store, flight, live)
                        .await
                        .map(Some);
                }
            }
        }
    }

    /// The live check after the merge: steps 1 to 4 read again each pass until all hold, then
    /// the one turn.
    async fn live(
        &mut self,
        release: &super::Settings,
        s: &Settings,
        gh: &Gh<'_>,
        store: &mut Store,
        mut flight: Flight,
        mut live: Live,
    ) -> Result<Step, Problem> {
        let tag = flight.core.clone();
        if let Some(sent) = live.sent {
            let heard = match self.turn.take() {
                Some((turn, handle)) if turn == tag => {
                    if !handle.is_finished() {
                        self.turn = Some((turn, handle));
                        return Ok(Step::Answering {
                            seconds: now().saturating_sub(sent),
                        });
                    }
                    handle
                        .await
                        .unwrap_or_else(|e| Heard::NoAnswer(format!("the turn's task ended: {e}")))
                }
                _ => Heard::NoAnswer("the loop stopped while the turn was open".to_owned()),
            };
            if heard != Heard::Answered {
                let failure = Failure::Live {
                    check: Check::Turn,
                    saw: heard.to_string(),
                };
                return store.fail(release, &tag, failure);
            }
            let line = format!(
                "{}: deployed {tag} (chart {}, {}) at {}",
                release.repository, flight.chart_version, flight.digest, live.merge
            );
            return store.end(release, &tag, line);
        }
        let waited = now().saturating_sub(live.since);
        let left = DEADLINE.saturating_sub(Duration::from_secs(waited));
        let late = left.is_zero();
        let unmet = |store: &mut Store, check, saw| {
            if late {
                store.fail(release, &tag, Failure::Live { check, saw })
            } else {
                Ok(Step::Waiting { check, saw })
            }
        };
        match Self::steps(s, gh, store, &mut flight, &mut live, waited, late).await {
            Ok(()) => {}
            Err(Unheld::Unmet { check, saw }) => return unmet(store, check, saw),
            Err(Unheld::Failed { check, saw }) => {
                return store.fail(release, &tag, Failure::Live { check, saw });
            }
            Err(Unheld::Wrote(step)) => return Ok(step),
            Err(Unheld::State(problem)) => return Err(problem),
        }

        // Steps 1 to 4 hold: the one turn, held no longer than the minutes left.
        let key = if late {
            Err(format!(
                "not sent: the {} minutes from the merge ran out before steps 1 to 4 held",
                DEADLINE.as_secs() / 60
            ))
        } else {
            key(&s.check_secret_file).map_err(|problem| problem.to_string())
        };
        let key = match key {
            Ok(key) => key,
            Err(saw) => return unmet(store, Check::Turn, saw),
        };
        let sent = now();
        live.sent = Some(sent);
        flight.stage = Stage::Live(live);
        store.keep(flight)?;
        let handle = tokio::spawn(turn::ask(
            s.check_url.clone(),
            key,
            s.check_text.clone(),
            sent,
            left.min(turn::LIMIT),
        ));
        self.turn = Some((tag, handle));
        Ok(Step::Sent)
    }

    /// Steps 1 to 4, read again each pass. Stops at the first that does not hold, with what it
    /// showed or why it could not be read, or at the pass's one write: the parent's refresh or
    /// the stuck operation's terminate, neither made once the minutes ran out.
    async fn steps(
        s: &Settings,
        gh: &Gh<'_>,
        store: &mut Store,
        flight: &mut Flight,
        live: &mut Live,
        waited: u64,
        late: bool,
    ) -> Result<(), Unheld> {
        let [parent_app, app_name] = &s.argo_apps;
        let argo = Argo::new(s).map_err(at(Check::Parent))?;

        let parent = argo.app(parent_app).await.map_err(at(Check::Parent))?;
        if !parent.synced_at(&live.merge) {
            if !late && !live.refreshed && waited >= REFRESH.as_secs() {
                live.refreshed = true;
                keep(store, flight, live)?;
                argo.refresh(parent_app)
                    .await
                    .map_err(|e| at(Check::Parent)(format!("the refresh failed: {e}")))?;
                return Err(Unheld::Wrote(Step::Refreshed(parent_app.clone())));
            }
            return Err(at(Check::Parent)(parent.saw(parent_app)));
        }

        let app = argo.app(app_name).await.map_err(at(Check::App))?;
        let stuck = app.stuck(&flight.chart_version).map(str::to_owned);
        let since = stuck.as_ref().map(|_| live.stuck.unwrap_or_else(now));
        if since != live.stuck {
            live.stuck = since;
            keep(store, flight, live)?;
        }
        if let (Some(chart), Some(since)) = (stuck, since)
            && !late
            && !live.terminated
            && now().saturating_sub(since) >= STUCK.as_secs()
        {
            live.terminated = true;
            keep(store, flight, live)?;
            argo.terminate(app_name)
                .await
                .map_err(|e| at(Check::App)(format!("the terminate failed: {e}")))?;
            return Err(Unheld::Wrote(Step::Terminated {
                app: app_name.clone(),
                chart,
            }));
        }
        if !(app.synced_at(&live.merge) && app.healthy() && app.ran(&flight.chart_version)) {
            return Err(at(Check::App)(app.saw(app_name)));
        }

        let tree = argo.tree(app_name).await.map_err(at(Check::Pods))?;
        if let Some(saw) = tree.unpinned(app_name, &flight.digest) {
            return Err(at(Check::Pods)(saw));
        }

        let probe = &s.probe_workflow;
        let run = gh
            .push_run(probe, &live.merge)
            .map_err(|e| at(Check::Probe)(format!("reading {probe}: {e}")))?;
        let Some(run) = run else {
            return Err(at(Check::Probe)(format!(
                "no push run of {probe} for {}",
                live.merge
            )));
        };
        match run.ended() {
            None => Err(at(Check::Probe)(format!(
                "the probe run {} is {}",
                run.id, run.status
            ))),
            Some("success") => Ok(()),
            Some(conclusion) => Err(Unheld::Failed {
                check: Check::Probe,
                saw: format!("the probe run {} ended {conclusion}", run.id),
            }),
        }
    }
}

/// Why steps 1 to 4 do not all hold this pass, or the write the pass made instead.
enum Unheld {
    /// A step does not hold yet, or could not be read: waited for until the minutes run out.
    Unmet {
        check: Check,
        saw: String,
    },
    /// A step that ended without holding.
    Failed {
        check: Check,
        saw: String,
    },
    Wrote(Step),
    State(Problem),
}

/// A step not holding, with what it showed or why it could not be read.
fn at<E: fmt::Display>(check: Check) -> impl FnOnce(E) -> Unheld {
    move |saw| Unheld::Unmet {
        check,
        saw: saw.to_string(),
    }
}

/// Keeps the live check as it stands, before a write.
fn keep(store: &mut Store, flight: &mut Flight, live: &Live) -> Result<(), Unheld> {
    flight.stage = Stage::Live(live.clone());
    store.keep(flight.clone()).map_err(Unheld::State)
}

/// Starts the deploy of the release `core` and `chart`: reads the image's digest, then
/// dispatches `open` at `main`'s head.
fn start(
    release: &super::Settings,
    s: &Settings,
    source: &Gh,
    gh: &Gh,
    store: &mut Store,
    core: &str,
    chart: &str,
) -> Result<Step, Problem> {
    let pins = Pins {
        core: core.strip_prefix(&release.tag_prefix).unwrap_or(core),
        chart: chart
            .strip_prefix(&release.chart_tag_prefix)
            .unwrap_or(chart),
        digest: "",
    };
    let image = pins.fill(&s.image);
    let Some(digest) = digest(&source.published(core)?, &image) else {
        let failure = Failure::NoDigest {
            tag: core.to_owned(),
            image,
        };
        return store.fail(release, core, failure);
    };
    let pins = Pins {
        digest: &digest,
        ..pins
    };
    let head = gh.main()?;
    let flight = Flight {
        core: core.to_owned(),
        chart_version: pins.chart.to_owned(),
        digest: digest.clone(),
        branch: pins.fill(&s.branch),
        lines: s.lines.iter().map(|line| pins.fill(line)).collect(),
        stage: Stage::Run {
            action: Action::Open,
            head: head.clone(),
            base: head.clone(),
            at: now(),
        },
    };
    dispatch(
        release,
        s,
        gh,
        store,
        flight,
        Action::Open,
        head.clone(),
        head,
    )
}

/// Dispatches `action` with `head` as `expected_head`, unless a run for the branch is queued or
/// running. The write is kept before it is made; one not made is taken back.
#[allow(clippy::too_many_arguments)]
fn dispatch(
    release: &super::Settings,
    s: &Settings,
    gh: &Gh,
    store: &mut Store,
    mut flight: Flight,
    action: Action,
    head: String,
    base: String,
) -> Result<Step, Problem> {
    let runs = gh.runs(&s.workflow)?;
    // A run already made for this dispatch, else any run queued or running for the branch, is
    // followed instead: its stage is kept, and the next pass reads it.
    let wanted = (flight.branch.as_str(), action.as_str(), head.as_str());
    let made = runs
        .iter()
        .filter(|run| titled(run) == Some(wanted))
        .max_by_key(|run| run.id);
    if let Some(run) = made.or_else(|| in_flight(&runs, &flight.branch)) {
        let step = match run.ended() {
            None => Step::InFlight {
                run: run.id,
                branch: flight.branch.clone(),
            },
            Some(_) => Step::Made {
                action,
                run: run.id,
            },
        };
        let named = titled(run).and_then(|(_, word, at)| Some((Action::named(word)?, at)));
        // A run whose name gives no action is waited for, and nothing kept.
        if let Some((action, at)) = named {
            let base = if action == Action::Open {
                at.to_owned()
            } else {
                base
            };
            flight.stage = Stage::Run {
                action,
                head: at.to_owned(),
                base,
                at: now(),
            };
            store.keep(flight)?;
        }
        return Ok(step);
    }
    let before = store.kept.flight.clone();
    flight.stage = Stage::Run {
        action,
        head: head.clone(),
        base,
        at: now(),
    };
    let (tag, branch) = (flight.core.clone(), flight.branch.clone());
    let lines = serde_json::Value::from(flight.lines.clone()).to_string();
    store.keep(flight)?;
    let inputs = [
        ("action", action.as_str()),
        ("file", s.file.as_str()),
        ("branch", branch.as_str()),
        ("lines", lines.as_str()),
        ("expected_head", head.as_str()),
        ("rollback", "false"),
    ];
    let Err(failed) = gh.dispatch(&s.workflow, &inputs) else {
        return Ok(Step::Dispatched {
            action,
            branch,
            head,
        });
    };
    match Answer::of(&failed) {
        Answer::Unclear => Err(Problem::Unanswered { action, failed }),
        Answer::Unmade => {
            store.kept.flight = before;
            store.save()?;
            Err(failed.into())
        }
        Answer::Refused => {
            let why = failed.to_string();
            store.fail(release, &tag, Failure::Rejected { action, why })
        }
    }
}

/// Posts each ended deploy's line the webhook has not taken yet; one it refuses is tried again
/// next pass.
async fn tell(release: &super::Settings, store: &mut Store) {
    let repo = &release.repository;
    let mut changed = false;
    for ended in &mut store.kept.ended {
        let Some(line) = &ended.untold else {
            continue;
        };
        if let Some(file) = &release.webhook_file
            && let Err(why) = post(file, line).await
        {
            tracing::info!(
                "cm run: deploy: {repo}: the webhook was not told, trying again next pass: {why}"
            );
            continue;
        }
        ended.untold = None;
        changed = true;
    }
    if changed && let Err(problem) = store.save() {
        tracing::info!("cm run: deploy: {repo}: {problem}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_digest_is_the_one_for_the_whole_image_tag() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let body = format!(
            "## Changes\n- ghcr.io/example-org/example-app:v0.123.0@sha256:{}\n\n\
             ## Container images\n\n\
             - `ghcr.io/example-org/example-app:v0.123.0-debug@sha256:{a}`\n\
             - `ghcr.io/example-org/example-app:v0.123.0@sha256:{b}`\n\n## Charts\n",
            "c".repeat(64)
        );
        let image = "ghcr.io/example-org/example-app:v0.123.0";
        assert_eq!(digest(&body, image), Some(format!("sha256:{b}")));
        let table = format!(
            "### Container images\n| image | digest |\n|---|---|\n\
             | ghcr.io/example-org/example-app:v0.123.0 | sha256:{a} |\n"
        );
        assert_eq!(digest(&table, image), Some(format!("sha256:{a}")));
        assert_eq!(
            digest(&body, "ghcr.io/example-org/example-app:v0.123"),
            None
        );
        assert_eq!(digest("## Container images\n", image), None);
    }

    #[test]
    fn templates_fill_core_chart_and_digest() {
        let pins = Pins {
            core: "0.123.0",
            chart: "1.4.1",
            digest: "sha256:ab",
        };
        assert_eq!(
            pins.fill("app: {core} chart: {chart} image: {digest}"),
            "app: 0.123.0 chart: 1.4.1 image: sha256:ab"
        );
    }

    #[test]
    fn a_run_name_gives_branch_action_and_head() {
        let run = |title: &str, status: &str| Run {
            id: 1,
            display_title: title.to_owned(),
            status: status.to_owned(),
            conclusion: None,
            run_attempt: 1,
        };
        let open = run("deploy pins/a open abc", "queued");
        assert_eq!(titled(&open), Some(("pins/a", "open", "abc")));
        assert_eq!(titled(&run("deploy pins/a open", "queued")), None);
        assert_eq!(titled(&run("Deploy pins/a open abc", "queued")), None);
        let runs = [
            run("deploy pins/b merge abc", "in_progress"),
            run("deploy pins/a open abc", "completed"),
        ];
        assert!(in_flight(&runs, "pins/a").is_none());
        assert!(in_flight(&runs, "pins/b").is_some());
    }
}
