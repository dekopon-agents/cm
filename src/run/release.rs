//! The loop's release of one repository: once `every` cards cm shipped have merged into its
//! `main` since the newest release, it cuts the next one through the repository's dispatch
//! workflow, a preview and then a publish. Nobody chooses when, which version or whether.
//!
//! Each pass reads where the release stands back from the forge: the workflow's runs, whose
//! run-name carries the version, the source SHA and `preview` or `publish`, the tags, and the
//! runs for the tags. It makes at most one write, a dispatch or a re-run, and returns; waits
//! are passes. The loop's own memory only keeps it from repeating a write the forge has not
//! shown yet, and from reading a finished release again.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::{Deserialize, Serialize};

use super::forge::{self, Failed};
use crate::id::Id;
use crate::spawn::Class;

const MAIN: &str = "main";
/// What a tag, a prefix or a workflow's name cannot hold as is in a path or a query.
const PART: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'+')
    .add(b'?');
const ARTIFACT: &str = "release-preview";
/// A failed listed job is re-run at most this many times: a third attempt that fails ends it.
const RERUNS: u32 = 2;
/// The newest dispatches of the workflow, where any release in flight is.
const RUNS: &str = "50";
/// Pages of `main`'s history, 100 commits each, searched for the newest release's source.
const PAGES: usize = 10;
const MERGES: &str = "query ReleaseMerges($owner: String!, $name: String!, $tag: GitObjectID!, \
$cursor: String) { repository(owner: $owner, name: $name) { tag: object(oid: $tag) { ... on Commit { \
parents(first: 1) { nodes { oid } } } } main: ref(qualifiedName: \"refs/heads/main\") { target { \
... on Commit { history(first: 100, after: $cursor) { pageInfo { hasNextPage endCursor } nodes { \
oid parents(first: 1) { nodes { oid } } associatedPullRequests(first: 10) { nodes { number \
headRefName baseRefName mergeCommit { oid } } } } } } } } } }";

/// The `[release]` table of the runner settings. No table, no releases.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    /// `owner/name` on the forge.
    repository: String,
    /// The card merges that cut a release.
    every: NonZeroU32,
    /// The dispatch workflow's file name or id.
    workflow: String,
    /// The core tag is this followed by `X.Y.Z`.
    tag_prefix: String,
    chart_tag_prefix: String,
    /// Names of jobs in the runs for the new tags that must all succeed.
    jobs: Vec<String>,
    /// The head branch of a pull request that counts starts with this.
    card_prefix: String,
    /// A file holding a Slack incoming webhook's address.
    webhook_file: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        });
        let version = Self {
            major: parts.next()??,
            minor: parts.next()??,
            patch: parts.next()??,
        };
        parts.next().is_none().then_some(version)
    }

    /// `X.Y.Z`, with or without `prefix`.
    fn loose(text: &str, prefix: &str) -> Option<Self> {
        Self::parse(text).or_else(|| Self::parse(text.strip_prefix(prefix)?))
    }

    fn next_minor(self) -> Self {
        Self {
            minor: self.minor + 1,
            patch: 0,
            ..self
        }
    }

    fn next_patch(self) -> Self {
        Self {
            patch: self.patch + 1,
            ..self
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Deserialize, Serialize)]
struct GitRef {
    #[serde(rename = "ref")]
    name: String,
    object: Object,
}

#[derive(Deserialize, Serialize)]
struct Object {
    sha: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize, Serialize)]
struct Annotated {
    object: Object,
}

struct Tag {
    name: String,
    object: Object,
}

#[derive(Deserialize, Serialize)]
struct Runs {
    workflow_runs: Vec<Run>,
}

/// An Actions run as the forge lists it.
#[derive(Deserialize, Serialize)]
struct Run {
    id: u64,
    display_title: String,
    status: String,
    conclusion: Option<String>,
    run_attempt: u32,
}

impl Run {
    /// How it ended, once it has.
    fn ended(&self) -> Option<&str> {
        (self.status == "completed").then(|| self.conclusion.as_deref().unwrap_or("no conclusion"))
    }
}

#[derive(Deserialize, Serialize)]
struct Jobs {
    jobs: Vec<Job>,
}

#[derive(Deserialize, Serialize)]
struct Job {
    name: String,
    conclusion: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Preview,
    Publish,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Preview => "preview",
            Self::Publish => "publish",
        })
    }
}

/// A run of the workflow, as its run-name tells it: the words `preview` or `publish`, the
/// first `X.Y.Z` (with or without the core tag prefix) and a 40-character SHA, the source.
struct Named<'a> {
    run: &'a Run,
    kind: Kind,
    version: Version,
    source: &'a str,
}

impl<'a> Named<'a> {
    fn read(run: &'a Run, prefix: &str) -> Option<Self> {
        let mut words = run
            .display_title
            .split(|c: char| c.is_whitespace() || ",;:()[]".contains(c))
            .filter(|word| !word.is_empty());
        let kind = words.clone().find_map(|word| {
            if word.eq_ignore_ascii_case("preview") {
                Some(Kind::Preview)
            } else if word.eq_ignore_ascii_case("publish") {
                Some(Kind::Publish)
            } else {
                None
            }
        })?;
        let version = words
            .clone()
            .find_map(|word| Version::loose(word, prefix))?;
        let source = words.find(|word| {
            word.len() == 40 && word.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })?;
        Some(Self {
            run,
            kind,
            version,
            source,
        })
    }

    fn of(&self, version: Version, source: &str) -> bool {
        self.version == version && self.source == source
    }
}

/// One try at a version from one source: its newest preview run, and its newest publish run.
struct Attempt<'a> {
    version: Version,
    source: &'a str,
    preview: &'a Run,
    publish: Option<&'a Run>,
}

impl<'a> Attempt<'a> {
    /// The try with the newest run among those for `versions` that have a preview.
    fn latest(named: &[Named<'a>], versions: [Version; 2]) -> Option<Self> {
        let previewed = |n: &Named| {
            versions.contains(&n.version)
                && named
                    .iter()
                    .any(|p| p.kind == Kind::Preview && p.of(n.version, n.source))
        };
        let newest = named
            .iter()
            .filter(|n| previewed(n))
            .max_by_key(|n| n.run.id)?;
        let (version, source) = (newest.version, newest.source);
        let last = |kind| {
            named
                .iter()
                .filter(|n| n.kind == kind && n.of(version, source))
                .max_by_key(|n| n.run.id)
                .map(|n| n.run)
        };
        Some(Self {
            version,
            source,
            preview: last(Kind::Preview)?,
            publish: last(Kind::Publish),
        })
    }
}

/// What the preview run uploaded as `release-preview`: one JSON file.
#[derive(Deserialize, Serialize, Clone)]
struct Preview {
    version: String,
    chart_version: String,
    source: String,
    commit: String,
}

/// A write made that the forge has not listed yet.
#[derive(Clone)]
struct Pending {
    kind: Kind,
    version: Version,
    source: String,
    /// What the dispatch answered, when it failed.
    answered: Option<String>,
}

#[derive(Clone)]
enum Failure {
    Refused {
        kind: Kind,
        run: u64,
        conclusion: String,
    },
    /// The preview's artifact names another version or source than its run.
    Uploaded {
        run: u64,
        version: String,
        source: String,
    },
    /// The preview's artifact names a chart version that is no `X.Y.Z`.
    Chart {
        run: u64,
        chart_version: String,
    },
    /// The publish run succeeded and the tag is not there.
    Untagged {
        run: u64,
        tag: String,
    },
    /// The tag comes to another commit than the preview's.
    Elsewhere {
        tag: String,
        commit: String,
        preview: String,
    },
    TagsExist(Vec<String>),
    Red {
        jobs: Vec<String>,
        run: u64,
        attempts: u32,
    },
    Missing(Vec<String>),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused {
                kind,
                run,
                conclusion,
            } => write!(f, "the {kind} run {run} ended {conclusion}"),
            Self::Uploaded {
                run,
                version,
                source,
            } => write!(
                f,
                "the preview run {run} uploaded version {version} from {source}, not the run's own"
            ),
            Self::Chart { run, chart_version } => write!(
                f,
                "the preview run {run} uploaded chart_version {chart_version:?}, not X.Y.Z"
            ),
            Self::Untagged { run, tag } => {
                write!(
                    f,
                    "the publish run {run} succeeded and {tag} does not exist"
                )
            }
            Self::Elsewhere {
                tag,
                commit,
                preview,
            } => write!(
                f,
                "{tag} is at {commit}, not the preview's commit {preview}"
            ),
            Self::TagsExist(tags) => write!(f, "{} already exist", tags.join(" and ")),
            Self::Red {
                jobs,
                run,
                attempts,
            } => write!(
                f,
                "{} still failed in run {run} after {attempts} attempts",
                jobs.join(", ")
            ),
            Self::Missing(jobs) => {
                write!(f, "no run for the tags had a job named {}", jobs.join(", "))
            }
        }
    }
}

#[derive(Clone)]
enum Outcome {
    /// The listed jobs passed. Other jobs that did not, and how each ended.
    Released {
        tags: [String; 2],
        unpassed: Vec<(String, String)>,
    },
    Failed(Failure),
}

/// A finished release to tell of once.
struct Report {
    version: Version,
    source: String,
    outcome: Outcome,
}

impl Report {
    fn line(&self, repo: &str) -> String {
        match &self.outcome {
            Outcome::Released { tags, unpassed } => {
                let mut line = format!(
                    "{repo}: released {} and {} from {}",
                    tags[0], tags[1], self.source
                );
                if !unpassed.is_empty() {
                    let jobs: Vec<String> = unpassed
                        .iter()
                        .map(|(name, conclusion)| format!("{name} {conclusion}"))
                        .collect();
                    line.push_str(&format!("; not passed, not required: {}", jobs.join(", ")));
                }
                line
            }
            Outcome::Failed(why) => format!(
                "{repo}: the release of {} from {} failed: {why}",
                self.version, self.source
            ),
        }
    }
}

/// Where the pass stopped.
enum Step {
    Counting {
        cards: usize,
        every: NonZeroU32,
        tag: String,
        source: String,
    },
    Blocked {
        version: Version,
        source: String,
    },
    Unlisted(Pending),
    Running {
        kind: Kind,
        version: Version,
        run: u64,
    },
    Dispatched {
        kind: Kind,
        version: Version,
        chart: Version,
        source: String,
    },
    NoTagRuns([String; 2]),
    Jobs(Vec<String>),
    Busy {
        run: u64,
        jobs: Vec<String>,
    },
    Rerunning {
        run: u64,
    },
    Reran {
        run: u64,
        attempt: u32,
        jobs: Vec<String>,
    },
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Counting {
                cards,
                every,
                tag,
                source,
            } => write!(
                f,
                "{cards} of {every} card merges since {tag} (source {source}); no release yet"
            ),
            Self::Blocked { version, source } => write!(
                f,
                "the release of {version} failed from {source}; nothing more until main moves past it"
            ),
            Self::Unlisted(pending) => {
                write!(
                    f,
                    "dispatched the {} of {} from {}, and its run is not listed yet",
                    pending.kind, pending.version, pending.source
                )?;
                match &pending.answered {
                    Some(why) => write!(
                        f,
                        "; the dispatch answered {why}, and the loop will not dispatch it again until it restarts"
                    ),
                    None => Ok(()),
                }
            }
            Self::Running { kind, version, run } => {
                write!(f, "waiting for the {kind} run {run} of {version}")
            }
            Self::Dispatched {
                kind,
                version,
                chart,
                source,
            } => write!(
                f,
                "dispatched the {kind} of {version} (chart {chart}) from {source}"
            ),
            Self::NoTagRuns(tags) => write!(f, "waiting for runs on {} and {}", tags[0], tags[1]),
            Self::Jobs(jobs) => write!(f, "waiting for {}", jobs.join(", ")),
            Self::Busy { run, jobs } => write!(
                f,
                "{} failed in run {run}; waiting for the run to finish before re-running it",
                jobs.join(", ")
            ),
            Self::Rerunning { run } => {
                write!(f, "re-ran run {run}; waiting for its new attempt to show")
            }
            Self::Reran { run, attempt, jobs } => write!(
                f,
                "re-ran the failed jobs of run {run} after attempt {attempt}: {}",
                jobs.join(", ")
            ),
        }
    }
}

enum Progress {
    Step(Step),
    Done(Outcome),
}

/// Why a pass could not tell where the release stands.
enum Problem {
    Forge(Failed),
    NoTag(String),
    Repository(String),
    Unreached(String),
    Artifact { run: u64, why: String },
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
            Self::NoTag(prefix) => write!(f, "no tag {prefix}X.Y.Z to release after"),
            Self::Repository(repo) => write!(f, "repository {repo:?} is not owner/name"),
            Self::Unreached(commit) => write!(
                f,
                "neither the newest release's commit {commit} nor its parent is on main's \
                 first-parent line within {} commits",
                PAGES * 100
            ),
            Self::Artifact { run, why } => {
                write!(f, "the {ARTIFACT} artifact of run {run}: {why}")
            }
        }
    }
}

/// The merges into `main` since the newest release's source.
struct Merges {
    head: String,
    source: String,
    cards: usize,
}

#[derive(Deserialize, Serialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize, Serialize)]
struct MergesData {
    repository: MergesRepository,
}

#[derive(Deserialize, Serialize)]
struct MergesRepository {
    tag: Option<Parented>,
    main: Option<Target>,
}

#[derive(Deserialize, Serialize)]
struct Target {
    target: HistoryOwner,
}

#[derive(Deserialize, Serialize)]
struct HistoryOwner {
    history: History,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct History {
    page_info: PageInfo,
    nodes: Vec<Node>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Parented {
    parents: Nodes<Oid>,
}

impl Parented {
    fn first(&self) -> Option<&str> {
        self.parents.nodes.first().map(|p| p.oid.as_str())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    oid: String,
    parents: Nodes<Oid>,
    associated_pull_requests: Nodes<Pull>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
    number: u64,
    head_ref_name: String,
    base_ref_name: String,
    merge_commit: Option<Oid>,
}

#[derive(Deserialize, Serialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize, Serialize)]
struct Oid {
    oid: String,
}

/// Every call names the repository.
struct Gh<'a> {
    dir: &'a Path,
    repo: &'a str,
}

impl Gh<'_> {
    fn api<T: for<'de> Deserialize<'de> + Serialize>(&self, path: &str) -> Result<T, Failed> {
        let text = forge::call(self.dir, Class::Local, &["api", path])?;
        forge::read(&text, path)
    }

    fn pages<T: for<'de> Deserialize<'de> + Serialize>(
        &self,
        path: &str,
    ) -> Result<Vec<T>, Failed> {
        let text = forge::call(
            self.dir,
            Class::Local,
            &["api", path, "--paginate", "--slurp"],
        )?;
        let pages: Vec<Vec<T>> = forge::read(&text, path)?;
        Ok(pages.into_iter().flatten().collect())
    }

    /// The tags `<prefix>X.Y.Z`, by version.
    fn tags(&self, prefix: &str) -> Result<BTreeMap<Version, Tag>, Failed> {
        let encoded = utf8_percent_encode(prefix, PART);
        let path = format!("repos/{}/git/matching-refs/tags/{encoded}", self.repo);
        let refs: Vec<GitRef> = self.pages(&path)?;
        Ok(refs
            .into_iter()
            .filter_map(|r| {
                let name = r.name.strip_prefix("refs/tags/")?.to_owned();
                let version = Version::parse(name.strip_prefix(prefix)?)?;
                Some((
                    version,
                    Tag {
                        name,
                        object: r.object,
                    },
                ))
            })
            .collect())
    }

    /// The commit a tag's object comes to, through annotated tags.
    fn peel(&self, object: &Object) -> Result<String, Failed> {
        let mut sha = object.sha.clone();
        let mut kind = object.kind.clone();
        for _ in 0..4 {
            if kind != "tag" {
                break;
            }
            let path = format!("repos/{}/git/tags/{sha}", self.repo);
            let tag: Annotated = self.api(&path)?;
            (sha, kind) = (tag.object.sha, tag.object.kind);
        }
        match kind.as_str() {
            "commit" => Ok(sha),
            _ => Err(Failed::Other(format!(
                "a tag comes to the {kind} {sha}, not a commit"
            ))),
        }
    }

    fn runs(&self, workflow: &str) -> Result<Vec<Run>, Failed> {
        let workflow = utf8_percent_encode(workflow, PART);
        let path = format!(
            "repos/{}/actions/workflows/{workflow}/runs?event=workflow_dispatch&per_page={RUNS}",
            self.repo
        );
        Ok(self.api::<Runs>(&path)?.workflow_runs)
    }

    fn tag_runs(&self, tag: &str) -> Result<Vec<Run>, Failed> {
        let tag = utf8_percent_encode(tag, PART);
        let path = format!("repos/{}/actions/runs?branch={tag}&per_page=100", self.repo);
        Ok(self.api::<Runs>(&path)?.workflow_runs)
    }

    /// The jobs of the run's latest attempt.
    fn jobs(&self, run: u64) -> Result<Vec<Job>, Failed> {
        let path = format!("repos/{}/actions/runs/{run}/jobs?per_page=100", self.repo);
        let text = forge::call(
            self.dir,
            Class::Local,
            &["api", &path, "--paginate", "--slurp"],
        )?;
        let pages: Vec<Jobs> = forge::read(&text, &path)?;
        Ok(pages.into_iter().flat_map(|page| page.jobs).collect())
    }

    fn preview(&self, run: u64) -> Result<Preview, Problem> {
        let artifact = |why: String| Problem::Artifact { run, why };
        let dir = tempfile::tempdir().map_err(|e| artifact(e.to_string()))?;
        let to = dir
            .path()
            .to_str()
            .ok_or_else(|| artifact("the temporary directory is not UTF-8".to_owned()))?;
        let id = run.to_string();
        forge::call(
            self.dir,
            Class::Local,
            &[
                "run", "download", &id, "-R", self.repo, "-n", ARTIFACT, "-D", to,
            ],
        )?;
        let mut files = Vec::new();
        let mut dirs = vec![dir.path().to_owned()];
        while let Some(next) = dirs.pop() {
            for entry in fs::read_dir(&next).map_err(|e| artifact(e.to_string()))? {
                let path = entry.map_err(|e| artifact(e.to_string()))?.path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        let [file] = files.as_slice() else {
            return Err(artifact(format!(
                "it holds {} files, not one JSON file",
                files.len()
            )));
        };
        let text = fs::read_to_string(file).map_err(|e| artifact(e.to_string()))?;
        forge::read(&text, ARTIFACT).map_err(|e| artifact(e.to_string()))
    }

    /// Walks `main`'s first-parent line down from its head to the release's source, `tag` when
    /// the line has it and otherwise its parent, counting the pull requests merged on the way
    /// whose head branch starts with `prefix`.
    fn merges(&self, tag: &str, prefix: &str) -> Result<Merges, Problem> {
        let (owner, name) = self
            .repo
            .split_once('/')
            .ok_or_else(|| Problem::Repository(self.repo.to_owned()))?;
        let unreached = || Problem::Unreached(tag.to_owned());
        let page = |cursor: Option<&str>| -> Result<(Option<String>, History), Problem> {
            let query = format!("query={MERGES}");
            let vars = [
                format!("owner={owner}"),
                format!("name={name}"),
                format!("tag={tag}"),
            ];
            let mut args = vec!["api", "graphql", "-f", &query];
            for var in &vars {
                args.extend(["-f", var.as_str()]);
            }
            let after = cursor.map(|c| format!("cursor={c}"));
            if let Some(after) = &after {
                args.extend(["-f", after.as_str()]);
            }
            let text = forge::call(self.dir, Class::Local, &args)?;
            let data: Data<MergesData> = forge::read(&text, "the merges into main")?;
            let repository = data.data.repository;
            let parent = repository
                .tag
                .as_ref()
                .and_then(Parented::first)
                .map(str::to_owned);
            let main = repository.main.ok_or_else(|| {
                Problem::Forge(Failed::Other(format!("{} has no {MAIN}", self.repo)))
            })?;
            Ok((parent, main.target.history))
        };
        let (parent, mut history) = page(None)?;
        let head = history.nodes.first().ok_or_else(unreached)?.oid.clone();
        let mut known: BTreeMap<String, Node> = BTreeMap::new();
        let mut pages = 1;
        let mut cards = BTreeSet::new();
        let mut at = head.clone();
        loop {
            known.extend(history.nodes.drain(..).map(|n| (n.oid.clone(), n)));
            while at != tag && parent.as_deref() != Some(at.as_str()) {
                let Some(node) = known.get(&at) else {
                    break;
                };
                cards.extend(
                    node.associated_pull_requests
                        .nodes
                        .iter()
                        .filter(|pull| {
                            pull.merge_commit
                                .as_ref()
                                .is_some_and(|m| m.oid == node.oid)
                                && pull.base_ref_name == MAIN
                                && pull.head_ref_name.starts_with(prefix)
                        })
                        .map(|pull| pull.number),
                );
                at = node
                    .parents
                    .nodes
                    .first()
                    .ok_or_else(unreached)?
                    .oid
                    .clone();
            }
            if at == tag || parent.as_deref() == Some(at.as_str()) {
                return Ok(Merges {
                    head,
                    source: at,
                    cards: cards.len(),
                });
            }
            let cursor = match &history.page_info {
                PageInfo {
                    has_next_page: true,
                    end_cursor: Some(cursor),
                } if pages < PAGES => cursor.clone(),
                _ => return Err(unreached()),
            };
            (_, history) = page(Some(&cursor))?;
            pages += 1;
        }
    }

    fn dispatch(&self, workflow: &str, inputs: [(&str, &str); 4]) -> Result<(), Failed> {
        let fields: Vec<String> = inputs.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut args = vec!["workflow", "run", workflow, "-R", self.repo, "--ref", MAIN];
        for field in &fields {
            args.extend(["-f", field.as_str()]);
        }
        forge::call(self.dir, Class::Network, &args).map(drop)
    }

    fn rerun(&self, run: u64) -> Result<(), Failed> {
        let id = run.to_string();
        forge::call(
            self.dir,
            Class::Network,
            &["run", "rerun", &id, "-R", self.repo, "--failed"],
        )
        .map(drop)
    }
}

/// What the loop keeps between passes: writes the forge has not shown yet, the artifacts read
/// and the releases already finished.
#[derive(Default)]
pub(super) struct Releaser {
    pending: Option<Pending>,
    reran: BTreeSet<(u64, u32)>,
    previews: BTreeMap<u64, Preview>,
    finished: BTreeMap<(Version, String), Outcome>,
}

impl Releaser {
    /// One pass of the release: reads, at most one write, and a line in the log saying where it
    /// stopped. A finished release is told of once, to the log and the webhook.
    pub(super) async fn pass(&mut self, epoch: &Id, settings: &Settings, dir: &Path) {
        let gh = Gh {
            dir,
            repo: &settings.repository,
        };
        let mut report = None;
        let step = self.step(settings, &gh, &mut report);
        if let Some(report) = report {
            tell(epoch, settings, &report).await;
        }
        let repo = &settings.repository;
        match step {
            Ok(step) => tracing::info!("cm run: release: {repo}: {step}"),
            Err(problem) => tracing::info!("cm run: release: {repo}: {problem}"),
        }
    }

    fn step(
        &mut self,
        s: &Settings,
        gh: &Gh,
        report: &mut Option<Report>,
    ) -> Result<Step, Problem> {
        let core = gh.tags(&s.tag_prefix)?;
        let chart = gh.tags(&s.chart_tag_prefix)?;
        let Some((&newest, newest_tag)) = core.last_key_value() else {
            return Err(Problem::NoTag(s.tag_prefix.clone()));
        };
        let Some((&charted, _)) = chart.last_key_value() else {
            return Err(Problem::NoTag(s.chart_tag_prefix.clone()));
        };
        let runs = gh.runs(&s.workflow)?;
        let named: Vec<Named> = runs
            .iter()
            .filter_map(|run| Named::read(run, &s.tag_prefix))
            .collect();
        if let Some(pending) = &self.pending {
            let listed = named
                .iter()
                .any(|n| n.kind == pending.kind && n.of(pending.version, &pending.source));
            if !listed {
                return Ok(Step::Unlisted(pending.clone()));
            }
            self.pending = None;
        }
        let next = newest.next_minor();
        let mut failed = None;
        if let Some(attempt) = Attempt::latest(&named, [newest, next]) {
            let key = (attempt.version, attempt.source.to_owned());
            let outcome = match self.finished.get(&key) {
                Some(outcome) => outcome.clone(),
                None => match self.progress(s, gh, &attempt, &core, &chart)? {
                    Progress::Step(step) => return Ok(step),
                    Progress::Done(outcome) => {
                        self.finished.insert(key.clone(), outcome.clone());
                        *report = Some(Report {
                            version: key.0,
                            source: key.1.clone(),
                            outcome: outcome.clone(),
                        });
                        outcome
                    }
                },
            };
            if matches!(outcome, Outcome::Failed(_)) {
                failed = Some(key);
            }
        }
        let merges = gh.merges(&gh.peel(&newest_tag.object)?, &s.card_prefix)?;
        if let Some((version, source)) = failed
            && merges.head == source
        {
            return Ok(Step::Blocked { version, source });
        }
        if merges.cards < s.every.get() as usize {
            return Ok(Step::Counting {
                cards: merges.cards,
                every: s.every,
                tag: newest_tag.name.clone(),
                source: merges.source,
            });
        }
        let chart_next = charted.next_patch();
        let (version, chart_version) = (next.to_string(), chart_next.to_string());
        let inputs = [
            ("sha", merges.head.as_str()),
            ("version", &version),
            ("chart_version", &chart_version),
            ("publish_commit", ""),
        ];
        self.dispatch(gh, s, Kind::Preview, next, chart_next, inputs)
    }

    /// Records the write before making it, so a dispatch whose answer is lost is never made
    /// twice.
    fn dispatch(
        &mut self,
        gh: &Gh,
        s: &Settings,
        kind: Kind,
        version: Version,
        chart: Version,
        inputs: [(&str, &str); 4],
    ) -> Result<Step, Problem> {
        let source = inputs[0].1.to_owned();
        let pending = self.pending.insert(Pending {
            kind,
            version,
            source: source.clone(),
            answered: None,
        });
        if let Err(failed) = gh.dispatch(&s.workflow, inputs) {
            pending.answered = Some(failed.to_string());
            return Err(failed.into());
        }
        Ok(Step::Dispatched {
            kind,
            version,
            chart,
            source,
        })
    }

    fn progress(
        &mut self,
        s: &Settings,
        gh: &Gh,
        attempt: &Attempt,
        core: &BTreeMap<Version, Tag>,
        chart: &BTreeMap<Version, Tag>,
    ) -> Result<Progress, Problem> {
        let failed = |failure| Ok(Progress::Done(Outcome::Failed(failure)));
        let version = attempt.version;
        let preview = attempt.preview;
        match preview.ended() {
            None => {
                return Ok(Progress::Step(Step::Running {
                    kind: Kind::Preview,
                    version,
                    run: preview.id,
                }));
            }
            Some("success") => {}
            Some(conclusion) => {
                return failed(Failure::Refused {
                    kind: Kind::Preview,
                    run: preview.id,
                    conclusion: conclusion.to_owned(),
                });
            }
        }
        let read = match self.previews.entry(preview.id) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => entry.insert(gh.preview(preview.id)?).clone(),
        };
        if Version::loose(&read.version, &s.tag_prefix) != Some(version)
            || read.source != attempt.source
        {
            return failed(Failure::Uploaded {
                run: preview.id,
                version: read.version,
                source: read.source,
            });
        }
        let Some(chart_version) = Version::loose(&read.chart_version, &s.chart_tag_prefix) else {
            return failed(Failure::Chart {
                run: preview.id,
                chart_version: read.chart_version,
            });
        };
        let tags = [
            format!("{}{version}", s.tag_prefix),
            format!("{}{chart_version}", s.chart_tag_prefix),
        ];
        let wanted = [(core, version), (chart, chart_version)];
        let Some(publish) = attempt.publish else {
            let taken: Vec<String> = wanted
                .iter()
                .filter_map(|(tags, v)| tags.get(v).map(|tag| tag.name.clone()))
                .collect();
            if !taken.is_empty() {
                return failed(Failure::TagsExist(taken));
            }
            let (version_text, chart_text) = (version.to_string(), chart_version.to_string());
            let inputs = [
                ("sha", attempt.source),
                ("version", &version_text),
                ("chart_version", &chart_text),
                ("publish_commit", &read.commit),
            ];
            return self
                .dispatch(gh, s, Kind::Publish, version, chart_version, inputs)
                .map(Progress::Step);
        };
        match publish.ended() {
            None => {
                return Ok(Progress::Step(Step::Running {
                    kind: Kind::Publish,
                    version,
                    run: publish.id,
                }));
            }
            Some("success") => {}
            Some(conclusion) => {
                return failed(Failure::Refused {
                    kind: Kind::Publish,
                    run: publish.id,
                    conclusion: conclusion.to_owned(),
                });
            }
        }
        for ((found, v), name) in wanted.iter().zip(&tags) {
            let Some(tag) = found.get(v) else {
                return failed(Failure::Untagged {
                    run: publish.id,
                    tag: name.clone(),
                });
            };
            let commit = gh.peel(&tag.object)?;
            if commit != read.commit {
                return failed(Failure::Elsewhere {
                    tag: name.clone(),
                    commit,
                    preview: read.commit,
                });
            }
        }
        self.ready(s, gh, tags)
    }

    /// Whether the listed jobs in the runs for the new tags all succeeded, re-running a failed
    /// one at most twice.
    fn ready(&mut self, s: &Settings, gh: &Gh, tags: [String; 2]) -> Result<Progress, Problem> {
        let mut runs = BTreeMap::new();
        for tag in &tags {
            runs.extend(gh.tag_runs(tag)?.into_iter().map(|run| (run.id, run)));
        }
        if runs.is_empty() {
            return Ok(Progress::Step(Step::NoTagRuns(tags)));
        }
        let mut listed: BTreeMap<&str, Vec<(&Run, Option<String>)>> = s
            .jobs
            .iter()
            .map(|job| (job.as_str(), Vec::new()))
            .collect();
        let mut unpassed = Vec::new();
        for run in runs.values() {
            for job in gh.jobs(run.id)? {
                match listed.get_mut(job.name.as_str()) {
                    Some(seen) => seen.push((run, job.conclusion)),
                    None => {
                        if let Some(conclusion) = job.conclusion
                            && !matches!(conclusion.as_str(), "success" | "skipped" | "neutral")
                        {
                            unpassed.push((job.name, conclusion));
                        }
                    }
                }
            }
        }
        let red: Vec<(&str, &Run)> = listed
            .iter()
            .flat_map(|(name, seen)| {
                seen.iter()
                    .filter(|(_, c)| c.as_deref().is_some_and(|c| c != "success"))
                    .map(move |(run, _)| (*name, *run))
            })
            .collect();
        let in_run = |id: u64| -> Vec<String> {
            red.iter()
                .filter(|(_, run)| run.id == id)
                .map(|(name, _)| (*name).to_owned())
                .collect()
        };
        if let Some((_, run)) = red.iter().find(|(_, run)| run.run_attempt > RERUNS) {
            return Ok(Progress::Done(Outcome::Failed(Failure::Red {
                jobs: in_run(run.id),
                run: run.id,
                attempts: run.run_attempt,
            })));
        }
        if let Some((_, run)) = red.first() {
            let jobs = in_run(run.id);
            if run.ended().is_none() {
                return Ok(Progress::Step(Step::Busy { run: run.id, jobs }));
            }
            if !self.reran.insert((run.id, run.run_attempt)) {
                return Ok(Progress::Step(Step::Rerunning { run: run.id }));
            }
            gh.rerun(run.id)?;
            return Ok(Progress::Step(Step::Reran {
                run: run.id,
                attempt: run.run_attempt,
                jobs,
            }));
        }
        let running: Vec<String> = listed
            .iter()
            .filter(|(_, seen)| seen.iter().any(|(_, c)| c.is_none()))
            .map(|(name, _)| (*name).to_owned())
            .collect();
        if !running.is_empty() {
            return Ok(Progress::Step(Step::Jobs(running)));
        }
        let missing: Vec<String> = listed
            .iter()
            .filter(|(_, seen)| seen.is_empty())
            .map(|(name, _)| (*name).to_owned())
            .collect();
        if !missing.is_empty() {
            if runs.values().all(|run| run.ended().is_some()) {
                return Ok(Progress::Done(Outcome::Failed(Failure::Missing(missing))));
            }
            return Ok(Progress::Step(Step::Jobs(missing)));
        }
        Ok(Progress::Done(Outcome::Released { tags, unpassed }))
    }
}

/// Logs a finished release and posts its line to the webhook, unless the state directory
/// shows it was already told, by this loop or one before it.
async fn tell(epoch: &Id, settings: &Settings, report: &Report) {
    let repo = &settings.repository;
    let told = match crate::setup::state_dir(epoch) {
        Ok(dir) => dir.join("release-told"),
        Err(error) => {
            tracing::info!("cm run: release: {repo}: cannot record what was told: {error}");
            return;
        }
    };
    let key = format!("{repo} {} {}\n", report.version, report.source);
    match fs::read_to_string(&told) {
        Ok(text) if text == key => return,
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        // Telling twice beats never telling.
        Err(error) => tracing::info!(
            "cm run: release: {repo}: cannot read what was told from {}: {error}",
            told.display()
        ),
    }
    let line = report.line(repo);
    tracing::info!("cm run: release: {line}");
    if let Some(file) = &settings.webhook_file
        && let Err(why) = post(file, &line).await
    {
        tracing::info!("cm run: release: {repo}: the webhook was not told: {why}");
    }
    let part = told.with_extension("part");
    let written = told
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(&part, &key))
        .and_then(|()| fs::rename(&part, &told));
    if let Err(error) = written {
        tracing::info!(
            "cm run: release: {repo}: cannot record what was told in {}: {error}",
            told.display()
        );
    }
}

/// Posts `line` to the Slack incoming webhook whose address `file` holds. The address is a
/// secret: no error names it.
async fn post(file: &Path, line: &str) -> Result<(), String> {
    let url = fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let http = reqwest::Client::builder()
        .user_agent(concat!("cm/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.without_url().to_string())?;
    http.post(url.trim())
        .json(&serde_json::json!({ "text": line }))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map(drop)
        .map_err(|e| e.without_url().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: u64, title: &str) -> Run {
        Run {
            id,
            display_title: title.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            run_attempt: 1,
        }
    }

    #[test]
    fn versions_read_three_numbers_and_step_by_minor_or_patch() {
        let v = Version::parse("0.122.0").unwrap();
        assert_eq!(v.next_minor().to_string(), "0.123.0");
        assert_eq!(
            Version::parse("1.4.9").unwrap().next_patch().to_string(),
            "1.4.10"
        );
        for bad in ["0.122", "0.122.0.1", "0.+1.0", "0.1.0-rc1", "", "v0.1.0"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert_eq!(Version::loose("v0.1.0", "v"), Version::parse("0.1.0"));
        assert!(Version::parse("0.10.0") > Version::parse("0.9.9"));
    }

    #[test]
    fn a_run_name_gives_kind_version_and_source() {
        let sha = "a".repeat(40);
        let preview = run(1, &format!("Release v0.123.0 (chart 1.4.1) preview {sha}"));
        let named = Named::read(&preview, "v").unwrap();
        assert_eq!(
            (named.kind, named.version.to_string(), named.source),
            (Kind::Preview, "0.123.0".to_owned(), sha.as_str())
        );
        for title in [
            format!("Release 0.123.0 {sha}"),
            format!("Release preview {sha}"),
            "Release 0.123.0 publish abc123".to_owned(),
        ] {
            assert!(Named::read(&run(2, &title), "v").is_none(), "{title}");
        }
    }

    #[test]
    fn the_latest_attempt_is_the_newest_run_with_a_preview() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let runs = [
            run(1, &format!("release 0.123.0 preview {a}")),
            run(2, &format!("release 0.123.0 publish {a}")),
            run(3, &format!("release 0.123.0 preview {b}")),
            run(4, &format!("release 0.124.0 publish {b}")),
            run(5, &format!("release 0.200.0 preview {b}")),
        ];
        let named: Vec<Named> = runs.iter().filter_map(|r| Named::read(r, "v")).collect();
        let versions = [
            Version::parse("0.122.0").unwrap(),
            Version::parse("0.123.0").unwrap(),
        ];
        let attempt = Attempt::latest(&named, versions).unwrap();
        assert_eq!((attempt.source, attempt.preview.id), (b.as_str(), 3));
        assert!(attempt.publish.is_none());
    }
}
