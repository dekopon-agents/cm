//! One named release in the loop: once `every` cards have landed on its `main` since the newest
//! release, of those that change its `paths` if it has them, it cuts the next one through the
//! repository's dispatch workflow, one publish. Nobody chooses when, which
//! version or whether: the version is the bump the CI on the released commit says it needs, its
//! configured floor. A row that sets `bump` takes that one always, and waits for no CI.
//!
//! Each check reads where the release stands back from the forge: the workflow's runs, whose
//! run-name carries the version, the source SHA and `publish`, the tags, and the
//! runs for the tags. It makes at most one write, a dispatch or a re-run, and returns; waits
//! are passes. `release.json` in the state directory keeps what the forge cannot tell: a write
//! made that it does not show yet, recorded before it is made so no loop makes it twice, what
//! the attempt in flight asked for and saw that the forge's reads may not carry, and the
//! attempts that ended, with any line the webhook has not taken yet.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::{Deserialize, Serialize};

use super::forge::{self, Failed};
use super::repeat::Interrupt;
use super::stuck::{self, Report, Row, Stood};
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::Id;
use crate::line::card_name;
use crate::plan::{call, with};
use crate::spawn::Class;

mod above;
mod condition;
mod deploy;
pub(super) use deploy::deploy;
mod each;
mod paths;
mod state;
mod tips;
mod turn;

use above::{Above, Seen};
pub(super) use each::Table;
use paths::{Paths, Touched};
pub(super) use state::{PrepareError, prepare};
pub(super) use tips::Settled;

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
const FIRST: Version = Version::new(0, 1, 0);
/// The artifact a CI run on a commit uploads with the least bump a release of it needs.
const FLOOR: &str = "semver-floor";
/// A failed listed job is re-run at most this many times: a third attempt that fails ends it.
const RERUNS: u32 = 2;
/// The newest runs of the workflow, where any release in flight is.
const RUNS: &str = "50";
/// A write with no clear answer that the forge still does not show after this long ends its
/// attempt as failed.
const UNSEEN: Duration = Duration::from_secs(30 * 60);
/// The ended attempts `release.json` keeps.
const ENDED: usize = 20;
/// Pages of `main`'s history, 100 commits each, searched in one pass for the newest release's
/// source. The commits read stay in memory, so a pass after the first reads only the new ones.
const PAGES: usize = 100;
const TAG_PARENT: &str =
    "tag: object(oid: $tag) { ... on Commit { parents(first: 1) { nodes { oid } } } }";
const MERGES: &str = "main: ref(qualifiedName: \"refs/heads/main\") { target { \
... on Commit { history(first: 100, after: $cursor) { pageInfo { hasNextPage endCursor } nodes { \
oid message parents(first: 1) { nodes { oid } } associatedPullRequests(first: 10) { nodes { number \
headRefName baseRefName mergeCommit { oid } } } } } } } } } }";

/// Keep the table keys until validation so a bare table and shared selectors can
/// be diagnosed by name before either journal changes.
pub(super) type Settings = BTreeMap<String, toml::Value>;

/// One `[release.<name>]` in the runner settings.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Release {
    #[serde(skip)]
    pub(super) name: String,
    #[serde(skip)]
    generated: bool,
    /// The CI artifact with the bump a release needs, [`FLOOR`] when left out.
    floor: Option<String>,
    /// The bump of every release, in place of a floor.
    bump: Option<Fixed>,
    /// `owner/name` on the forge.
    repository: String,
    /// The card merges that cut a release.
    every: NonZeroU32,
    /// The dispatch workflow's file name or id.
    workflow: String,
    /// The core tag is this followed by `X.Y.Z`.
    tag_prefix: String,
    chart_tag_prefix: Option<String>,
    /// Names of jobs in the runs for the new tags that must all succeed.
    jobs: Vec<String>,
    /// The head branch of a card's pull request starts with this.
    card_prefix: String,
    /// A pull request counts as a card's does when its head branch starts with one of these.
    #[serde(default)]
    also_counts: Vec<String>,
    /// The paths a card must change to count here. Left out, every card counts.
    paths: Option<Paths>,
    /// A file holding a Slack incoming webhook's address.
    webhook_file: Option<PathBuf>,
    /// Which endings the webhook is told of. Left out, every one.
    tell: Option<Tell>,
    /// A folder in a checkout of the card files' repository, on its `main`: an owner card the
    /// release files is written there, pushed and registered on the `disputes` lane.
    owner_cards: Option<PathBuf>,
    /// `[release.<name>.deploy]`: deploys each release once it is ready.
    deploy: Option<deploy::Settings>,
}

impl Release {
    /// Whether a pull request merged from `branch` counts toward a release.
    fn counts(&self, branch: &str) -> bool {
        branch.starts_with(&self.card_prefix)
            || (self.also_counts.iter()).any(|prefix| branch.starts_with(prefix))
    }

    /// The CI artifact its versions go by, when it sets no `bump`.
    fn floor(&self) -> &str {
        self.floor.as_deref().unwrap_or(FLOOR)
    }

    /// Whether the webhook is told of a release or deploy that ended, `failed` or not.
    fn tells(&self, failed: bool) -> bool {
        self.webhook_file.is_some()
            && match self.tell {
                None => true,
                Some(Tell::Failures) => failed,
            }
    }

    /// The version of the core tag `tag`, without the prefix.
    fn bare<'a>(&self, tag: &'a str) -> &'a str {
        tag.strip_prefix(&self.tag_prefix).unwrap_or(tag)
    }
}

/// The bump a row can fix. A major is the owner's call, so it is none of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Fixed {
    Patch,
    Minor,
}

/// A row's `tell`.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Tell {
    /// Only a release or deploy that failed, one that was taken back included.
    Failures,
}

fn default_floor() -> String {
    FLOOR.to_owned()
}

fn settings(table: &Table, problems: &mut Vec<String>) -> Vec<Release> {
    let generated = &table.generated;
    let table = table.rows.clone();
    let rows: BTreeSet<String> = table.keys().cloned().collect();
    let mut entries: Vec<Release> = Vec::new();
    for (name, mut value) in table {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            problems.push(format!(
                "invalid release name {name:?}: use lowercase letters, digits and '-'"
            ));
        }
        if let Some(deploy) = value.get_mut("deploy").and_then(toml::Value::as_table_mut) {
            problems.extend(deploy::retired(&name, deploy));
        }
        let mut s = match value.try_into::<Release>() {
            Ok(s) => s,
            Err(e) => {
                problems.push(format!(
                    "[release.{name}]: {}",
                    super::repeat::settings_detail(e.message())
                ));
                continue;
            }
        };
        if let Some(deploy) = &s.deploy {
            problems.extend(deploy.problems(&name, &rows));
        }
        if s.bump.is_some() && s.floor.is_some() {
            problems.push(format!(
                "[release.{name}]: bump and floor each say what the version goes by: keep bump to \
                 cut at once with that bump, or floor to wait for CI's"
            ));
        }
        for other in entries
            .iter()
            .filter(|o| o.repository.eq_ignore_ascii_case(&s.repository))
        {
            let mut conflict = |field: &str| {
                problems.push(format!(
                    "[release.{}] and [release.{name}] share {field} in {}",
                    other.name, s.repository
                ))
            };
            if s.workflow == other.workflow {
                conflict("workflow");
            }
            if s.bump.is_none() && other.bump.is_none() && s.floor() == other.floor() {
                conflict("floor");
            }
            if s.tag_prefix == other.tag_prefix {
                conflict("tag_prefix");
            }
            if s.chart_tag_prefix.is_some() && s.chart_tag_prefix == other.chart_tag_prefix {
                conflict("chart_tag_prefix");
            }
            if s.chart_tag_prefix.as_ref() == Some(&other.tag_prefix)
                || other.chart_tag_prefix.as_ref() == Some(&s.tag_prefix)
            {
                conflict("tag_prefix and chart_tag_prefix");
            }
        }
        s.generated = generated.contains(&name);
        s.name = name;
        entries.push(s);
    }
    entries
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    pub(super) const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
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

    /// Whether a minor or a major, not only a patch, lies between `older` and this.
    pub(crate) fn minor_above(self, older: Self) -> bool {
        (self.major, self.minor) > (older.major, older.minor)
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

impl TryFrom<String> for Version {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        Self::parse(&text).ok_or_else(|| format!("{text:?} is not X.Y.Z"))
    }
}

impl From<Version> for String {
    fn from(version: Version) -> Self {
        version.to_string()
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
struct Runs<T = Run> {
    workflow_runs: Vec<T>,
}

/// An Actions run as the forge lists it.
#[derive(Clone, Deserialize, Serialize)]
struct Run {
    id: u64,
    display_title: String,
    status: String,
    conclusion: Option<String>,
    run_attempt: u32,
    event: Option<String>,
}

impl Run {
    /// How it ended, once it has.
    fn ended(&self) -> Option<&str> {
        (self.status == "completed").then(|| self.conclusion.as_deref().unwrap_or("no conclusion"))
    }

    /// Whether it tests its commit. One started by hand does not, a release's own dispatch
    /// among them: it runs on whatever `main`'s head is.
    fn tests(&self) -> bool {
        self.event.as_deref() != Some("workflow_dispatch")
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

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Preview,
    Publish,
}

/// A publish run identified by its version and full source SHA in the title.
struct Attempt<'a> {
    run: &'a Run,
    version: Version,
    source: &'a str,
}

impl<'a> Attempt<'a> {
    fn read(run: &'a Run, prefix: &str) -> Option<Self> {
        let mut words = run
            .display_title
            .split(|c: char| c.is_whitespace() || ",;:()[]".contains(c))
            .filter(|word| !word.is_empty());
        if !words
            .clone()
            .any(|word| word.eq_ignore_ascii_case("publish"))
        {
            return None;
        }
        let version = words
            .clone()
            .find_map(|word| Version::loose(word, prefix))?;
        let source = words.find(|word| {
            word.len() == 40 && word.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })?;
        Some(Self {
            run,
            version,
            source,
        })
    }

    fn of(&self, version: Version, source: &str) -> bool {
        self.version == version && self.source == source
    }
}

/// The least bump a release needs, as CI reports it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Bump {
    Patch,
    Minor,
    Major,
}

impl fmt::Display for Bump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Patch => "patch",
            Self::Minor => "minor",
            Self::Major => "major",
        })
    }
}

/// The configured floor artifact, one JSON file.
#[derive(Deserialize, Serialize)]
struct FloorFile {
    bump: Bump,
}

/// Where a release's version came from.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "from")]
enum Basis {
    /// The floor a successful CI run on the source uploaded.
    Floor { bump: Bump, run: u64 },
    /// No floor to read: the next minor.
    Fallback { why: String },
    /// The row's own `bump`.
    Settings { bump: Fixed },
}

/// What the loop does with a basis after the newest release.
#[derive(Debug, PartialEq, Eq)]
enum Choice {
    Release(Version),
    /// A major floor from 1.0 on, from this CI run: the owner's call.
    Owner(u64),
}

impl Basis {
    /// The release after `newest` this basis gives: a major is a minor before 1.0.
    fn after(&self, newest: Version) -> Choice {
        match self {
            Self::Floor {
                bump: Bump::Patch, ..
            }
            | Self::Settings { bump: Fixed::Patch } => Choice::Release(newest.next_patch()),
            Self::Floor {
                bump: Bump::Major,
                run,
            } if newest.major > 0 => Choice::Owner(*run),
            Self::Floor { .. } | Self::Fallback { .. } | Self::Settings { bump: Fixed::Minor } => {
                Choice::Release(newest.next_minor())
            }
        }
    }

    fn describe(&self, floor: &str) -> String {
        match self {
            Self::Settings { bump: Fixed::Patch } => "the settings say bump = \"patch\"".to_owned(),
            Self::Settings { bump: Fixed::Minor } => "the settings say bump = \"minor\"".to_owned(),
            Self::Floor {
                bump: Bump::Major,
                run,
            } => format!("the {floor} of CI run {run} says major, a minor before 1.0"),
            Self::Floor { bump, run } => format!("the {floor} of CI run {run} says {bump}"),
            Self::Fallback { why } => format!("the next minor, with no {floor}: {why}"),
        }
    }
}

/// What the CI runs on a commit say of its floor.
enum Floored {
    Read {
        bump: Bump,
        run: u64,
    },
    /// No successful run uploaded it, and these runs have not finished.
    Running(Vec<u64>),
    Missing(String),
}

/// What the successful runs of a commit uploaded.
enum Uploaded {
    Read {
        bump: Bump,
        run: u64,
    },
    /// The newest run with a floor has one that does not read.
    Unread(String),
    /// Why each successful run has none.
    None(Vec<String>),
}

/// Why a release of `paths` has no floor yet.
enum Unfloored {
    /// Runs on the source, or on the commit with the floor, have not finished.
    Going {
        commit: String,
        runs: Vec<u64>,
    },
    /// They ended red, each as it says.
    Red {
        commit: String,
        runs: Vec<String>,
    },
    /// The first one uploaded does not read: a later one may ask for less than it did.
    Unread(String),
    Missing,
}

/// A run's artifact of one name.
enum Artifact<T> {
    Read(T),
    /// The run has none of that name, or it expired.
    Gone(String),
    /// It is there and does not read.
    Unread(String),
    /// The forge refused the download.
    Refused(Failed),
}

/// A release stopped for the owner: the floor of the commit after the newest release is a
/// major, and the version is 1.0 or above. It holds until a newer release is tagged.
#[derive(Clone, Deserialize, Serialize)]
struct Held {
    #[serde(default = "default_floor")]
    floor: String,
    after: Version,
    source: String,
    run: u64,
    /// The owner card filed for it, once the API took it.
    card: Option<String>,
}

/// A write, made or about to be, that the forge does not show yet. It is kept in the state
/// directory before it is made, so no loop, this one or one restarted, makes it twice.
#[derive(Clone, Deserialize, Serialize)]
struct Pending {
    write: Write,
    /// The attempt it is for.
    version: Version,
    source: String,
    /// Seconds since 1970 when it was made.
    at: u64,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Write {
    Dispatch(Kind),
    /// A re-run of a run's failed jobs, shown once the run's attempt passes `attempt`.
    Rerun {
        run: u64,
        attempt: u32,
    },
}

impl fmt::Display for Write {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dispatch(_) => f.write_str("the publish dispatch"),
            Self::Rerun { run, attempt } => {
                write!(f, "the re-run of run {run} after attempt {attempt}")
            }
        }
    }
}

/// The HTTP status in what `gh` said of a call that failed: none when it got no answer.
fn status(said: &str) -> Option<u16> {
    said.split("HTTP ")
        .skip(1)
        .find_map(|rest| rest.get(..3)?.parse().ok())
}

/// How the forge answered a write that did not succeed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// It refused it: a 4xx that is not about credentials or rate.
    Refused,
    /// It was not made, and can be made again: credentials or rate.
    Unmade,
    /// It may have been made.
    Unclear,
}

impl Answer {
    fn of(failed: &Failed) -> Self {
        let said = match failed {
            Failed::Auth(_) => return Self::Unmade,
            Failed::Other(said) => said,
        };
        match status(said) {
            Some(408 | 429) => Self::Unmade,
            Some(403) if said.to_ascii_lowercase().contains("rate limit") => Self::Unmade,
            Some(400..=499) => Self::Refused,
            _ => Self::Unclear,
        }
    }
}

enum Failure {
    Refused {
        run: u64,
        conclusion: String,
    },
    /// The forge refused a write.
    Rejected {
        write: Write,
        why: String,
    },
    /// A write with no clear answer that the forge never showed.
    Unseen {
        write: Write,
        minutes: u64,
    },
    MissingChart(String),
    WrongCommit {
        tag: String,
        commit: String,
        sent: String,
    },
    Elsewhere {
        tag: String,
        commit: String,
        core: String,
        wanted: String,
    },
    Red {
        jobs: Vec<String>,
        run: u64,
        attempts: u32,
        unpassed: Vec<(String, String)>,
    },
    Missing(Vec<String>),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { run, conclusion } => {
                write!(f, "the publish run {run} ended {conclusion}")
            }
            Self::Rejected { write, why } => write!(f, "the forge refused {write}: {why}"),
            Self::Unseen { write, minutes } => write!(
                f,
                "{write} got no clear answer, and the forge did not show it in {minutes} minutes"
            ),
            Self::MissingChart(tag) => write!(f, "the release has no chart tag {tag}"),
            Self::WrongCommit { tag, commit, sent } => write!(
                f,
                "{tag} is at {commit}, not the commit the publish dispatch sent {sent}"
            ),
            Self::Elsewhere {
                tag,
                commit,
                core,
                wanted,
            } => write!(f, "{tag} is at {commit}, not at {core}'s commit {wanted}"),
            Self::Red {
                jobs,
                run,
                attempts,
                unpassed,
            } => {
                write!(
                    f,
                    "{} still failed in run {run} after {attempts} attempts",
                    jobs.join(", ")
                )?;
                write_unpassed(f, unpassed)
            }
            Self::Missing(jobs) => {
                write!(f, "no run for the tags had a job named {}", jobs.join(", "))
            }
        }
    }
}

/// Other jobs that did not pass, and how each ended.
fn write_unpassed(f: &mut fmt::Formatter<'_>, unpassed: &[(String, String)]) -> fmt::Result {
    if unpassed.is_empty() {
        return Ok(());
    }
    let jobs: Vec<String> = unpassed
        .iter()
        .map(|(name, conclusion)| format!("{name} {conclusion}"))
        .collect();
    write!(f, "; not passed, not required: {}", jobs.join(", "))
}

/// Preserve the array shape of tags in older journals.
#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
enum Tags {
    Core([String; 1]),
    WithChart([String; 2]),
}

impl Tags {
    fn core(&self) -> &str {
        match self {
            Self::Core([core]) | Self::WithChart([core, _]) => core,
        }
    }

    fn names(&self) -> &[String] {
        match self {
            Self::Core(tags) => tags,
            Self::WithChart(tags) => tags,
        }
    }
}

enum Outcome {
    /// The listed jobs passed. Other jobs that did not, and how each ended.
    Released {
        tags: Tags,
        unpassed: Vec<(String, String)>,
    },
    Failed(Failure),
}

/// The line a finished release is told in.
struct Told<'a> {
    repo: &'a str,
    version: Version,
    source: &'a str,
    outcome: &'a Outcome,
}

impl fmt::Display for Told<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (repo, version, source) = (self.repo, self.version, self.source);
        match self.outcome {
            Outcome::Released { tags, unpassed } => {
                write!(
                    f,
                    "{repo}: released {} from {source}",
                    tags.names().join(" and ")
                )?;
                write_unpassed(f, unpassed)
            }
            Outcome::Failed(why) => {
                write!(
                    f,
                    "{repo}: the release of {version} from {source} failed: {why}"
                )
            }
        }
    }
}

fn chart_label(chart: Option<Version>) -> String {
    chart.map(|v| format!(" (chart {v})")).unwrap_or_default()
}

/// Where the pass stopped.
enum Step {
    First,
    MissingRelease(Version),
    MissingChart(Version),
    WaitingTags(u64),
    Counting {
        head: String,
        cards: usize,
        every: NonZeroU32,
        since: Option<(String, String)>,
    },
    Blocked {
        version: Version,
        source: String,
    },
    /// Nothing is in flight, and a loop told to stop begins nothing.
    Stopping,
    Unlisted(Pending),
    Running {
        version: Version,
        run: u64,
    },
    Cut {
        version: Version,
        chart: Option<Version>,
        source: String,
        basis: String,
    },
    /// CI on the source is still running and no successful run has uploaded its floor yet.
    Checking {
        floor: String,
        source: String,
        runs: Vec<u64>,
    },
    /// A release of `paths` has no floor to go by, and never takes the next minor instead.
    Unfloored {
        floor: String,
        source: String,
        why: Unfloored,
    },
    Held(Held),
    Missing {
        version: Version,
        source: String,
    },
    NoTagRuns(Tags),
    /// The runs for the tags list a run at an older attempt than its own read showed after a
    /// re-run: the listing is behind.
    Behind {
        run: u64,
        listed: u32,
        seen: u32,
    },
    Jobs(Vec<String>),
    Busy {
        run: u64,
        jobs: Vec<String>,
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
            Self::First => f.write_str("waiting for its first release"),
            Self::MissingRelease(version) => {
                write!(f, "waiting for the tags to show release {version} or newer")
            }
            Self::MissingChart(version) => {
                write!(f, "waiting for the tags to show chart {version} or newer")
            }
            Self::WaitingTags(run) => {
                write!(f, "waiting to see the tags for publish run {run} again")
            }
            Self::Counting {
                cards,
                every,
                since,
                ..
            } => {
                write!(f, "{cards} of {every} card merges")?;
                if let Some((tag, source)) = since {
                    write!(f, " since {tag} (source {source})")?;
                }
                f.write_str("; no release yet")
            }
            Self::Blocked { version, source } => write!(
                f,
                "the release of {version} failed from {source}; nothing more until main moves past it"
            ),
            Self::Stopping => {
                f.write_str("this loop is stopping, so the next one begins a release")
            }
            Self::Unlisted(pending) => write!(
                f,
                "made {} of {} from {}, and the forge does not show it yet",
                pending.write, pending.version, pending.source
            ),
            Self::Running { version, run } => {
                write!(f, "waiting for the publish run {run} of {version}")
            }
            Self::Cut {
                version,
                chart,
                source,
                basis,
            } => write!(
                f,
                "dispatched the publish of {version}{} from {source}; version: {basis}",
                chart_label(*chart)
            ),
            Self::Checking {
                source,
                runs,
                floor,
            } => {
                let runs: Vec<String> = runs.iter().map(u64::to_string).collect();
                write!(
                    f,
                    "waiting for CI run {} on {source} before reading its {floor}",
                    runs.join(", ")
                )
            }
            Self::Unfloored { floor, source, why } => {
                write!(f, "waiting for a {floor} on {source} or above it: ")?;
                match why {
                    Unfloored::Going { commit, runs } => {
                        let runs: Vec<String> = runs.iter().map(u64::to_string).collect();
                        write!(f, "CI run {} on {commit} is going", runs.join(", "))
                    }
                    Unfloored::Red { commit, runs } => {
                        write!(f, "CI on {commit} is red: {}", runs.join(", "))
                    }
                    Unfloored::Unread(why) => f.write_str(why),
                    Unfloored::Missing => f.write_str("no successful run has uploaded one"),
                }
            }
            Self::Held(held) => {
                let floor = &held.floor;
                write!(
                    f,
                    "no release after {} from {}: the {floor} of CI run {} says major, and from \
                     1.0 on that version is the owner's call; nothing more until a newer release \
                     is tagged",
                    held.after, held.source, held.run
                )?;
                match &held.card {
                    Some(card) => write!(f, "; owner card {card}"),
                    None => f.write_str("; no owner card filed yet"),
                }
            }
            Self::Missing { version, source } => write!(
                f,
                "the runs do not list the publish of {version} from {source}, the attempt in \
                 flight; waiting for them to"
            ),
            Self::NoTagRuns(tags) => {
                write!(f, "waiting for runs on {}", tags.names().join(" and "))
            }
            Self::Behind { run, listed, seen } => write!(
                f,
                "the runs for the tags list run {run} at attempt {listed}, and its own read \
                 showed attempt {seen}; waiting for the listing to catch up"
            ),
            Self::Jobs(jobs) => write!(f, "waiting for {}", jobs.join(", ")),
            Self::Busy { run, jobs } => write!(
                f,
                "{} failed in run {run}; waiting for the run to finish before re-running it",
                jobs.join(", ")
            ),
            Self::Reran { run, attempt, jobs } => write!(
                f,
                "re-ran the failed jobs of run {run} after attempt {attempt}: {}",
                jobs.join(", ")
            ),
        }
    }
}

impl Step {
    /// Where the release stands, for the status file.
    fn stood(&self) -> Stood {
        let key = match self {
            Self::First | Self::Counting { .. } | Self::Blocked { .. } => {
                return Stood::Idle(Some(self.to_string()));
            }
            Self::Stopping => return Stood::Stopping,
            // `main` moving on changes the commit it waits on, not the wait.
            Self::Checking { .. } | Self::Unfloored { .. } => "floor".to_owned(),
            // Filing its card changes the text, not the hold.
            Self::Held(_) => "held".to_owned(),
            _ => self.to_string(),
        };
        Stood::Step {
            key,
            what: self.to_string(),
        }
    }
}

enum Progress {
    Untagged(Option<Failure>),
    Step(Step),
    Done(Outcome),
}

/// Why a pass could not tell where the release stands, or could not move it.
enum Problem {
    Forge(Failed),
    /// A write that may have been made: it is kept pending until the forge shows it.
    Unanswered {
        write: Write,
        failed: Failed,
    },
    NoMain,
    NotACommit {
        kind: String,
        sha: String,
    },
    Repository(String),
    Unreached(Option<String>),
    /// The forge refused the download of a successful run's floor.
    Floor {
        floor: String,
        run: u64,
        failed: Failed,
    },
    State(Box<Error>),
}

impl From<Failed> for Problem {
    fn from(failed: Failed) -> Self {
        Self::Forge(failed)
    }
}

impl Problem {
    fn stood(&self) -> Stood {
        Stood::Error {
            key: match self {
                Self::Forge(_) => "forge",
                Self::Unanswered { .. } => "unanswered",
                Self::NoMain => "no main",
                Self::NotACommit { .. } => "not a commit",
                Self::Repository(_) => "repository",
                Self::Unreached(_) => "unreached",
                Self::Floor { .. } => "floor",
                Self::State(_) => "state",
            },
            what: self.to_string(),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forge(failed) => write!(f, "{failed}"),
            Self::Unanswered { write, failed } => write!(
                f,
                "{write} got no clear answer ({failed}); waiting for the forge to show it"
            ),
            Self::NoMain => write!(f, "the repository has no {MAIN}"),
            Self::NotACommit { kind, sha } => {
                write!(f, "a tag comes to the {kind} {sha}, not a commit")
            }
            Self::Repository(repo) => write!(f, "repository {repo:?} is not owner/name"),
            Self::Unreached(None) => write!(
                f,
                "did not reach the start of main within {} commits",
                PAGES * 100
            ),
            Self::Unreached(Some(commit)) => write!(
                f,
                "neither the release's commit {commit} nor its parent is on main's \
                 first-parent line within {} commits",
                PAGES * 100
            ),
            Self::Floor { run, failed, floor } => write!(
                f,
                "the forge refused the {floor} of CI run {run}, reading it again next pass: \
                 {failed}"
            ),
            Self::State(error) => write!(f, "{error}"),
        }
    }
}

/// `main`'s first-parent line since the newest release's source.
struct Line {
    head: String,
    source: Option<String>,
    /// Newest first.
    commits: Vec<Commit>,
}

struct Commit {
    oid: String,
    /// It landed a card, or a pull request that counts as one, and no later commit reverted it.
    card: bool,
}

#[derive(Deserialize, Serialize)]
struct Data<T> {
    data: T,
}

/// One page of main and the first parent of the tag's commit.
type HistoryRead = Result<(Option<String>, History), Problem>;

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
    message: String,
    parents: Nodes<Oid>,
    associated_pull_requests: Nodes<Pull>,
}

impl Node {
    /// The branches it merged a pull request into `main` from.
    fn merged(&self) -> impl Iterator<Item = &str> {
        self.associated_pull_requests
            .nodes
            .iter()
            .filter(|pull| {
                pull.merge_commit
                    .as_ref()
                    .is_some_and(|m| m.oid == self.oid)
                    && pull.base_ref_name == MAIN
            })
            .map(|pull| pull.head_ref_name.as_str())
    }
}

/// The commits reverted by those seen so far, on a line walked newest first.
#[derive(Default)]
struct Reverted(BTreeSet<String>);

impl Reverted {
    /// Whether `node` still stands. One that does reverts what its message says; one that was
    /// itself reverted is known by now, and reverts nothing.
    fn stands(&mut self, node: &Node) -> bool {
        let stands = !self.0.contains(&node.oid);
        if stands {
            self.0
                .extend(paths::reverts(&node.message).map(str::to_owned));
        }
        stands
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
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

/// Why a read of the forge's REST API gave nothing.
enum Unread {
    /// `gh` ended with no HTTP status to show: the forge did not answer at all.
    Silent(String),
    /// The forge refused the read, or answered what does not read.
    Failed(Failed),
}

impl From<Failed> for Unread {
    fn from(failed: Failed) -> Self {
        Self::Failed(failed)
    }
}

impl From<Unread> for Failed {
    fn from(unread: Unread) -> Self {
        match unread {
            Unread::Silent(why) => Self::Other(why),
            Unread::Failed(failed) => failed,
        }
    }
}

impl From<Unread> for Problem {
    fn from(unread: Unread) -> Self {
        Self::Forge(unread.into())
    }
}

impl Gh<'_> {
    fn api<T: for<'de> Deserialize<'de> + Serialize>(&self, path: &str) -> Result<T, Unread> {
        self.api_with(path, Class::Local)
    }

    fn api_with<T: for<'de> Deserialize<'de> + Serialize>(
        &self,
        path: &str,
        class: Class,
    ) -> Result<T, Unread> {
        let text = forge::call(self.dir, class, &["api", path]).map_err(|failed| match failed {
            Failed::Other(why) if status(&why).is_none() => Unread::Silent(why),
            failed => Unread::Failed(failed),
        })?;
        Ok(forge::read(&text, path)?)
    }

    /// Every page of `path`.
    fn slurp<T: for<'de> Deserialize<'de> + Serialize>(
        &self,
        path: &str,
    ) -> Result<Vec<T>, Failed> {
        let text = forge::call(
            self.dir,
            Class::Local,
            &["api", path, "--paginate", "--slurp"],
        )?;
        forge::read(&text, path)
    }

    fn pages<T: for<'de> Deserialize<'de> + Serialize>(
        &self,
        path: &str,
    ) -> Result<Vec<T>, Failed> {
        let pages: Vec<Vec<T>> = self.slurp(path)?;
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
    fn peel(&self, object: &Object) -> Result<String, Problem> {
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
            _ => Err(Problem::NotACommit { kind, sha }),
        }
    }

    fn runs(&self, workflow: &str) -> Result<Vec<Run>, Unread> {
        let workflow = utf8_percent_encode(workflow, PART);
        let path = format!(
            "repos/{}/actions/workflows/{workflow}/runs?event=workflow_dispatch&per_page={RUNS}",
            self.repo
        );
        Ok(self.api::<Runs>(&path)?.workflow_runs)
    }

    fn run(&self, run: u64) -> Result<Run, Failed> {
        Ok(self.api(&format!("repos/{}/actions/runs/{run}", self.repo))?)
    }

    fn tag_runs(&self, tag: &str) -> Result<Vec<Run>, Failed> {
        let tag = utf8_percent_encode(tag, PART);
        let path = format!("repos/{}/actions/runs?branch={tag}&per_page=100", self.repo);
        Ok(self.api::<Runs>(&path)?.workflow_runs)
    }

    /// The jobs of the run's latest attempt.
    fn jobs(&self, run: u64) -> Result<Vec<Job>, Failed> {
        let path = format!("repos/{}/actions/runs/{run}/jobs?per_page=100", self.repo);
        let pages: Vec<Jobs> = self.slurp(&path)?;
        Ok(pages.into_iter().flat_map(|page| page.jobs).collect())
    }

    /// The runs on `sha`, of any workflow and event, newest first.
    fn runs_on(&self, sha: &str) -> Result<Vec<Run>, Failed> {
        let path = format!(
            "repos/{}/actions/runs?head_sha={sha}&per_page=100",
            self.repo
        );
        let mut runs = self.api::<Runs>(&path)?.workflow_runs;
        runs.sort_by_key(|run| std::cmp::Reverse(run.id));
        Ok(runs)
    }

    /// The floor of the newest of `runs` that succeeded and uploaded one. A run that did not
    /// succeed counts as none.
    fn uploaded(&self, runs: &[Run], floor: &str) -> Result<Uploaded, Problem> {
        let mut gone = Vec::new();
        for run in runs.iter().filter(|run| run.ended() == Some("success")) {
            match self.artifact::<FloorFile>(run.id, floor)? {
                Artifact::Gone(why) => gone.push(format!("run {}: {why}", run.id)),
                // Not a missing floor: one that could say major is read again next pass.
                Artifact::Refused(failed) => {
                    return Err(Problem::Floor {
                        floor: floor.to_owned(),
                        run: run.id,
                        failed,
                    });
                }
                Artifact::Read(file) => {
                    return Ok(Uploaded::Read {
                        bump: file.bump,
                        run: run.id,
                    });
                }
                Artifact::Unread(why) => {
                    return Ok(Uploaded::Unread(format!(
                        "the {floor} artifact of run {}: {why}",
                        run.id
                    )));
                }
            }
        }
        Ok(Uploaded::None(gone))
    }

    /// What the CI on `sha` says its release must bump.
    fn floor(&self, sha: &str, floor: &str) -> Result<Floored, Problem> {
        let runs = self.runs_on(sha)?;
        let gone = match self.uploaded(&runs, floor)? {
            Uploaded::Read { bump, run } => return Ok(Floored::Read { bump, run }),
            Uploaded::Unread(why) => return Ok(Floored::Missing(why)),
            Uploaded::None(gone) => gone,
        };
        let running: Vec<u64> = runs
            .iter()
            .filter(|run| run.ended().is_none())
            .map(|run| run.id)
            .collect();
        if !running.is_empty() {
            return Ok(Floored::Running(running));
        }
        let mut why = format!(
            "no successful run of the {} on {sha} uploaded one",
            runs.len()
        );
        if !gone.is_empty() {
            why = format!("{why} ({})", gone.join("; "));
        }
        Ok(Floored::Missing(why))
    }

    /// What the runs that test `commit` say, for a release of `paths`. The floor of a `source`
    /// that has not passed is not asked for.
    fn seen(&self, commit: &str, source: bool, floor: &str) -> Result<Seen, Problem> {
        let mut runs = self.runs_on(commit)?;
        runs.retain(Run::tests);
        let unsettled = unsettled(commit, &runs);
        let uploaded = if source && unsettled.is_some() {
            Uploaded::None(Vec::new())
        } else {
            self.uploaded(&runs, floor)?
        };
        Ok(Seen {
            unsettled,
            uploaded,
        })
    }

    /// A run's artifact `name`, one JSON file.
    fn artifact<T: for<'de> Deserialize<'de> + Serialize>(
        &self,
        run: u64,
        name: &str,
    ) -> Result<Artifact<T>, Problem> {
        let local = |e: std::io::Error| Problem::Forge(Failed::Other(e.to_string()));
        let dir = tempfile::tempdir().map_err(local)?;
        let to = dir.path().to_str().ok_or_else(|| {
            Problem::Forge(Failed::Other(
                "the temporary directory is not UTF-8".to_owned(),
            ))
        })?;
        let id = run.to_string();
        let args = [
            "run", "download", &id, "-R", self.repo, "-n", name, "-D", to,
        ];
        if let Err(failed) = forge::call(self.dir, Class::Local, &args) {
            let said = failed.to_string();
            // `gh` says so when the run has no artifact of that name, or it expired.
            let gone = said.contains("no valid artifacts") || said.contains("no artifact matches");
            if gone {
                return Ok(Artifact::Gone(said));
            }
            if Answer::of(&failed) == Answer::Refused {
                return Ok(Artifact::Refused(failed));
            }
            return Err(failed.into());
        }
        let mut files = Vec::new();
        let mut dirs = vec![dir.path().to_owned()];
        while let Some(next) = dirs.pop() {
            for entry in fs::read_dir(&next).map_err(local)? {
                let path = entry.map_err(local)?.path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        let [file] = files.as_slice() else {
            return Ok(Artifact::Unread(format!(
                "it holds {} files, not one JSON file",
                files.len()
            )));
        };
        let text = fs::read_to_string(file).map_err(local)?;
        Ok(match forge::read(&text, name) {
            Ok(read) => Artifact::Read(read),
            Err(e) => Artifact::Unread(e.to_string()),
        })
    }

    fn history(&self, tag: Option<&str>, cursor: Option<&str>) -> HistoryRead {
        let (owner, name) = self
            .repo
            .split_once('/')
            .ok_or_else(|| Problem::Repository(self.repo.to_owned()))?;
        let mut vars = vec![format!("owner={owner}"), format!("name={name}")];
        let (param, parent) = match tag {
            Some(tag) => {
                vars.push(format!("tag={tag}"));
                (", $tag: GitObjectID!", TAG_PARENT)
            }
            None => ("", ""),
        };
        let query = format!(
            "query=query ReleaseMerges($owner: String!, $name: String!{param}, \
            $cursor: String) {{ repository(owner: $owner, name: $name) {{ {parent} {MERGES}"
        );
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
        let parent = tag
            .and(repository.tag.as_ref())
            .and_then(Parented::first)
            .map(str::to_owned);
        let main = repository.main.ok_or(Problem::NoMain)?;
        Ok((parent, main.target.history))
    }

    /// Walks `main`'s first-parent line down from its head to the release's source, `tag` when
    /// the line has it and otherwise its parent. A commit counts as a card when it merged a pull
    /// request whose head branch counts for `s`, or ship landed it directly, and no later commit
    /// on the way reverted it. `known` keeps the commits read, for the next pass.
    fn line(
        &self,
        tag: Option<&str>,
        s: &Release,
        known: &mut BTreeMap<String, Node>,
        first: Option<HistoryRead>,
    ) -> Result<Line, Problem> {
        let unreached = || Problem::Unreached(tag.map(str::to_owned));
        let (parent, mut history) = first.unwrap_or_else(|| self.history(tag, None))?;
        let head = history.nodes.first().ok_or(Problem::NoMain)?.oid.clone();
        let mut at = Some(head.clone());
        let mut pages = 1;
        let mut commits = Vec::new();
        let mut reverted = Reverted::default();
        loop {
            known.extend(history.nodes.drain(..).map(|n| (n.oid.clone(), n)));
            while let Some(oid) = at.as_deref()
                && Some(oid) != tag
                && Some(oid) != parent.as_deref()
            {
                let Some(node) = known.get(oid) else {
                    break;
                };
                let card = reverted.stands(node)
                    && (node.merged().any(|branch| s.counts(branch))
                        || paths::landed(&node.message).is_some());
                commits.push(Commit {
                    oid: node.oid.clone(),
                    card,
                });
                at = node.parents.nodes.first().map(|next| next.oid.clone());
            }
            if at.as_deref() == tag || (at.is_some() && at == parent) {
                let walked: BTreeSet<&str> = commits.iter().map(|c| c.oid.as_str()).collect();
                known.retain(|oid, _| walked.contains(oid.as_str()));
                return Ok(Line {
                    head,
                    source: at,
                    commits,
                });
            }
            let cursor = match &history.page_info {
                PageInfo {
                    has_next_page: true,
                    end_cursor: Some(cursor),
                } if pages < PAGES => cursor.clone(),
                _ => return Err(unreached()),
            };
            (_, history) = self.history(tag, Some(&cursor))?;
            pages += 1;
        }
    }

    fn cut(
        &self,
        s: &Release,
        source: &str,
        version: Version,
        chart: Option<Version>,
    ) -> Result<(), Failed> {
        let version = version.to_string();
        let chart = chart.map(|v| v.to_string());
        let mut inputs = vec![("sha", source), ("version", &version)];
        if let Some(chart) = &chart {
            inputs.push(("chart_version", chart));
        }
        inputs.push(("publish_commit", "now"));
        self.dispatch(&s.workflow, &inputs)
    }

    fn dispatch(&self, workflow: &str, inputs: &[(&str, &str)]) -> Result<(), Failed> {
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

/// What `release.json` keeps for one release.
#[derive(Clone, Default, Deserialize, Serialize)]
struct Kept {
    repository: String,
    pending: Option<Pending>,
    #[serde(default)]
    flight: Option<Flight>,
    /// A completed publish whose tags may still appear on a later read.
    untagged: Option<Untagged>,
    /// The release stopped for the owner, while no newer one is tagged.
    #[serde(default)]
    held: Option<Held>,
    /// The newest attempts that ended, newest last.
    ended: Vec<Ended>,
    /// The commits since the newest release whose files a row with `paths` has read.
    #[serde(default)]
    touched: Option<Touched>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Untagged {
    run: u64,
    version: Option<Version>,
    source: String,
    chart: Option<Version>,
    commit: Option<String>,
}

/// What the loop asked for and saw of one attempt that the forge's reads may not carry, kept
/// until the attempt ends.
#[derive(Clone, Deserialize, Serialize)]
struct Flight {
    version: Version,
    source: String,
    chart: Option<Version>,
    #[serde(default)]
    sent: Option<Sent>,
    /// Once the tags agreed, a stale listing cannot turn this publish into an empty one.
    checking: Option<u64>,
    /// Each run for the tags that a re-run was seen to take, at the attempt its own read showed.
    #[serde(default)]
    attempts: BTreeMap<u64, u32>,
    /// Where the version of the loop's cut came from; none for a run it adopted.
    #[serde(default)]
    basis: Option<Basis>,
}

/// Older loops wrote an object for a sent publish and null for a preview.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Sent {
    Now,
    #[serde(untagged)]
    Legacy {
        commit: String,
        preview: u64,
    },
}

impl Flight {
    fn checking_jobs(&self) -> bool {
        // Older journals record only the retries.
        self.checking.is_some() || !self.attempts.is_empty()
    }

    fn expected_commit(&self) -> Option<&str> {
        match &self.sent {
            Some(Sent::Legacy { commit, .. }) => Some(commit),
            _ => None,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Ended {
    version: Version,
    source: String,
    ending: Ending,
    /// Where the version came from, for a release the loop cut.
    #[serde(default)]
    basis: Option<Basis>,
    /// The core and chart tags of a release, which the deploy reads.
    #[serde(default)]
    tags: Option<Tags>,
    /// The line the webhook has not taken yet.
    untold: Option<String>,
    /// When it ended, and why a failed one did.
    #[serde(default)]
    at: Option<u64>,
    #[serde(default)]
    why: Option<String>,
    /// The listed jobs passed for a newer tag the loop did not cut, so a failed one is over.
    #[serde(default)]
    superseded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Ending {
    Released,
    Failed,
}

/// `release.json` and what it holds.
struct Store<'a> {
    file: &'a mut state::File<Kept>,
    name: &'a str,
    kept: Kept,
    /// Asked just before a new release begins, since the reads that lead there are slow.
    interrupt: &'a mut Interrupt,
}

impl Kept {
    fn in_flight(&self) -> bool {
        self.pending.is_some() || self.flight.is_some()
    }

    /// The tags of the newest release that was ready: only a release ends with its tags.
    fn ready(&self) -> Option<&Tags> {
        self.ended.iter().rev().find_map(|e| e.tags.as_ref())
    }

    fn newest_chart(&self, prefix: &str) -> Option<Version> {
        self.ended
            .iter()
            .filter_map(|e| {
                let Tags::WithChart([_, tag]) = e.tags.as_ref()? else {
                    return None;
                };
                Version::parse(tag.strip_prefix(prefix)?)
            })
            .max()
    }
}

impl Store<'_> {
    fn save(&mut self) -> Result<(), Problem> {
        self.file
            .put(self.name, self.kept.clone())
            .map_err(|e| Problem::State(Box::new(e)))
    }

    fn follow(&mut self, attempt: &Attempt, tagged: bool) -> Result<bool, Problem> {
        if self
            .flight(attempt.version, attempt.source)
            .is_some_and(Flight::checking_jobs)
        {
            return Ok(true);
        }
        let failed = self
            .failed()
            .is_some_and(|e| attempt.of(e.version, &e.source));
        if let Some(last) = &mut self.kept.untagged {
            // A stale listing must not replace the source we are waiting to move past.
            if attempt.run.id <= last.run {
                return Ok(attempt.run.id == last.run && tagged);
            }
            // A manual retry can supply the missing tags. Keep the requested
            // chart and follow the newer run even across a restart between job reads.
            if tagged
                && last.source == attempt.source
                && (last.version == Some(attempt.version) || failed)
            {
                last.run = attempt.run.id;
                self.save()?;
                return Ok(true);
            }
        }
        // A later source can have released the same version an empty run tried.
        Ok(!self.kept.ended.iter().any(|e| {
            e.version == attempt.version
                && (e.source == attempt.source || e.ending == Ending::Released)
        }))
    }

    /// Keep counting, but remember which publish can still acquire its tags.
    fn untagged(
        &mut self,
        s: &Release,
        attempt: &Attempt,
        failure: Option<Failure>,
    ) -> Result<(), Problem> {
        let run = attempt.run.id;
        let source = attempt.source;
        if let Some(last) = &mut self.kept.untagged
            && (last.run == run || (last.version == Some(attempt.version) && last.source == source))
        {
            last.run = run;
            // The core tag is now visible but the chart is still missing.
            if self
                .failed()
                .is_some_and(|e| attempt.of(e.version, &e.source))
            {
                return Ok(());
            }
        } else {
            self.kept.untagged = Some(Untagged {
                run,
                version: Some(attempt.version),
                source: source.to_owned(),
                chart: self.kept.flight.as_ref().and_then(|f| f.chart),
                commit: self
                    .kept
                    .flight
                    .as_ref()
                    .and_then(Flight::expected_commit)
                    .map(str::to_owned),
            });
        }
        if let Some(why) = failure {
            return self.end(s, attempt.version, source, &Outcome::Failed(why));
        }
        tracing::info!(
            "cm run: release: {}: publish run {run} found nothing to release from {source}",
            s.repository
        );
        self.kept.flight = None;
        self.save()
    }

    fn flight(&self, version: Version, source: &str) -> Option<&Flight> {
        self.kept
            .flight
            .as_ref()
            .filter(|f| f.version == version && f.source == source)
    }

    /// The newest attempt, when it failed and no later version is out.
    fn failed(&self) -> Option<&Ended> {
        self.kept
            .ended
            .last()
            .filter(|e| e.ending == Ending::Failed && !e.superseded)
    }

    /// Adopt a manual publish when we start checking its jobs.
    fn track(&mut self, version: Version, source: &str) -> &mut Flight {
        self.kept.flight.get_or_insert_with(|| Flight {
            version,
            source: source.to_owned(),
            chart: None,
            sent: None,
            checking: None,
            attempts: BTreeMap::new(),
            basis: None,
        })
    }

    /// Keeps that a re-run of `run` took, reaching `attempt`; saved with the next save.
    fn seen(&mut self, version: Version, source: &str, run: u64, attempt: u32) {
        let kept = self.track(version, source).attempts.entry(run).or_default();
        *kept = (*kept).max(attempt);
    }

    /// Ends an attempt: logs its line, and keeps it for the webhook when there is one.
    fn end(
        &mut self,
        s: &Release,
        version: Version,
        source: &str,
        outcome: &Outcome,
    ) -> Result<(), Problem> {
        let line = Told {
            repo: &s.repository,
            version,
            source,
            outcome,
        }
        .to_string();
        tracing::info!("cm run: release: {line}");
        let basis = match self.flight(version, source) {
            Some(_) => self.kept.flight.take().and_then(|f| f.basis),
            None => None,
        };
        let told = s.tells(matches!(outcome, Outcome::Failed(_)));
        self.kept.ended.push(Ended {
            version,
            source: source.to_owned(),
            basis,
            ending: match outcome {
                Outcome::Released { .. } => Ending::Released,
                Outcome::Failed(_) => Ending::Failed,
            },
            tags: match outcome {
                Outcome::Released { tags, .. } => Some(tags.clone()),
                Outcome::Failed(_) => None,
            },
            untold: told.then_some(line),
            at: Some(now()),
            why: match outcome {
                Outcome::Released { .. } => None,
                Outcome::Failed(why) => Some(why.to_string()),
            },
            superseded: false,
        });
        let over = self.kept.ended.len().saturating_sub(ENDED);
        self.kept.ended.drain(..over);
        self.save()
    }

    /// Keeps `pending`, and `flight` when given, what the write asks for, then makes the write.
    /// A write the forge refused comes back as the failure it is; one with no clear answer stays
    /// pending until the forge shows it. One not made puts back the flight it replaced.
    fn write(
        &mut self,
        pending: Pending,
        flight: Option<Flight>,
        make: impl FnOnce() -> Result<(), Failed>,
    ) -> Result<Option<Failure>, Problem> {
        let write = pending.write;
        self.kept.pending = Some(pending);
        let replaced = flight.map(|f| self.kept.flight.replace(f));
        self.save()?;
        let Err(failed) = make() else {
            return Ok(None);
        };
        let answer = Answer::of(&failed);
        if answer == Answer::Unclear {
            return Err(Problem::Unanswered { write, failed });
        }
        self.kept.pending = None;
        if answer == Answer::Unmade
            && let Some(replaced) = replaced
        {
            // Not made: the next dispatch keeps its own.
            self.kept.flight = replaced;
        }
        self.save()?;
        match answer {
            Answer::Refused => Ok(Some(Failure::Rejected {
                write,
                why: failed.to_string(),
            })),
            Answer::Unmade | Answer::Unclear => Err(failed.into()),
        }
    }
}

/// Seconds since 1970; a clock before it reads as 1970, which only makes a wait look longer.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Keeps that the loop runs cm `running`, for every row whose deploy names its client. Called
/// before a pass starts a worker, so no version that started one is missed.
pub(super) fn ran(rows: &[Release], files: &mut state::Files, running: Version) {
    let Some(deploys) = &mut files.deploys else {
        return;
    };
    let names_client = |row: &&Release| {
        let deploy = row.deploy.as_ref();
        deploy.and_then(deploy::Settings::client_row).is_some()
    };
    for row in rows.iter().filter(names_client) {
        if let Err(error) = deploy::ran(deploys, &row.name, running) {
            tracing::info!("cm run: deploy: {}: {error}", row.repository);
        }
    }
}

/// One pass of the loop: which it is, counted from its start, how long it waits between them, and
/// the cm that makes it.
#[derive(Clone, Copy)]
pub(super) struct Tick {
    pub(super) pass: u64,
    pub(super) every: Duration,
    pub(super) running: Version,
}

/// Runs precede tags: a publish run seen finished has pushed its tags.
#[derive(Default)]
struct Initial {
    runs: Option<Vec<Run>>,
    core: BTreeMap<Version, Tag>,
    /// Consumed at the count, so even a failed read leaves the newest tag known.
    first: Option<HistoryRead>,
}

impl Initial {
    /// Only lightweight tags. A publish the loop could adopt can stop the row
    /// before history, so allow only older runs and the last ended attempt.
    fn idle_tag(&self, prefix: &str, ended: Option<(Version, String)>) -> Option<&str> {
        let (&newest, tag) = self.core.last_key_value()?;
        let mut named = self
            .runs
            .as_ref()?
            .iter()
            .filter_map(|run| Attempt::read(run, prefix));
        let idle = named.all(|n| {
            n.version < newest || ended.as_ref().is_some_and(|(v, source)| n.of(*v, source))
        });
        (idle && tag.object.kind == "commit").then_some(&tag.object.sha)
    }
}

impl Gh<'_> {
    fn initial(&self, workflow: &str, prefix: &str, generated: bool) -> Result<Initial, Problem> {
        let runs = match self.runs(workflow) {
            Ok(runs) => runs,
            // A new repository may have neither a workflow nor a first release.
            // Only a successful tag listing can establish that wait.
            Err(Unread::Failed(Failed::Other(why)))
                if generated && status(&why) == Some(404) && self.tags(prefix)?.is_empty() =>
            {
                return Ok(Initial::default());
            }
            Err(error) => return Err(error.into()),
        };
        let core = self.tags(prefix)?;
        Ok(Initial {
            runs: Some(runs),
            core,
            first: None,
        })
    }
}

type ReadTask = tokio::task::JoinHandle<Result<Initial, Problem>>;

/// The pass owns at most four rows, including the one it is acting on.
/// Deferred rows still take a slot: their writes matter to later reads too.
pub(super) struct Reads<'a> {
    remaining: std::slice::Iter<'a, Release>,
    queued: VecDeque<(&'a Release, Option<ReadTask>)>,
}

pub(super) struct Read<'a> {
    pub(super) release: &'a Release,
    evidence: Evidence,
}

enum Evidence {
    Deferred,
    AtTurn(Result<Initial, Problem>),
    Ahead(Result<Initial, Problem>),
}

impl<'a> Reads<'a> {
    pub(super) fn new(rows: &'a [Release]) -> Self {
        Self {
            remaining: rows.iter(),
            queued: VecDeque::new(),
        }
    }

    /// Take results in settings order. On a signal join what we started, leaving
    /// any further reads to the loop as it decides which rows may still run.
    pub(super) async fn next(
        &mut self,
        files: &state::Files,
        settled: &mut Settled,
        dir: &Path,
        interrupt: &mut Interrupt,
    ) -> Option<Read<'a>> {
        let halted = interrupt.halted().await;
        if !halted {
            while self.queued.len() < 4
                && let Some(row) = self.remaining.next()
            {
                // Skip before either a read ahead or the first synchronous read.
                // Keep the row in settings for deploy clients and in the last status.
                if settled.waiting(row, files) {
                    continue;
                }
                let dependent = self
                    .queued
                    .iter()
                    .any(|(earlier, _)| earlier.uses(&row.repository));
                // Read in-flight attempts at their turn. In particular a queued
                // list cannot prove a dispatch was missing after its deadline.
                let kept = files.releases.get(&row.name);
                let task =
                    (!self.queued.is_empty() && !dependent && !kept.is_some_and(Kept::in_flight))
                        .then(|| row.read_ahead(dir, kept));
                self.queued.push_back((row, task));
            }
        }
        let (release, task) = match self.queued.pop_front() {
            Some(slot) => slot,
            None => (self.remaining.next()?, None),
        };
        let evidence = match task {
            Some(task) => Evidence::Ahead(task.await.unwrap_or_else(|error| {
                Err(Problem::Forge(Failed::Other(format!(
                    "reading release: {error}"
                ))))
            })),
            None if halted => Evidence::Deferred,
            None => {
                let gh = Gh {
                    dir,
                    repo: &release.repository,
                };
                Evidence::AtTurn(gh.initial(
                    &release.workflow,
                    &release.tag_prefix,
                    release.generated,
                ))
            }
        };
        Some(Read { release, evidence })
    }
}

impl Release {
    fn client<'a>(&self, rows: &'a [Release]) -> Option<&'a Release> {
        let name = self.deploy.as_ref()?.client_row()?;
        rows.iter().find(|row| row.name == name)
    }

    fn uses(&self, repo: &str) -> bool {
        self.repository.eq_ignore_ascii_case(repo)
    }

    fn plain(&self, kept: Option<&Kept>) -> bool {
        !kept.is_some_and(|k| k.held.is_some())
            && !kept
                .and_then(|k| k.ended.last())
                .is_some_and(|e| e.ending == Ending::Failed)
    }

    fn read_ahead(&self, dir: &Path, kept: Option<&Kept>) -> ReadTask {
        let plain = self.plain(kept);
        let ended = kept
            .and_then(|k| k.ended.last())
            .map(|e| (e.version, e.source.clone()));
        let dir = dir.to_owned();
        let repo = self.repository.clone();
        let workflow = self.workflow.clone();
        let prefix = self.tag_prefix.clone();
        let generated = self.generated;
        tokio::task::spawn_blocking(move || {
            let gh = Gh {
                dir: &dir,
                repo: &repo,
            };
            let mut initial = gh.initial(&workflow, &prefix, generated)?;
            if plain && let Some(tag) = initial.idle_tag(&prefix, ended) {
                initial.first = Some(gh.history(Some(tag), None));
            }
            Ok(initial)
        })
    }
}

/// What the loop keeps between passes besides `release.json`: the history read and the
/// deploy's check in flight.
#[derive(Default)]
pub(super) struct Releaser {
    /// The commits of `main` since the newest release.
    known: BTreeMap<String, Node>,
    /// The commits above the source that showed no floor.
    above: Above,
    /// The newest version tagged, as last read.
    newest: Option<Version>,
    deployer: deploy::Deployer,
    quiet: Option<Passed>,
}

/// Where a pass left a row, and its versions as `X.Y.Z`.
#[derive(Clone)]
pub(super) struct Passed {
    /// Main as the full history read saw it, even if it moved after the batch query.
    pub(super) counted_zero: Option<String>,
    pub(super) row: Row,
    /// The newest version that is out, when one is known.
    pub(super) newest: Option<String>,
    /// The version that is live, when the row deploys and a deploy of it ended well.
    pub(super) live: Option<String>,
}

impl Releaser {
    /// One pass of the release: reads, at most one write, and a line in the log saying where it
    /// stopped. A finished release is logged once and posted to the webhook until it takes it.
    /// Once `interrupt` says to stop, it goes on with what is in flight and begins nothing.
    pub(super) async fn pass(
        &mut self,
        interrupt: &mut Interrupt,
        epoch: &Id,
        read: Read<'_>,
        dir: &Path,
        files: &mut state::Files,
    ) -> Passed {
        let settings = read.release;
        let repo = &settings.repository;
        let gh = Gh { dir, repo };
        let name = &settings.name;
        let kept = files.releases.get(name).cloned().unwrap_or_else(|| Kept {
            repository: repo.clone(),
            ..Kept::default()
        });
        let mut store = Store {
            file: &mut files.releases,
            name,
            kept,
            interrupt: &mut *interrupt,
        };
        // Known before the first read when an attempt is in flight.
        let pending = store.kept.pending.as_ref().map(|p| p.version);
        let mut version = pending.or(store.kept.flight.as_ref().map(|f| f.version));
        let step = self.step(read, &gh, &mut store, &mut version).await;
        let counted_zero = match &step {
            Ok(Step::Counting { cards: 0, head, .. }) if settings.plain(Some(&store.kept)) => {
                Some(head.clone())
            }
            _ => None,
        };
        let stood = match step {
            Ok(mut step) => {
                if let Step::Held(held) = &step
                    && held.card.is_none()
                {
                    step = Step::Held(owner(epoch, settings, &mut store, held.clone()).await);
                }
                tracing::info!("cm run: release: {repo}: {step}");
                step.stood()
            }
            Err(problem) => {
                tracing::info!("cm run: release: {repo}: {problem}");
                problem.stood()
            }
        };
        tell(settings, &mut store).await;
        let release = Report {
            failed: Vec::from_iter(store.failed().map(|e| stuck::Failed {
                version: e.version.to_string(),
                what: e.why.clone().unwrap_or_else(|| "it failed".to_owned()),
                at: e.at,
            })),
            waits: None,
            stood,
            version: version.map(|v| v.to_string()),
        };
        let kept = store.kept;
        let ended = kept.ended.last().and_then(|e| e.at);
        let ready = || Some(settings.bare(kept.ready()?.core()).to_owned());
        let tagged = self.newest.map(|v| v.to_string()).or_else(ready);
        let passed = Passed {
            counted_zero,
            row: Row {
                release,
                deploy: None,
                ended,
            },
            newest: tagged,
            live: None,
        };
        self.quiet = passed.counted_zero.is_some().then(|| passed.clone());
        passed
    }

    /// Whether a deploy's check was asked and has no answer yet.
    pub(super) fn asking(&self) -> bool {
        self.deployer.asking()
    }

    /// Whether a deploy's check was asked and no pass has kept how it ended.
    pub(super) fn unheard(&self) -> bool {
        self.deployer.unheard()
    }

    /// `version` is set to the one the step is about, once there is one.
    async fn step(
        &mut self,
        read: Read<'_>,
        gh: &Gh<'_>,
        store: &mut Store<'_>,
        version: &mut Option<Version>,
    ) -> Result<Step, Problem> {
        let s = read.release;
        let mut evidence = read.evidence;
        let floor = s.floor();
        let (newest, charted, source, basis) = loop {
            if !store.kept.in_flight() && store.interrupt.halted().await {
                return Ok(Step::Stopping);
            }
            let ahead = matches!(evidence, Evidence::Ahead(_));
            let Initial { runs, core, first } = match evidence {
                Evidence::Ahead(result) | Evidence::AtTurn(result) => result?,
                Evidence::Deferred => gh.initial(&s.workflow, &s.tag_prefix, s.generated)?,
            };
            // When rechecking, read runs and then tags again at this row’s turn.
            evidence = Evidence::Deferred;
            let newest = core.keys().next_back().copied();
            // Counting from an older tag (or the root) could dispatch a release twice.
            if let Some(released) = store
                .kept
                .ended
                .iter()
                .filter(|e| e.ending == Ending::Released)
                .map(|e| e.version)
                .max()
                && newest < Some(released)
            {
                self.newest = Some(released);
                *version = Some(released);
                return Ok(Step::MissingRelease(released));
            }
            self.newest = newest;
            let Some(runs) = runs else {
                return Ok(Step::First);
            };
            let chart = match &s.chart_tag_prefix {
                Some(prefix) => gh.tags(prefix)?,
                None => BTreeMap::new(),
            };
            let charted = chart.keys().next_back().copied();
            if let Some(prefix) = &s.chart_tag_prefix
                && let Some(released) = store.kept.newest_chart(prefix)
                && charted < Some(released)
            {
                return Ok(Step::MissingChart(released));
            }
            let named: Vec<_> = runs
                .iter()
                .filter_map(|run| Attempt::read(run, &s.tag_prefix))
                .collect();
            if let Some(step) = reconcile(s, gh, store, &named, &core)? {
                return Ok(step);
            }
            match &store.kept.held {
                Some(held) if newest > Some(held.after) || s.bump.is_some() => {
                    store.kept.held = None;
                    store.save()?;
                }
                Some(held) => return Ok(Step::Held(held.clone())),
                None => {}
            }
            // A newer manual run cannot replace a dispatch already in flight.
            let attempt = match &store.kept.flight {
                Some(f) => {
                    let listed = named
                        .iter()
                        .filter(|n| n.of(f.version, &f.source))
                        .filter(|n| f.checking.is_none_or(|run| n.run.id >= run))
                        .max_by_key(|n| n.run.id);
                    if listed.is_none() {
                        return Ok(Step::Missing {
                            version: f.version,
                            source: f.source.clone(),
                        });
                    }
                    listed
                }
                None if store.interrupt.halted().await => None,
                None => named
                    .iter()
                    .filter(|n| match newest {
                        None => n.version == FIRST,
                        Some(v) => [v, v.next_patch(), v.next_minor()].contains(&n.version),
                    })
                    .max_by_key(|n| n.run.id),
            };
            let mut missing_tag = false;
            if let Some(attempt) = attempt
                && store.follow(attempt, core.contains_key(&attempt.version))?
            {
                *version = Some(attempt.version);
                match progress(s, gh, store, attempt, &core, &chart)? {
                    Progress::Step(step) => return Ok(step),
                    Progress::Done(outcome) => {
                        store.kept.untagged = None;
                        store.end(s, attempt.version, attempt.source, &outcome)?;
                    }
                    Progress::Untagged(failure) => {
                        missing_tag = !core.contains_key(&attempt.version);
                        store.untagged(s, attempt, failure)?;
                    }
                }
            }
            *version = None;
            if store.interrupt.halted().await {
                return Ok(Step::Stopping);
            }
            if let Some(failed) = store.failed().map(|e| e.version)
                && later_released(s, gh, failed, &core, &chart)?
                && let Some(last) = store.kept.ended.last_mut()
            {
                last.superseded = true;
                store.save()?;
            }
            let newest_tag = core.values().next_back();
            let tag = newest_tag.map(|tag| gh.peel(&tag.object)).transpose()?;
            let line = gh.line(tag.as_deref(), s, &mut self.known, first)?;
            // The commit to release, then with `paths` those above it, where its floor may be.
            let head = &line.head;
            let (cards, from) = match &s.paths {
                Some(paths) => {
                    let mut touched =
                        Touched::kept(store.kept.touched.take(), paths, &line.commits);
                    let read = touched.len();
                    let selected = touched.select(gh, &line.commits);
                    let more = touched.len() > read;
                    store.kept.touched = Some(touched);
                    // Kept even when a later read failed: no commit's files are read twice.
                    if more {
                        store.save()?;
                    }
                    let selected = selected?;
                    (selected.cards, selected.from)
                }
                None => {
                    let cards = line.commits.iter().filter(|c| c.card).count();
                    (cards, vec![head.clone()])
                }
            };
            let source = from.first();
            if let Some(failed) = store
                .kept
                .ended
                .iter()
                .rev()
                .find(|e| Some(&e.source) == source)
                && failed.ending == Ending::Failed
            {
                return Ok(Step::Blocked {
                    version: failed.version,
                    source: failed.source.clone(),
                });
            }
            let untagged = store.kept.untagged.as_ref().map(|last| &last.source);
            // A merge may have landed during a publish. Give its tag another
            // pass to appear before reusing the version for that newer source.
            let source = match source {
                Some(source)
                    if !missing_tag
                        && cards >= s.every.get() as usize
                        && untagged != Some(source) =>
                {
                    source.clone()
                }
                _ => {
                    return Ok(Step::Counting {
                        head: head.clone(),
                        cards,
                        every: s.every,
                        since: newest_tag
                            .zip(line.source)
                            .map(|(tag, source)| (tag.name.clone(), source)),
                    });
                }
            };
            // A queued list cannot rule out a publish started by hand. Only
            // rows ready to cut need a fresh count from the latest tags.
            if ahead {
                continue;
            }
            let basis = if let Some(bump) = s.bump {
                Basis::Settings { bump }
            } else if s.paths.is_some() {
                let read = |commit: &str| gh.seen(commit, commit == source, floor);
                match self.above.floor(&from, now(), read)? {
                    Ok(basis) => basis,
                    Err(why) => {
                        return Ok(Step::Unfloored {
                            floor: floor.to_owned(),
                            source,
                            why,
                        });
                    }
                }
            } else {
                match gh.floor(&source, floor)? {
                    Floored::Running(runs) => {
                        return Ok(Step::Checking {
                            floor: floor.to_owned(),
                            source,
                            runs,
                        });
                    }
                    Floored::Read { bump, run } => Basis::Floor { bump, run },
                    Floored::Missing(why) => Basis::Fallback { why },
                }
            };
            // Counting to the root and checking CI can take long enough for a
            // maintainer to start or tag the first release. Follow it if so.
            if newest.is_none() {
                let current = gh.initial(&s.workflow, &s.tag_prefix, s.generated)?;
                let started = current.runs.as_ref().is_none_or(|runs| {
                    runs.iter()
                        .filter_map(|run| Attempt::read(run, &s.tag_prefix))
                        .any(|n| {
                            n.version == FIRST && attempt.is_none_or(|old| n.run.id > old.run.id)
                        })
                });
                if !current.core.is_empty() || started {
                    evidence = Evidence::AtTurn(Ok(current));
                    continue;
                }
            }
            break (newest, charted, source, basis);
        };
        let next = if let Some(newest) = newest {
            match basis.after(newest) {
                Choice::Release(next) => next,
                Choice::Owner(run) => {
                    let held = Held {
                        floor: floor.to_owned(),
                        after: newest,
                        source,
                        run,
                        card: None,
                    };
                    store.kept.held = Some(held.clone());
                    store.save()?;
                    return Ok(Step::Held(held));
                }
            }
        } else {
            FIRST
        };
        if store.interrupt.halted().await {
            return Ok(Step::Stopping);
        }
        *version = Some(next);
        let chart_next = s
            .chart_tag_prefix
            .as_ref()
            .map(|_| charted.map_or(FIRST, Version::next_patch));
        let pending = Pending {
            write: Write::Dispatch(Kind::Publish),
            version: next,
            source: source.clone(),
            at: now(),
        };
        let flight = Flight {
            version: next,
            source: source.clone(),
            chart: chart_next,
            sent: Some(Sent::Now),
            checking: None,
            attempts: BTreeMap::new(),
            basis: Some(basis.clone()),
        };
        if let Some(failure) = store.write(pending, Some(flight), || {
            gh.cut(s, &source, next, chart_next)
        })? {
            store.end(s, next, &source, &Outcome::Failed(failure))?;
            return Ok(Step::Blocked {
                version: next,
                source,
            });
        }
        Ok(Step::Cut {
            version: next,
            chart: chart_next,
            source,
            basis: basis.describe(floor),
        })
    }
}

/// Once the publish ends, its tag decides whether there is a release to follow.
fn progress(
    s: &Release,
    gh: &Gh<'_>,
    store: &mut Store<'_>,
    attempt: &Attempt<'_>,
    core: &BTreeMap<Version, Tag>,
    chart: &BTreeMap<Version, Tag>,
) -> Result<Progress, Problem> {
    let failed = |failure| Ok(Progress::Untagged(Some(failure)));
    let version = attempt.version;
    let run = attempt.run.id;
    let Some(conclusion) = attempt.run.ended() else {
        return Ok(Progress::Step(Step::Running { version, run }));
    };
    let flight = store.flight(version, attempt.source);
    let checking = flight.is_some_and(Flight::checking_jobs);
    let waiting = || Ok(Progress::Step(Step::WaitingTags(run)));
    let Some(tag) = core.get(&version) else {
        if checking {
            return waiting();
        }
        return if conclusion == "success" {
            Ok(Progress::Untagged(None))
        } else {
            failed(Failure::Refused {
                run,
                conclusion: conclusion.to_owned(),
            })
        };
    };
    let last = store.kept.untagged.as_ref().filter(|last| last.run == run);
    if let Some(sent) = flight
        .and_then(Flight::expected_commit)
        .or_else(|| last.and_then(|last| last.commit.as_deref()))
        && let commit = gh.peel(&tag.object)?
        && commit != sent
    {
        return Ok(Progress::Done(Outcome::Failed(Failure::WrongCommit {
            tag: tag.name.clone(),
            commit,
            sent: sent.to_owned(),
        })));
    }
    let (tags, chart_version) = if let Some(prefix) = &s.chart_tag_prefix {
        // For a manual publish, the chart at the same commit is the evidence.
        let asked = flight
            .and_then(|f| f.chart)
            .or_else(|| last.and_then(|last| last.chart))
            .or_else(|| chart.keys().next_back().copied());
        let Some(other) = asked.and_then(|v| chart.get(&v)) else {
            if checking {
                return waiting();
            }
            return failed(Failure::MissingChart(format!(
                "{prefix}{}",
                asked.unwrap_or(FIRST)
            )));
        };
        let wanted = gh.peel(&tag.object)?;
        let commit = gh.peel(&other.object)?;
        if commit != wanted {
            if checking {
                return waiting();
            }
            return failed(Failure::Elsewhere {
                tag: other.name.clone(),
                commit,
                core: tag.name.clone(),
                wanted,
            });
        }
        (
            Tags::WithChart([tag.name.clone(), other.name.clone()]),
            asked,
        )
    } else {
        (Tags::Core([tag.name.clone()]), None)
    };
    if flight.and_then(|f| f.checking) != Some(run) {
        let flight = store.track(version, attempt.source);
        flight.checking = Some(run);
        flight.chart = chart_version;
        store.save()?;
    }
    ready(s, gh, store, attempt, tags)
}

/// Whether a version after `failed` was released without the loop: a later tag for which every
/// listed job passed, whoever pushed it. A tag alone is not a release.
fn later_released(
    s: &Release,
    gh: &Gh,
    failed: Version,
    core: &BTreeMap<Version, Tag>,
    chart: &BTreeMap<Version, Tag>,
) -> Result<bool, Problem> {
    for (_, tag) in core.range(failed..).filter(|(v, _)| **v > failed).rev() {
        let mut tags = vec![&tag.name];
        // A release tags its chart at the same commit.
        if let Some((_, chart)) = chart.last_key_value()
            && gh.peel(&chart.object)? == gh.peel(&tag.object)?
        {
            tags.push(&chart.name);
        }
        let mut runs = BTreeSet::new();
        for tag in tags {
            runs.extend(gh.tag_runs(tag)?.into_iter().map(|run| run.id));
        }
        let mut jobs = Vec::new();
        for run in &runs {
            jobs.extend(gh.jobs(*run)?);
        }
        let passed = |name: &String| {
            let mut ended = jobs.iter().filter(|job| job.name == *name).peekable();
            ended.peek().is_some() && ended.all(|job| job.conclusion.as_deref() == Some("success"))
        };
        if !runs.is_empty() && s.jobs.iter().all(passed) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What on `commit` has not passed, of the `runs` that test it: those still going, else red
/// ones. A run that ended neither way, such as one a later push cancelled, only gives no floor.
fn unsettled(commit: &str, runs: &[Run]) -> Option<Unfloored> {
    let going: Vec<u64> = runs
        .iter()
        .filter(|run| run.ended().is_none())
        .map(|run| run.id)
        .collect();
    let commit = commit.to_owned();
    if !going.is_empty() {
        return Some(Unfloored::Going {
            commit,
            runs: going,
        });
    }
    let red: Vec<String> = runs
        .iter()
        .filter_map(|run| {
            let ended = run.ended()?;
            matches!(ended, "failure" | "timed_out" | "startup_failure")
                .then(|| format!("run {} ended {ended}", run.id))
        })
        .collect();
    (!red.is_empty()).then_some(Unfloored::Red { commit, runs: red })
}

/// Settles the write `release.json` holds: done once the forge shows it, failed once it has
/// waited [`UNSEEN`], and otherwise the step to wait in.
fn reconcile(
    s: &Release,
    gh: &Gh,
    store: &mut Store<'_>,
    named: &[Attempt],
    core: &BTreeMap<Version, Tag>,
) -> Result<Option<Step>, Problem> {
    // Drop an old preview before counting again. Keep publishes and job retries,
    // including retries on releases an older loop adopted.
    let preview = match store.kept.pending.as_ref().map(|p| p.write) {
        Some(Write::Dispatch(Kind::Preview)) => true,
        Some(_) => false,
        None => store
            .kept
            .flight
            .as_ref()
            .is_some_and(|f| f.sent.is_none() && !f.checking_jobs()),
    };
    if preview {
        store.kept.pending = None;
        // A matching publish already tagged during the upgrade still has
        // to satisfy the chart request in the old journal.
        if let Some(f) = &mut store.kept.flight
            && core.contains_key(&f.version)
            && named.iter().any(|n| n.of(f.version, &f.source))
        {
            f.sent = Some(Sent::Now);
        } else {
            store.kept.flight = None;
        }
        store.save()?;
    }
    let Some(pending) = store.kept.pending.clone() else {
        return Ok(None);
    };
    let shown = match pending.write {
        Write::Dispatch(_) => named.iter().any(|n| n.of(pending.version, &pending.source)),
        Write::Rerun { run, attempt } => {
            let read = gh.run(run)?.run_attempt;
            let took = read > attempt;
            if took {
                store.seen(pending.version, &pending.source, run, read);
            }
            took
        }
    };
    let waited = now().saturating_sub(pending.at);
    if !shown && waited < UNSEEN.as_secs() {
        return Ok(Some(Step::Unlisted(pending)));
    }
    store.kept.pending = None;
    if shown {
        store.save()?;
    } else {
        // A job retry already had its tags. Once it times out, the late-tag
        // exception must not reopen it and send the same retry again.
        if matches!(pending.write, Write::Rerun { .. }) {
            store.kept.untagged = None;
        }
        let failure = Failure::Unseen {
            write: pending.write,
            minutes: waited / 60,
        };
        store.end(
            s,
            pending.version,
            &pending.source,
            &Outcome::Failed(failure),
        )?;
    }
    Ok(None)
}

/// Whether the listed jobs in the runs for the new tags all succeeded, re-running a failed
/// one at most twice.
fn ready(
    s: &Release,
    gh: &Gh,
    store: &mut Store<'_>,
    attempt: &Attempt,
    tags: Tags,
) -> Result<Progress, Problem> {
    let mut runs = BTreeMap::new();
    for tag in tags.names() {
        runs.extend(gh.tag_runs(tag)?.into_iter().map(|run| (run.id, run)));
    }
    if runs.is_empty() {
        return Ok(Progress::Step(Step::NoTagRuns(tags)));
    }
    let seen = store
        .flight(attempt.version, attempt.source)
        .map(|f| &f.attempts);
    if let Some(behind) = runs.values().find_map(|run| {
        let seen = *seen?.get(&run.id)?;
        (run.run_attempt < seen).then_some(Step::Behind {
            run: run.id,
            listed: run.run_attempt,
            seen,
        })
    }) {
        return Ok(Progress::Step(behind));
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
            unpassed,
        })));
    }
    if let Some((_, run)) = red.first() {
        let jobs = in_run(run.id);
        if run.ended().is_none() {
            return Ok(Progress::Step(Step::Busy { run: run.id, jobs }));
        }
        let pending = Pending {
            write: Write::Rerun {
                run: run.id,
                attempt: run.run_attempt,
            },
            version: attempt.version,
            source: attempt.source.to_owned(),
            at: now(),
        };
        if let Some(failure) = store.write(pending, None, || gh.rerun(run.id))? {
            return Ok(Progress::Done(Outcome::Failed(failure)));
        }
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

/// Files the owner card for a held release and keeps that it did; one not filed is tried again
/// next pass. The held release, with its card once filed.
async fn owner(epoch: &Id, s: &Release, store: &mut Store<'_>, mut held: Held) -> Held {
    let repo = &s.repository;
    match file_owner_card(epoch, s, &held).await {
        Ok(card) => {
            held.card = Some(card.to_string());
            store.kept.held = Some(held.clone());
            if let Err(problem) = store.save() {
                tracing::info!("cm run: release: {repo}: {problem}");
            }
        }
        Err(error) => tracing::info!(
            "cm run: release: {repo}: the owner card for the release after {} was not filed, \
             trying again next pass: {error}",
            held.after
        ),
    }
    held
}

/// The owner card for a held release.
async fn file_owner_card(epoch: &Id, s: &Release, held: &Held) -> Result<Id, Error> {
    let card: Id = format!("release-{}-after-{}-is-major", s.name, held.after)
        .parse()
        .map_err(Error::Input)?;
    let (repo, after, source, run) = (&s.repository, held.after, &held.source, held.run);
    let floor = &held.floor;
    let tag = format!("{}{after}", s.tag_prefix);
    let text = format!(
        "+++\ntitle = \"Choose the version of {repo}'s release after {tag}\"\nrepo = \"{repo}\"\n\
         classes = [\"owner-question\"]\n+++\n\n\
         The release loop did not cut a release of {repo} after {tag}. The {floor} that CI run \
         {run} uploaded for {source} says `major`, and from 1.0 on a major version is the \
         owner's call.\n\n\
         No release of {repo} is cut until a release newer than {tag} is tagged: tag one by \
         hand, and the loop counts from it.\n"
    );
    file_card(epoch, s, card, &text).await
}

/// Writes `text`, headed as the card it is filed as, in `owner_cards` as the owner card
/// `card`'s file, pushes it to its repository's `main` and creates the card on the `disputes`
/// lane.
async fn file_card(epoch: &Id, s: &Release, card: Id, text: &str) -> Result<Id, Error> {
    let folder = s.owner_cards.as_ref().ok_or_else(|| {
        Error::Input(format!(
            "[release.{}] names no owner_cards folder to write the card in",
            s.name
        ))
    })?;
    // The client first: without a plan token, nothing is written or pushed.
    let plan = with(epoch, "plan")?;
    let file = folder.join(format!("{card}.md"));
    write_new(&file, &headed(epoch, &card, text))?;
    let draft = git::Draft::read(&file)?;
    let body = types::CardBody {
        file: git::publish(&draft)?,
        follows: None,
        lane: crate::lanes::DISPUTES.to_owned(),
    };
    call!(plan, create_card, epoch.as_str(), card.as_str(), &body)?;
    Ok(card)
}

/// `text` with the header lines every card needs and the loop's owner cards share, right under
/// its opening `+++`: the `name` it is filed under, and that it relies on nothing. Written when
/// the card is filed, so one an older cm left queued gets them too.
fn headed(epoch: &Id, card: &Id, text: &str) -> String {
    let name = card_name(epoch, card.as_str());
    text.replacen(
        "+++\n",
        &format!("+++\nname = \"{name}\"\nrelies_on = []\n"),
        1,
    )
}

/// Creates `file` holding `text`. A file already there is taken only when it is a regular file
/// holding the same text, as a pass that was cut short leaves it; any other is left untouched.
fn write_new(file: &Path, text: &str) -> Result<(), Error> {
    let io = |e| Error::io(file, e);
    match fs::File::create_new(file) {
        Ok(mut made) => {
            if let Err(e) = made
                .write_all(text.as_bytes())
                .and_then(|()| made.sync_all())
            {
                // Ours, made just now: a retry writes it whole.
                drop(made);
                if let Err(removed) = fs::remove_file(file) {
                    tracing::info!("cm run: release: {}: {removed}", file.display());
                }
                return Err(io(e));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let regular = fs::symlink_metadata(file).map_err(io)?.is_file();
            if regular && fs::read(file).map_err(io)? == text.as_bytes() {
                return Ok(());
            }
            Err(Error::Input(format!(
                "{} is already there with other content; left as it is",
                file.display()
            )))
        }
        Err(e) => Err(io(e)),
    }
}

/// Posts each ended attempt's line the webhook has not taken yet; one it refuses is tried
/// again next pass.
async fn tell(settings: &Release, store: &mut Store<'_>) {
    let repo = &settings.repository;
    let mut changed = false;
    for ended in &mut store.kept.ended {
        let Some(line) = &ended.untold else {
            continue;
        };
        if let Some(file) = &settings.webhook_file
            && let Err(why) = post(file, line).await
        {
            tracing::info!(
                "cm run: release: {repo}: the webhook was not told, trying again next pass: {why}"
            );
            continue;
        }
        ended.untold = None;
        changed = true;
    }
    if changed && let Err(problem) = store.save() {
        tracing::info!("cm run: release: {repo}: {problem}");
    }
}

/// Posts `line` to the Slack incoming webhook whose address `file` holds. The address is a
/// secret: no error names it. The line can come from a journal that an older cm wrote.
async fn post(file: &Path, line: &str) -> Result<(), String> {
    let url = fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let http = reqwest::Client::builder()
        .user_agent(concat!("cm/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.without_url().to_string())?;
    http.post(url.trim())
        .json(&serde_json::json!({ "text": git::unsigned(line) }))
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
            event: None,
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
    fn the_floor_gives_the_version_and_a_major_from_1_0_is_the_owners() {
        let floor = |bump| Basis::Floor { bump, run: 7 };
        let fixed = |bump| Basis::Settings { bump };
        let fallback = Basis::Fallback {
            why: "none".to_owned(),
        };
        let release = |text| Choice::Release(Version::parse(text).unwrap());
        for (newest, basis, choice) in [
            ("0.122.3", floor(Bump::Patch), release("0.122.4")),
            ("0.122.3", floor(Bump::Minor), release("0.123.0")),
            ("0.122.3", floor(Bump::Major), release("0.123.0")),
            ("0.122.3", fallback.clone(), release("0.123.0")),
            ("1.4.2", floor(Bump::Patch), release("1.4.3")),
            ("1.4.2", floor(Bump::Minor), release("1.5.0")),
            ("1.4.2", floor(Bump::Major), Choice::Owner(7)),
            ("1.4.2", fallback.clone(), release("1.5.0")),
            ("1.4.2", fixed(Fixed::Patch), release("1.4.3")),
            ("1.4.2", fixed(Fixed::Minor), release("1.5.0")),
        ] {
            let newest = Version::parse(newest).unwrap();
            assert_eq!(basis.after(newest), choice, "{newest} {basis:?}");
        }
    }

    #[test]
    fn a_publish_title_gives_version_and_source() {
        let sha = "a".repeat(40);
        let publish = run(1, &format!("Release v0.123.0 (chart 1.4.1) publish {sha}"));
        let named = Attempt::read(&publish, "v").unwrap();
        assert_eq!(
            (named.version.to_string(), named.source),
            ("0.123.0".to_owned(), sha.as_str())
        );
        for title in [
            format!("Release 0.123.0 {sha}"),
            format!("Release 0.123.0 preview {sha}"),
            "Release 0.123.0 publish abc123".to_owned(),
        ] {
            assert!(Attempt::read(&run(2, &title), "v").is_none(), "{title}");
        }
    }
}
