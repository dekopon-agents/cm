//! Evidence for one facts pass. No observation survives into the next one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use futures_util::stream::{self, StreamExt};
use percent_encoding::utf8_percent_encode;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use super::condition::Read;
use super::deploy::Workload;
use super::{Data, Failed, Gh, PAGES, PART, PageInfo, Release, Reverted, Version, forge};
use crate::api::types::{
    Answer, FactKind, FactPass, FactReport, FactSample, LoopRelease, ReleaseFact, ReleaseKind,
    ReleaseRow,
};
use crate::git::{self, unsigned};
use crate::id::Id;

mod pending;
mod registry;
pub(super) use registry::Registry;

// Read just the fields used for publication and image matching. The REST
// release list includes the metadata of every uploaded asset.
const RELEASES: &str = "query ReleaseFacts($owner: String!, $name: String!, $cursor: String) { \
repository(owner: $owner, name: $name) { releases(first: 100, after: $cursor) { \
pageInfo { hasNextPage endCursor } nodes { tagName isDraft description } } } }";

#[derive(Deserialize, Serialize)]
struct Repository {
    repository: Releases,
}

#[derive(Deserialize, Serialize)]
struct Releases {
    releases: Page,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    nodes: Vec<Publication>,
    page_info: PageInfo,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Publication {
    tag_name: String,
    is_draft: bool,
    description: Option<String>,
}

impl Publication {
    fn version(&self, prefix: &str) -> Option<Version> {
        Version::parse(self.tag_name.strip_prefix(prefix)?)
    }
}

type Publications = OnceCell<Result<Vec<Publication>, Read>>;

struct Evidence<'a> {
    row: &'a Release,
    gh: Gh<'a>,
    github: &'a Publications,
    versions: OnceCell<Result<BTreeSet<Version>, Read>>,
    live: OnceCell<Observation>,
}

struct Observation {
    started: Instant,
    result: Result<Workload, Read>,
}

enum Live<'a> {
    Loop,
    Pods(&'a super::deploy::Settings),
}

impl Release {
    fn live(&self) -> Option<Live<'_>> {
        if self.tag_prefix == crate::floor::TAG
            && env!("CARGO_PKG_REPOSITORY")
                .strip_prefix("https://github.com/")
                .is_some_and(|repo| self.uses(repo))
        {
            return Some(Live::Loop);
        }
        self.deploy
            .as_ref()
            .filter(|s| s.has_pods())
            .map(Live::Pods)
    }

    fn fact_row(&self) -> ReleaseRow {
        let mut kinds = vec![ReleaseKind::Released];
        if self.live().is_some() {
            kinds.push(ReleaseKind::Live);
        }
        ReleaseRow {
            name: self.name.clone(),
            repo: self.repository.clone(),
            kinds,
            pending_cards: None,
        }
    }
}

impl Gh<'_> {
    pub(super) async fn has_publication(&self, row: &Release) -> Result<bool, Failed> {
        self.published_versions(row, &Publications::new())
            .await
            .map(|versions| !versions.is_empty())
            .map_err(|why| Failed::Other(why.reason()))
    }

    async fn published_versions(
        &self,
        row: &Release,
        github: &Publications,
    ) -> Result<BTreeSet<Version>, Read> {
        if let Some(registry) = &row.registry {
            return registry.versions(&row.tag_prefix).await;
        }
        let releases = self.github_releases(github).await?;
        Ok(releases
            .iter()
            .filter_map(|r| r.version(&row.tag_prefix))
            .collect())
    }

    async fn github_releases<'a>(
        &self,
        github: &'a Publications,
    ) -> Result<&'a [Publication], Read> {
        github
            .get_or_init(|| self.publications())
            .await
            .as_deref()
            .map_err(Clone::clone)
    }

    async fn publications(&self) -> Result<Vec<Publication>, Read> {
        let (owner, name) = self
            .repo
            .split_once('/')
            .ok_or_else(|| Read::Unread(format!("invalid repository {}", self.repo)))?;
        let mut releases = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..PAGES {
            let query = format!("query={RELEASES}");
            let owner = format!("owner={owner}");
            let name = format!("name={name}");
            let mut args = vec!["api", "graphql", "-f", &query, "-f", &owner, "-f", &name];
            if let Some(cursor) = &after {
                args.extend(["-f", cursor.as_str()]);
            }
            let data: Data<Repository> = forge::query(&args)
                .await
                .map_err(|e| Read::Unread(e.to_string()))?;
            let page = data.data.repository.releases;
            releases.extend(page.nodes.into_iter().filter(|r| !r.is_draft));
            if !page.page_info.has_next_page {
                return Ok(releases);
            }
            let Some(cursor) = page.page_info.end_cursor else {
                break;
            };
            after = Some(format!("cursor={cursor}"));
        }
        Err(Read::Unread("incomplete GitHub release list".into()))
    }

    async fn tag(&self, prefix: &str, version: Version) -> Result<Tagged, Failed> {
        let prefix = utf8_percent_encode(prefix, PART);
        forge::query(&[
            "api",
            &format!("repos/{}/commits/refs/tags/{prefix}{version}", self.repo),
        ])
        .await
    }
}

impl Evidence<'_> {
    async fn publications(&self) -> Result<BTreeMap<Version, &str>, Read> {
        let published = self.gh.github_releases(self.github).await?;
        Ok(published
            .iter()
            .filter_map(|r| {
                let version = r.version(&self.row.tag_prefix)?;
                Some((version, r.description.as_deref().unwrap_or_default()))
            })
            .collect())
    }

    async fn observe(
        &self,
        kind: ReleaseKind,
        fact: &ReleaseFact,
        running: Version,
        started: &mut Instant,
    ) -> Result<Workload, Read> {
        let healthy = |version| Workload {
            version,
            problem: None,
        };
        match kind {
            ReleaseKind::Released => {
                let versions = self
                    .versions
                    .get_or_init(|| self.gh.published_versions(self.row, self.github))
                    .await
                    .as_ref()
                    .map_err(Clone::clone)?;
                // A publication stays published even after a later rollback.
                fact.version
                    .as_deref()
                    .and_then(|v| Version::loose(v, &self.row.tag_prefix))
                    .filter(|v| versions.contains(v))
                    .or_else(|| versions.last().copied())
                    .map(healthy)
                    .ok_or_else(|| Read::Unmet("no published release yet".into()))
            }
            ReleaseKind::Live => {
                let result = self.running(running).await;
                // Pending reporting may have started this row before the first wait.
                if let Some(observation) = self.live.get() {
                    *started = observation.started;
                }
                result
            }
        }
    }

    async fn running(&self, running: Version) -> Result<Workload, Read> {
        match self.row.live() {
            Some(Live::Loop) => Ok(Workload {
                version: running,
                problem: None,
            }),
            Some(Live::Pods(settings)) => self
                .live
                .get_or_init(|| async {
                    Observation {
                        started: Instant::now(),
                        result: settings.running(self.publications()).await,
                    }
                })
                .await
                .result
                .clone(),
            None => Err(Read::Unread("no workload to check".into())),
        }
    }

    async fn includes(&self, seen: Version, fact: &ReleaseFact) -> Result<Read, Failed> {
        let prefix = &self.row.tag_prefix;
        let target = if let Some(version) = &fact.version {
            let Some(wanted) = Version::loose(version, prefix) else {
                return Ok(Read::Unread(format!("invalid version {version}")));
            };
            if seen == wanted {
                return Ok(Read::Met(format!("found {seen}")));
            }
            if seen < wanted {
                return Ok(Read::Unmet(format!("waiting for {wanted}, saw {seen}")));
            }
            self.gh.tag(prefix, wanted).await?.source(prefix, wanted)
        } else if let Some(target) = &fact.commit {
            match git::Oid::parse(target) {
                Ok(oid) => oid.to_string(),
                Err(why) => return Ok(Read::Unread(why)),
            }
        } else {
            return Ok(Read::Unread("missing merge commit".into()));
        };
        let head = self.gh.tag(prefix, seen).await?.sha;
        self.gh.contains(&target, &head).await
    }
}

#[derive(Deserialize, Serialize)]
struct Tagged {
    sha: String,
    parents: Vec<Parent>,
    commit: Message,
}

#[derive(Deserialize, Serialize)]
struct Parent {
    sha: String,
}

impl Tagged {
    // The release tool stamps versions off main. Its message identifies
    // the source even when it stamps generated files with no text patch.
    fn source(self, prefix: &str, wanted: Version) -> String {
        let message = &self.commit.message;
        let version = wanted.to_string();
        if let [parent] = self.parents.as_slice()
            && let Some(title) = message
                .lines()
                .next()
                .and_then(|s| s.strip_prefix("Release "))
            && title.split_ascii_whitespace().any(|word| {
                word == version
                    || word.strip_prefix(prefix) == Some(version.as_str())
                    || word.strip_prefix('v') == Some(version.as_str())
            })
            && message.contains(&parent.sha)
            && super::paths::reverts(message).next().is_none()
        {
            return parent.sha.clone();
        }
        self.sha
    }
}

#[derive(Deserialize, Serialize)]
struct Comparison {
    status: String,
    total_commits: usize,
    commits: Vec<Change>,
}

#[derive(Deserialize, Serialize)]
struct Change {
    sha: String,
    commit: Message,
}

#[derive(Deserialize, Serialize)]
struct Message {
    message: String,
}

impl Gh<'_> {
    /// Compare to the actual build, including changes on the tag after main.
    /// The compare API returns commits in chronological order.
    async fn contains(&self, target: &str, head: &str) -> Result<Read, Failed> {
        if head == target {
            return Ok(Read::Met(format!("built at {head}")));
        }
        let mut changes = Vec::new();
        for page in 1..=PAGES {
            let path = format!(
                "repos/{}/compare/{target}...{head}?per_page=100&page={page}",
                self.repo
            );
            let comparison: Comparison = forge::query(&["api", &path]).await?;
            match comparison.status.as_str() {
                "behind" | "diverged" => {
                    return Ok(Read::Unmet(format!("{head} does not contain {target}")));
                }
                "ahead" => (),
                status => {
                    return Ok(Read::Unread(format!(
                        "unexpected comparison status {status}"
                    )));
                }
            }
            if comparison.commits.is_empty() {
                break;
            }
            changes.extend(comparison.commits);
            if changes.len() == comparison.total_commits
                && changes.last().is_some_and(|c| c.sha == head)
            {
                let mut reverted = Reverted::default();
                for change in changes.iter().rev() {
                    reverted.record(&change.sha, &change.commit.message);
                }
                return Ok(match reverted.0.get(target) {
                    Some(sha) => Read::Unmet(format!("{sha} reverted {target}")),
                    None => Read::Met(format!("includes {target}")),
                });
            }
        }
        Ok(Read::Unread(format!(
            "incomplete history from {target} to {head}"
        )))
    }
}

/// The fact only wakes ship. The claim names the reviewed head, and ship
/// checks the actual merge against it, even when the pull now names another head.
async fn pull(fact: &ReleaseFact, pulls: &mut BTreeMap<(String, u64), Read>) -> Read {
    let Some(url) = &fact.pull else {
        return Read::Unread("missing pull request".into());
    };
    let Some(number) = forge::number(url, &fact.repo) else {
        return Read::Unread(format!("pull request {url} is not one of {}", fact.repo));
    };
    let key = (fact.repo.to_ascii_lowercase(), number);
    if let Some(read) = pulls.get(&key) {
        return read.clone();
    }
    let forge = forge::Forge {
        dir: Path::new("."),
        repo: fact.repo.clone(),
        number,
    };
    let name = format!("{}#{number}", fact.repo);
    let read = match forge.read_pull().await {
        Ok(pull) => match pull.state {
            forge::State::Open => Read::Unmet(format!("{name} is open")),
            forge::State::Closed => Read::Met(format!("{name} was closed")),
            forge::State::Merged => Read::Met(format!("{name} was merged")),
        },
        Err(error) => Read::Unread(format!("{name}: {error}")),
    };
    pulls.insert(key, read.clone());
    read
}

pub(in crate::run) async fn report(
    epoch: &Id,
    rows: &[Release],
    stands: &BTreeMap<String, LoopRelease>,
    running: Version,
    closed: Vec<String>,
    pass: FactPass,
) -> FactReport {
    let received = Instant::now();
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let publications: BTreeMap<_, _> = rows
        .iter()
        .map(|r| (r.repository.to_ascii_lowercase(), Publications::new()))
        .collect();
    let evidence: BTreeMap<_, _> = rows
        .iter()
        .map(|row| {
            (
                row.name.as_str(),
                Evidence {
                    row,
                    gh: Gh {
                        repo: &row.repository,
                        cancelled: &cancelled,
                    },
                    github: &publications[&row.repository.to_ascii_lowercase()],
                    versions: OnceCell::new(),
                    live: OnceCell::new(),
                },
            )
        })
        .collect();
    // Leave time for the PUT even if the forge or a workload hangs.
    let limit = Duration::from_secs(90);
    #[cfg(debug_assertions)]
    let limit = match std::env::var("CM_TEST_FACTS_MS") {
        Ok(ms) => ms.parse().map(Duration::from_millis).unwrap_or(limit),
        Err(_) => limit,
    };
    let deadline = tokio::time::Instant::from_std(received) + limit;
    let mut rows: Vec<_> = rows.iter().map(Release::fact_row).collect();
    let pending = async {
        if pass.report_pending != Some(true) {
            return;
        }
        let shipments = pending::Shipments::new(epoch);
        // A stalled row must not hold up the other rows or the wanted readings.
        let live = rows
            .iter_mut()
            .filter(|row| row.kinds.contains(&ReleaseKind::Live));
        stream::iter(live)
            .for_each_concurrent(4, |row| {
                let e = &evidence[row.name.as_str()];
                let shipments = &shipments;
                async move {
                    row.pending_cards = e.pending(shipments, running, deadline).await;
                }
            })
            .await;
    };
    // Pulls and releases share a deadline but can finish independently.
    // Keep all keys for a pull in one reader so they share its cache.
    let (pulls, releases) = pass
        .wanted
        .into_iter()
        .partition(|fact| fact.kind == FactKind::Pull);
    let read = |wanted| readings(&evidence, stands, running, wanted, received, deadline);
    let (mut readings, pulls, ()) = tokio::join!(read(releases), read(pulls), pending);
    readings.extend(pulls);
    FactReport {
        lineage: pass.lineage,
        at: pass.at,
        pass: pass.pass,
        closed,
        readings,
        rows,
    }
}

async fn readings(
    evidence: &BTreeMap<&str, Evidence<'_>>,
    stands: &BTreeMap<String, LoopRelease>,
    running: Version,
    wanted: Vec<ReleaseFact>,
    received: Instant,
    deadline: tokio::time::Instant,
) -> Vec<FactSample> {
    let mut pulls = BTreeMap::new();
    let mut readings = Vec::with_capacity(wanted.len());
    for fact in wanted {
        tokio::task::yield_now().await;
        let mut started = Instant::now();
        let name = fact.row.as_deref().unwrap_or("");
        let lookup = name.to_ascii_lowercase();
        let mut seen = None;
        let read = async {
            if tokio::time::Instant::now() >= deadline {
                return Read::Unread("facts reading deadline passed".into());
            }
            let kind = match fact.kind {
                FactKind::Pull => return pull(&fact, &mut pulls).await,
                FactKind::Live => ReleaseKind::Live,
                FactKind::Released => ReleaseKind::Released,
            };
            match evidence
                .get(lookup.as_str())
                .filter(|e| e.gh.repo.eq_ignore_ascii_case(&fact.repo))
            {
                None => Read::Unread(format!("no release {name} for {}", fact.repo)),
                Some(_) if fact.version.is_none() && fact.commit.is_none() => {
                    Read::Unread("missing merge commit".into())
                }
                Some(e) => match e.observe(kind, &fact, running, &mut started).await {
                    Err(why) => why,
                    Ok(workload) => {
                        seen = Some(workload.version.to_string());
                        match workload.problem {
                            Some(why) => why,
                            None => e
                                .includes(workload.version, &fact)
                                .await
                                .unwrap_or_else(|e| Read::Unread(e.to_string())),
                        }
                    }
                },
            }
        };
        let read = tokio::time::timeout_at(deadline, read)
            .await
            .unwrap_or_else(|_| Read::Unread("facts reading timed out".into()));
        let answer = match read {
            Read::Met(_) => Answer::Yes,
            Read::Unmet(_) | Read::Ended(_) => Answer::No,
            Read::Unread(_) | Read::Silent(_) => Answer::Unknown,
        };
        let mut reason = read.reason();
        if let Some(card) = &fact.card {
            reason = format!("{card}: {reason}");
        }
        if fact.kind != FactKind::Pull
            && answer != Answer::Yes
            && let Some(row) = stands.get(&lookup)
        {
            reason.push_str(&format!(". {}", row.stands));
        }
        readings.push(FactSample {
            key: fact.key,
            offset: started.duration_since(received).as_secs(),
            answer,
            seen,
            reason: Some(unsigned(&reason)),
        });
    }
    readings
}
