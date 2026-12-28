//! One named release in the loop: once `every` cards have landed on its `main` since the newest
//! release, of those that change its `paths` if it has them, it cuts the next one through the
//! repository's dispatch workflow, a preview and then a publish. Nobody chooses when, which
//! version or whether: the version is the bump the CI on the released commit says it needs, its
//! configured floor. A row that sets `bump` takes that one always, and waits for no CI.
//!
//! Each check reads where the release stands back from the forge: the workflow's runs, whose
//! run-name carries the version, the source SHA and `preview` or `publish`, the tags, and the
//! runs for the tags. It makes at most one write, a dispatch or a re-run, and returns; waits
//! are passes. `release.json` in the state directory keeps what the forge cannot tell: a write
//! made that it does not show yet, recorded before it is made so no loop makes it twice, what
//! the attempt in flight asked for and saw that the forge's reads may not carry, and the
//! attempts that ended, with any line the webhook has not taken yet.

use std::collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry};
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
mod paths;
mod state;
mod turn;

use above::{Above, Seen};
use paths::{Paths, Touched};
pub(super) use state::{PrepareError, prepare};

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
/// The artifact a CI run on a commit uploads with the least bump a release of it needs.
const FLOOR: &str = "semver-floor";
/// A failed listed job is re-run at most this many times: a third attempt that fails ends it.
const RERUNS: u32 = 2;
/// The newest dispatches of the workflow, where any release in flight is.
const RUNS: &str = "50";
/// A write with no clear answer that the forge still does not show after this long ends its
/// attempt as failed.
const UNSEEN: Duration = Duration::from_secs(30 * 60);
/// The ended attempts `release.json` keeps.
const ENDED: usize = 20;
/// Pages of `main`'s history, 100 commits each, searched in one pass for the newest release's
/// source. The commits read stay in memory, so a pass after the first reads only the new ones.
const PAGES: usize = 100;
const MERGES: &str = "query ReleaseMerges($owner: String!, $name: String!, $tag: GitObjectID!, \
$cursor: String) { repository(owner: $owner, name: $name) { tag: object(oid: $tag) { ... on Commit { \
parents(first: 1) { nodes { oid } } } } main: ref(qualifiedName: \"refs/heads/main\") { target { \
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

fn settings(table: Settings, problems: &mut Vec<String>) -> Vec<Release> {
    if table.is_empty() || table.values().any(|v| !v.is_table()) {
        problems.push("Move the bare [release] table under [release.<name>].".to_owned());
        return Vec::new();
    }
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
    fn latest(named: &[Named<'a>], versions: &[Version]) -> Option<Self> {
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
        Self::of(named, newest.version, newest.source, None)
    }

    /// The try at `version` from `source`, once a preview of it is listed: preview run `bound`
    /// when given, else the newest.
    fn of(named: &[Named<'a>], version: Version, source: &str, bound: Option<u64>) -> Option<Self> {
        let last = |kind| {
            named
                .iter()
                .filter(|n| n.kind == kind && n.of(version, source))
                .filter(|n| kind == Kind::Publish || bound.is_none_or(|id| n.run.id == id))
                .max_by_key(|n| n.run.id)
        };
        let preview = last(Kind::Preview)?;
        Some(Self {
            version,
            source: preview.source,
            preview: preview.run,
            publish: last(Kind::Publish).map(|n| n.run),
        })
    }
}

/// What the preview run uploaded as `release-preview`: one JSON file.
#[derive(Deserialize, Serialize, Clone)]
struct Preview {
    version: String,
    // Workflows without a chart may omit this or supply an unrelated extra key.
    // Only a chart release interprets the value as a version.
    chart_version: Option<serde_json::Value>,
    source: String,
    commit: String,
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
            Self::Dispatch(kind) => write!(f, "the {kind} dispatch"),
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

/// A field of the preview's artifact.
#[derive(Clone, Copy)]
enum Field {
    Version,
    Source,
    ChartVersion,
    Commit,
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Version => "version",
            Self::Source => "source",
            Self::ChartVersion => "chart_version",
            Self::Commit => "commit",
        })
    }
}

enum Failure {
    Refused {
        kind: Kind,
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
    /// The preview's artifact is gone or does not read.
    Artifact {
        run: u64,
        why: String,
    },
    /// The preview's artifact names another value than the one asked for.
    Uploaded {
        run: u64,
        field: Field,
        found: String,
        wanted: String,
    },
    /// The publish run succeeded and the tag is not there.
    Untagged {
        run: u64,
        tag: String,
    },
    /// The tag comes to another commit than the one it should be at.
    Elsewhere {
        tag: String,
        commit: String,
        wanted: Wanted,
    },
    TagsExist(Vec<String>),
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
            Self::Refused {
                kind,
                run,
                conclusion,
            } => write!(f, "the {kind} run {run} ended {conclusion}"),
            Self::Rejected { write, why } => write!(f, "the forge refused {write}: {why}"),
            Self::Unseen { write, minutes } => write!(
                f,
                "{write} got no clear answer, and the forge did not show it in {minutes} minutes"
            ),
            Self::Artifact { run, why } => {
                write!(f, "the {ARTIFACT} artifact of run {run}: {why}")
            }
            Self::Uploaded {
                run,
                field,
                found,
                wanted,
            } => write!(
                f,
                "the preview run {run} uploaded {field} {found:?}, not {wanted}"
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
                wanted,
            } => write!(f, "{tag} is at {commit}, not {wanted}"),
            Self::TagsExist(tags) => write!(f, "{} already exist", tags.join(" and ")),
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

/// The commit the tags must be at.
enum Wanted {
    /// The newest preview's, for a publish the loop did not dispatch.
    Preview(String),
    /// The one the loop's publish dispatch sent.
    Sent(String),
}

impl Wanted {
    fn commit(&self) -> &str {
        match self {
            Self::Preview(commit) | Self::Sent(commit) => commit,
        }
    }
}

impl fmt::Display for Wanted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Preview(commit) => write!(f, "the preview's commit {commit}"),
            Self::Sent(commit) => write!(f, "the commit the publish dispatch sent {commit}"),
        }
    }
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
    /// Nothing is in flight, and a loop told to stop begins nothing.
    Stopping,
    Unlisted(Pending),
    Running {
        kind: Kind,
        version: Version,
        run: u64,
    },
    Dispatched {
        kind: Kind,
        version: Version,
        chart: Option<Version>,
        source: String,
    },
    /// The preview of a new release dispatched, and where its version came from.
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
    /// The attempt in flight, which `release.json` keeps, has no run of this kind in the runs
    /// listed: its preview, or the publish the loop dispatched.
    Missing {
        kind: Kind,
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
            Self::Stopping => {
                f.write_str("this loop is stopping, so the next one begins a release")
            }
            Self::Unlisted(pending) => write!(
                f,
                "made {} of {} from {}, and the forge does not show it yet",
                pending.write, pending.version, pending.source
            ),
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
                "dispatched the {kind} of {version}{} from {source}",
                chart_label(*chart)
            ),
            Self::Cut {
                version,
                chart,
                source,
                basis,
            } => write!(
                f,
                "dispatched the preview of {version}{} from {source}; version: {basis}",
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
            Self::Missing {
                kind,
                version,
                source,
            } => write!(
                f,
                "the runs do not list the {kind} of {version} from {source}, the attempt in \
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
            Self::Counting { .. } | Self::Blocked { .. } => {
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
    NoTag(String),
    NoMain,
    NotACommit {
        kind: String,
        sha: String,
    },
    Repository(String),
    Unreached(String),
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
                Self::NoTag(_) => "no tag",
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
            Self::NoTag(prefix) => write!(f, "no tag {prefix}X.Y.Z to release after"),
            Self::NoMain => write!(f, "the repository has no {MAIN}"),
            Self::NotACommit { kind, sha } => {
                write!(f, "a tag comes to the {kind} {sha}, not a commit")
            }
            Self::Repository(repo) => write!(f, "repository {repo:?} is not owner/name"),
            Self::Unreached(commit) => write!(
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
    source: String,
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
        let text =
            forge::call(self.dir, Class::Local, &["api", path]).map_err(|failed| match failed {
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

    /// The preview run's artifact: `Ok(Err(why))` when the forge has none, or it does not read.
    fn preview(&self, run: u64) -> Result<Result<Preview, String>, Problem> {
        Ok(match self.artifact(run, ARTIFACT)? {
            Artifact::Read(preview) => Ok(preview),
            Artifact::Gone(why) | Artifact::Unread(why) => Err(why),
            Artifact::Refused(failed) => Err(failed.to_string()),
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

    fn history(&self, tag: &str, cursor: Option<&str>) -> HistoryRead {
        let (owner, name) = self
            .repo
            .split_once('/')
            .ok_or_else(|| Problem::Repository(self.repo.to_owned()))?;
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
        let main = repository.main.ok_or(Problem::NoMain)?;
        Ok((parent, main.target.history))
    }

    /// Walks `main`'s first-parent line down from its head to the release's source, `tag` when
    /// the line has it and otherwise its parent. A commit counts as a card when it merged a pull
    /// request whose head branch counts for `s`, or ship landed it directly, and no later commit
    /// on the way reverted it. `known` keeps the commits read, for the next pass.
    fn line(
        &self,
        tag: &str,
        s: &Release,
        known: &mut BTreeMap<String, Node>,
        first: Option<HistoryRead>,
    ) -> Result<Line, Problem> {
        let unreached = || Problem::Unreached(tag.to_owned());
        let (parent, mut history) = first.unwrap_or_else(|| self.history(tag, None))?;
        let mut at = history.nodes.first().ok_or_else(unreached)?.oid.clone();
        let mut pages = 1;
        let mut commits = Vec::new();
        let mut reverted = Reverted::default();
        loop {
            known.extend(history.nodes.drain(..).map(|n| (n.oid.clone(), n)));
            while at != tag && parent.as_deref() != Some(at.as_str()) {
                let Some(node) = known.get(&at) else {
                    break;
                };
                let card = reverted.stands(node)
                    && (node.merged().any(|branch| s.counts(branch))
                        || paths::landed(&node.message).is_some());
                let next = node.parents.nodes.first().ok_or_else(unreached)?;
                commits.push(Commit {
                    oid: std::mem::replace(&mut at, next.oid.clone()),
                    card,
                });
            }
            if at == tag || parent.as_deref() == Some(at.as_str()) {
                let walked: BTreeSet<&str> = commits.iter().map(|c| c.oid.as_str()).collect();
                known.retain(|oid, _| walked.contains(oid.as_str()));
                return Ok(Line {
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
        commit: &str,
    ) -> Result<(), Failed> {
        let version = version.to_string();
        let chart = chart.map(|v| v.to_string());
        let mut inputs = vec![("sha", source), ("version", &version)];
        if let Some(chart) = &chart {
            inputs.push(("chart_version", chart));
        }
        inputs.push(("publish_commit", commit));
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
    /// The release stopped for the owner, while no newer one is tagged.
    #[serde(default)]
    held: Option<Held>,
    /// The newest attempts that ended, newest last.
    ended: Vec<Ended>,
    /// The commits since the newest release whose files a row with `paths` has read.
    #[serde(default)]
    touched: Option<Touched>,
}

/// What the loop asked for and saw of one attempt that the forge's reads may not carry, kept
/// until the attempt ends.
#[derive(Clone, Deserialize, Serialize)]
struct Flight {
    version: Version,
    source: String,
    /// The chart version the loop's preview dispatch asked for, or its publish dispatch sent;
    /// none for a preview it adopted and has dispatched no publish of.
    chart: Option<Version>,
    /// What the loop's publish dispatch sent; none before it dispatches one.
    #[serde(default)]
    sent: Option<Sent>,
    /// Each run for the tags that a re-run was seen to take, at the attempt its own read showed.
    #[serde(default)]
    attempts: BTreeMap<u64, u32>,
    /// Where the version of the loop's cut came from; none for a preview it adopted.
    #[serde(default)]
    basis: Option<Basis>,
}

/// What the loop's publish dispatch sent, and the preview run whose artifact named it. That
/// preview stands for the attempt until it ends: a newer one does not replace it.
#[derive(Clone, Deserialize, Serialize)]
struct Sent {
    commit: String,
    preview: u64,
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
}

impl Store<'_> {
    fn save(&mut self) -> Result<(), Problem> {
        self.file
            .put(self.name, self.kept.clone())
            .map_err(|e| Problem::State(Box::new(e)))
    }

    fn ended(&self, version: Version, source: &str) -> bool {
        self.kept
            .ended
            .iter()
            .any(|e| e.version == version && e.source == source)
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

    /// Keeps that a re-run of `run` took, reaching `attempt`; saved with the next save.
    fn seen(&mut self, version: Version, source: &str, run: u64, attempt: u32) {
        let flight = match &mut self.kept.flight {
            Some(f) if f.version == version && f.source == source => f,
            other => other.insert(Flight {
                version,
                source: source.to_owned(),
                chart: None,
                sent: None,
                attempts: BTreeMap::new(),
                basis: None,
            }),
        };
        let kept = flight.attempts.entry(run).or_default();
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

/// The tags as this pass read them.
struct Found<'a> {
    core: &'a BTreeMap<Version, Tag>,
    chart: &'a BTreeMap<Version, Tag>,
    /// The newest chart version tagged.
    charted: Option<Version>,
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
struct Initial {
    runs: Vec<Run>,
    core: BTreeMap<Version, Tag>,
    /// Consumed at the count, so even a failed read leaves the newest tag known.
    first: Option<HistoryRead>,
}

impl Initial {
    /// Only lightweight tags. A preview the loop could adopt can stop the row
    /// before history, so allow only older previews and the last ended attempt.
    fn idle_tag(&self, prefix: &str, ended: Option<(Version, String)>) -> Option<&str> {
        let (&newest, tag) = self.core.last_key_value()?;
        let mut named = self.runs.iter().filter_map(|run| Named::read(run, prefix));
        let idle = named.all(|n| {
            n.kind != Kind::Preview
                || n.version < newest
                || ended.as_ref().is_some_and(|(v, source)| n.of(*v, source))
        });
        (idle && tag.object.kind == "commit").then_some(&tag.object.sha)
    }
}

impl Gh<'_> {
    fn initial(&self, workflow: &str, prefix: &str) -> Result<Initial, Problem> {
        let runs = self.runs(workflow)?;
        let core = self.tags(prefix)?;
        Ok(Initial {
            runs,
            core,
            first: None,
        })
    }
}

type ReadTask = tokio::task::JoinHandle<Result<Initial, Problem>>;

/// A zero count can postpone a read, never supply evidence for a release.
/// Keep the whole settings row so any edit ends the wait.
#[derive(Default)]
pub(super) struct Idle(BTreeMap<String, (u64, toml::Value)>);

impl Idle {
    pub(super) fn begin(&mut self, pass: u64, table: Option<&Settings>) {
        self.0.retain(|name, (due, was)| {
            pass < *due && table.and_then(|rows| rows.get(name)) == Some(was)
        });
    }

    // The loop reloads the journals each pass. Work there takes precedence
    // over a wait, including a webhook that still needs its line.
    fn waiting(&mut self, row: &Release, files: &state::Files) -> bool {
        if !self.0.contains_key(&row.name) {
            return false;
        }
        let kept = files.releases.get(&row.name);
        if files.in_flight(&row.name)
            || !row.plain(kept)
            || kept.is_some_and(|k| k.ended.iter().any(|e| e.untold.is_some()))
        {
            self.0.remove(&row.name);
            return false;
        }
        true
    }

    pub(super) fn counted_zero(&mut self, tick: Tick, name: &str, table: &mut Settings) {
        // Skip two passes only where that costs at most two extra minutes.
        if tick.every <= Duration::from_secs(60)
            && let Some(row) = table.remove(name)
        {
            self.0.insert(name.to_owned(), (tick.pass + 3, row));
        }
    }
}

/// The pass owns at most four rows, including the one it is acting on.
/// Deferred rows still take a slot: their writes matter to later reads too.
pub(super) struct Reads<'a> {
    rows: &'a [Release],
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
            rows,
            remaining: rows.iter(),
            queued: VecDeque::new(),
        }
    }

    /// Take results in settings order. On a signal join what we started, leaving
    /// any further reads to the loop as it decides which rows may still run.
    pub(super) async fn next(
        &mut self,
        files: &state::Files,
        idle: &mut Idle,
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
                if idle.waiting(row, files) {
                    continue;
                }
                let dependent = self
                    .queued
                    .iter()
                    .any(|(earlier, _)| earlier.uses(&row.repository, self.rows));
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
                Evidence::AtTurn(gh.initial(&release.workflow, &release.tag_prefix))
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

    fn uses(&self, repo: &str, rows: &[Release]) -> bool {
        self.repository.eq_ignore_ascii_case(repo)
            || self.deploy.as_ref().is_some_and(|deploy| {
                // A deploy can write its target and read its client's tags.
                deploy.enabled
                    && (deploy.repository.eq_ignore_ascii_case(repo)
                        || self
                            .client(rows)
                            .is_some_and(|row| row.repository.eq_ignore_ascii_case(repo)))
            })
    }

    fn plain(&self, kept: Option<&Kept>) -> bool {
        self.chart_tag_prefix.is_none()
            && self.deploy.is_none()
            && self.paths.is_none()
            && !kept.is_some_and(|k| k.held.is_some())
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
        tokio::task::spawn_blocking(move || {
            let gh = Gh {
                dir: &dir,
                repo: &repo,
            };
            let mut initial = gh.initial(&workflow, &prefix)?;
            if plain && let Some(tag) = initial.idle_tag(&prefix, ended) {
                initial.first = Some(gh.history(tag, None));
            }
            Ok(initial)
        })
    }
}

/// What the loop keeps between passes besides `release.json`: the artifacts read, and the
/// deploy's check in flight.
#[derive(Default)]
pub(super) struct Releaser {
    previews: BTreeMap<u64, Preview>,
    /// The commits of `main` since the newest release.
    known: BTreeMap<String, Node>,
    /// The commits above the source that showed no floor.
    above: Above,
    /// The newest version tagged, as last read.
    newest: Option<Version>,
    deployer: deploy::Deployer,
}

/// Where a pass left a row, and its versions as `X.Y.Z`.
pub(super) struct Passed {
    pub(super) counted_zero: bool,
    pub(super) row: Row,
    /// The newest version that is out, when one is known.
    pub(super) newest: Option<String>,
    /// The version that is live, when the row deploys and a deploy of it ended well.
    pub(super) live: Option<String>,
}

impl Releaser {
    /// One pass of the release: reads, at most one write, and a line in the log saying where it
    /// stopped. A finished release is logged once and posted to the webhook until it takes it.
    /// Then, with `[release.<name>.deploy]` enabled, one pass of the deploy of the newest release.
    /// `rows` are every release in the settings. Returns where both stand, and what is out.
    /// Once `interrupt` says to stop, it goes on with what is in flight and begins nothing.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn pass(
        &mut self,
        tick: Tick,
        interrupt: &mut Interrupt,
        epoch: &Id,
        read: Read<'_>,
        rows: &[Release],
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
        let counted_zero = matches!(step, Ok(Step::Counting { cards: 0, .. }))
            && settings.plain(Some(&store.kept));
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
        let mut deploy_report = None;
        let mut live = None;
        if let Some(file) = &mut files.deploys {
            let client = settings.client(rows);
            let newest = deploy::Newest {
                released: kept.ready(),
                row: client,
                client: client
                    .and_then(|row| files.releases.get(&row.name))
                    .and_then(|row| {
                        Some(deploy::Tagged {
                            repository: &row.repository,
                            tag: row.ready()?.core(),
                        })
                    }),
            };
            let deployer = &mut self.deployer;
            let pass = deployer.pass(tick, interrupt, epoch, settings, rows, dir, newest, file);
            deploy_report = pass.await;
            let deployed = file.get(name).filter(|_| deploy_report.is_some());
            let tag = deployed.and_then(deploy::Kept::live);
            live = tag.map(|tag| settings.bare(tag).to_owned());
        }
        Passed {
            counted_zero,
            row: Row {
                release,
                deploy: deploy_report,
                ended,
            },
            newest: tagged,
            live,
        }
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
        let (newest, charted, source, from) = loop {
            if !store.kept.in_flight() && store.interrupt.halted().await {
                return Ok(Step::Stopping);
            }
            let ahead = matches!(evidence, Evidence::Ahead(_));
            let Initial { runs, core, first } = match evidence {
                Evidence::Ahead(result) | Evidence::AtTurn(result) => result?,
                Evidence::Deferred => gh.initial(&s.workflow, &s.tag_prefix)?,
            };
            // Only a read ahead can need another look. On the second trip
            // through, read runs and then tags just as for a deferred row.
            evidence = Evidence::Deferred;
            let Some((&newest, newest_tag)) = core.last_key_value() else {
                return Err(Problem::NoTag(s.tag_prefix.clone()));
            };
            self.newest = Some(newest);
            let (chart, charted) = match &s.chart_tag_prefix {
                Some(prefix) => {
                    let tags = gh.tags(prefix)?;
                    let Some((&latest, _)) = tags.last_key_value() else {
                        return Err(Problem::NoTag(prefix.clone()));
                    };
                    (tags, Some(latest))
                }
                None => (BTreeMap::new(), None),
            };
            let named: Vec<Named> = runs
                .iter()
                .filter_map(|run| Named::read(run, &s.tag_prefix))
                .collect();
            if let Some(step) = reconcile(s, gh, store, &named)? {
                return Ok(step);
            }
            // Before any attempt is adopted: a preview of the held source, by hand or not, is no
            // release until the owner tags a newer one, or the row goes by its own `bump`.
            match &store.kept.held {
                Some(held) if newest > held.after || s.bump.is_some() => {
                    store.kept.held = None;
                    store.save()?;
                }
                Some(held) => return Ok(Step::Held(held.clone())),
                None => {}
            }
            // The attempt in flight stands until it ends: a newer run, by hand or not, does not
            // replace it. With none in flight, the loop adopts the newest preview.
            let attempt = match &store.kept.flight {
                Some(f) => {
                    let missing = |kind| Step::Missing {
                        kind,
                        version: f.version,
                        source: f.source.clone(),
                    };
                    let bound = f.sent.as_ref().map(|sent| sent.preview);
                    match Attempt::of(&named, f.version, &f.source, bound) {
                        // A publish the loop dispatched and the runs no longer list is waited for,
                        // not dispatched again.
                        Some(attempt) if f.sent.is_some() && attempt.publish.is_none() => {
                            return Ok(missing(Kind::Publish));
                        }
                        Some(attempt) => Some(attempt),
                        None => return Ok(missing(Kind::Preview)),
                    }
                }
                // A preview of another attempt is the next loop's.
                None if store.interrupt.halted().await => None,
                None => {
                    Attempt::latest(&named, &[newest, newest.next_patch(), newest.next_minor()])
                }
            };
            if let Some(attempt) = attempt
                && !store.ended(attempt.version, attempt.source)
            {
                // Someone may have published this preview while an earlier row
                // ran. Check again before acting, including before judging its tags.
                if ahead && attempt.publish.is_none() && attempt.preview.ended() == Some("success")
                {
                    continue;
                }
                *version = Some(attempt.version);
                let found = Found {
                    core: &core,
                    chart: &chart,
                    charted,
                };
                match self.progress(s, gh, store, &attempt, &found).await? {
                    Progress::Step(step) => return Ok(step),
                    Progress::Done(outcome) => {
                        store.end(s, attempt.version, attempt.source, &outcome)?;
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
            let tag = gh.peel(&newest_tag.object)?;
            let line = gh.line(&tag, s, &mut self.known, first)?;
            // The commit to release, then with `paths` those above it, where its floor may be.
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
                    let head = line.commits.first().map_or(&line.source, |c| &c.oid);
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
                .find(|e| e.ending == Ending::Failed && Some(&e.source) == source)
            {
                return Ok(Step::Blocked {
                    version: failed.version,
                    source: failed.source.clone(),
                });
            }
            let source = match source {
                Some(source) if cards >= s.every.get() as usize => source.clone(),
                _ => {
                    return Ok(Step::Counting {
                        cards,
                        every: s.every,
                        tag: newest_tag.name.clone(),
                        source: line.source,
                    });
                }
            };
            // A queued list cannot rule out a preview started by hand. Only
            // rows ready to cut need a fresh count from the latest tags.
            if !ahead {
                break (newest, charted, source, from);
            }
        };
        let floor = s.floor();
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
        let next = match basis.after(newest) {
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
        };
        if store.interrupt.halted().await {
            return Ok(Step::Stopping);
        }
        *version = Some(next);
        let chart_next = charted.map(Version::next_patch);
        let pending = Pending {
            write: Write::Dispatch(Kind::Preview),
            version: next,
            source: source.clone(),
            at: now(),
        };
        // Saved with the pending dispatch: the artifact must name this chart version.
        let flight = Flight {
            version: next,
            source: source.clone(),
            chart: chart_next,
            sent: None,
            attempts: BTreeMap::new(),
            basis: Some(basis.clone()),
        };
        if let Some(failure) = store.write(pending, Some(flight), || {
            gh.cut(s, &source, next, chart_next, "")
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

    async fn progress(
        &mut self,
        s: &Release,
        gh: &Gh<'_>,
        store: &mut Store<'_>,
        attempt: &Attempt<'_>,
        found: &Found<'_>,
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
            Entry::Vacant(entry) => match gh.preview(preview.id)? {
                Ok(read) => entry.insert(read).clone(),
                Err(why) => {
                    return failed(Failure::Artifact {
                        run: preview.id,
                        why,
                    });
                }
            },
        };
        let uploaded = |field, found: &str, wanted: String| {
            failed(Failure::Uploaded {
                run: preview.id,
                field,
                found: found.to_owned(),
                wanted,
            })
        };
        if Version::loose(&read.version, &s.tag_prefix) != Some(version) {
            return uploaded(Field::Version, &read.version, version.to_string());
        }
        if read.source != attempt.source {
            return uploaded(Field::Source, &read.source, attempt.source.to_owned());
        }
        let core = format!("{}{version}", s.tag_prefix);
        let mut wanted = vec![(found.core, version)];
        let (tags, chart_version) = if let Some(prefix) = &s.chart_tag_prefix {
            let text = match &read.chart_version {
                Some(serde_json::Value::String(text)) => text.as_str(),
                Some(other) => {
                    return uploaded(Field::ChartVersion, &other.to_string(), "X.Y.Z".to_owned());
                }
                None => return uploaded(Field::ChartVersion, "missing", "X.Y.Z".to_owned()),
            };
            let Some(chart) = Version::loose(text, prefix) else {
                return uploaded(Field::ChartVersion, text, "X.Y.Z".to_owned());
            };
            wanted.push((found.chart, chart));
            (
                Tags::WithChart([core, format!("{prefix}{chart}")]),
                Some(chart),
            )
        } else {
            (Tags::Core([core]), None)
        };
        let kept = store.flight(version, attempt.source).and_then(|f| f.chart);
        let Some(publish) = attempt.publish else {
            let taken: Vec<String> = wanted
                .iter()
                .filter_map(|(tags, v)| tags.get(v).map(|tag| tag.name.clone()))
                .collect();
            if !taken.is_empty() {
                return failed(Failure::TagsExist(taken));
            }
            // It publishes only the chart version asked for: the one the loop's dispatch kept,
            // and for a preview it adopted, the next chart patch.
            if let Some(asked) = kept.or_else(|| found.charted.map(Version::next_patch))
                && let Some(chart) = chart_version
                && chart != asked
            {
                return uploaded(Field::ChartVersion, &chart.to_string(), asked.to_string());
            }
            // An empty commit would dispatch another preview.
            let sha = read.commit.len() == 40
                && read
                    .commit
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !sha {
                return uploaded(
                    Field::Commit,
                    &read.commit,
                    "a 40-character commit SHA".to_owned(),
                );
            }
            // Publishing a preview the loop did not make is a new release.
            if store.flight(version, attempt.source).is_none() && store.interrupt.halted().await {
                return Ok(Progress::Step(Step::Stopping));
            }
            let pending = Pending {
                write: Write::Dispatch(Kind::Publish),
                version,
                source: attempt.source.to_owned(),
                at: now(),
            };
            // Saved with the pending dispatch, for a preview the loop adopted too: the attempt
            // stands until it ends, read through this preview, and the tags must be at this
            // commit.
            let flight = Flight {
                version,
                source: attempt.source.to_owned(),
                chart: chart_version,
                sent: Some(Sent {
                    commit: read.commit.clone(),
                    preview: preview.id,
                }),
                attempts: BTreeMap::new(),
                basis: store
                    .flight(version, attempt.source)
                    .and_then(|f| f.basis.clone()),
            };
            if let Some(failure) = store.write(pending, Some(flight), || {
                gh.cut(s, attempt.source, version, chart_version, &read.commit)
            })? {
                return failed(failure);
            }
            return Ok(Progress::Step(Step::Dispatched {
                kind: Kind::Publish,
                version,
                chart: chart_version,
                source: attempt.source.to_owned(),
            }));
        };
        // A publish listed already, by hand or not, releases only the chart version kept.
        if let (Some(asked), Some(chart)) = (kept, chart_version)
            && chart != asked
        {
            return uploaded(Field::ChartVersion, &chart.to_string(), asked.to_string());
        }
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
        // The commit the loop's publish dispatch sent, if it made one; else the preview's.
        let at = match store
            .flight(version, attempt.source)
            .and_then(|f| f.sent.as_ref())
            .map(|sent| sent.commit.clone())
        {
            Some(sent) => Wanted::Sent(sent),
            None => Wanted::Preview(read.commit),
        };
        for ((tags_found, v), name) in wanted.iter().zip(tags.names()) {
            let Some(tag) = tags_found.get(v) else {
                return failed(Failure::Untagged {
                    run: publish.id,
                    tag: name.clone(),
                });
            };
            let commit = gh.peel(&tag.object)?;
            if commit != at.commit() {
                return failed(Failure::Elsewhere {
                    tag: name.clone(),
                    commit,
                    wanted: at,
                });
            }
        }
        ready(s, gh, store, attempt, tags)
    }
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
    named: &[Named],
) -> Result<Option<Step>, Problem> {
    let Some(pending) = store.kept.pending.clone() else {
        return Ok(None);
    };
    let shown = match pending.write {
        Write::Dispatch(kind) => named
            .iter()
            .any(|n| n.kind == kind && n.of(pending.version, &pending.source)),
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

    #[test]
    fn idle_releases_skip_two_passes_at_60_seconds_and_none_at_61() {
        let table: Settings = toml::from_str(
            r#"
[tool]
repository = "example/tool"
workflow = "release.yml"
tag_prefix = "v"
every = 1
card_prefix = "card/"
jobs = ["build"]
"#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (rows, files) = prepare(dir.path(), Some(table.clone())).unwrap_or_else(|e| match e {
            PrepareError::Invalid(error) | PrepareError::Journal(error) => panic!("{error}"),
        });
        let row = &rows[0];
        for (seconds, next_check) in [(60, 4), (61, 2)] {
            let mut idle = Idle::default();
            let tick = Tick {
                pass: 1,
                every: Duration::from_secs(seconds),
                running: Version::new(1, 0, 0),
            };
            idle.counted_zero(tick, &row.name, &mut table.clone());
            for pass in 2..=next_check {
                idle.begin(pass, Some(&table));
                assert_eq!(
                    idle.waiting(row, &files),
                    pass < next_check,
                    "{seconds}s interval, pass {pass}"
                );
            }
        }
    }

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
        let attempt = Attempt::latest(&named, &versions).unwrap();
        assert_eq!((attempt.source, attempt.preview.id), (b.as_str(), 3));
        assert!(attempt.publish.is_none());
    }
}
