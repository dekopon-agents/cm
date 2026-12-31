//! Evidence for one facts pass. No observation survives into the next one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use percent_encoding::utf8_percent_encode;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use super::condition::Read;
use super::deploy::Workload;
use super::{Data, Failed, Gh, PAGES, PART, PageInfo, Release, Reverted, Version, forge};
use crate::api::types::{
    Answer, FactKind, FactSample, LoopRelease, ReleaseFact, ReleaseKind, ReleaseRow,
};
use crate::git::{self, unsigned};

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

type Publications = OnceCell<Result<Vec<Publication>, Read>>;

struct Evidence<'a> {
    row: &'a Release,
    gh: Gh<'a>,
    github: &'a Publications,
    versions: OnceCell<Result<BTreeSet<Version>, Read>>,
    live: OnceCell<Result<Workload, Read>>,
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

    pub(in crate::run) fn fact_row(&self) -> ReleaseRow {
        let mut kinds = vec![ReleaseKind::Released];
        if self.live().is_some() {
            kinds.push(ReleaseKind::Live);
        }
        ReleaseRow {
            name: self.name.clone(),
            repo: self.repository.clone(),
            kinds,
            pending_cards: Vec::new(),
        }
    }
}

impl Gh<'_> {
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
        let published = self
            .github
            .get_or_init(|| self.gh.publications())
            .await
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(published
            .iter()
            .filter_map(|r| {
                let version = Version::parse(r.tag_name.strip_prefix(&self.row.tag_prefix)?)?;
                Some((version, r.description.as_deref().unwrap_or_default()))
            })
            .collect())
    }

    async fn observe(&self, fact: &ReleaseFact, running: Version) -> Result<Workload, Read> {
        let healthy = |version| Workload {
            version,
            problem: None,
        };
        match fact.kind {
            FactKind::Released => {
                let versions = self
                    .versions
                    .get_or_init(|| async {
                        match &self.row.registry {
                            Some(registry) => registry.versions(&self.row.tag_prefix).await,
                            None => Ok(self.publications().await?.into_keys().collect()),
                        }
                    })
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
            FactKind::Live => match self.row.live() {
                Some(Live::Loop) => Ok(healthy(running)),
                Some(Live::Pods(settings)) => self
                    .live
                    .get_or_init(|| settings.running(self.publications()))
                    .await
                    .clone(),
                None => Err(Read::Unread("no workload to check".into())),
            },
            FactKind::Pull => Err(Read::Unread("no pull reading".into())),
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
            self.gh.tag(prefix, wanted).await?.source(wanted)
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
    files: Option<Vec<Edit>>,
}

#[derive(Deserialize, Serialize)]
struct Parent {
    sha: String,
}

#[derive(Deserialize, Serialize)]
struct Edit {
    filename: String,
    status: String,
    additions: usize,
    deletions: usize,
    patch: Option<String>,
}

impl Tagged {
    // Sibling release commits share a source. Only drop a single-parent
    // version bump with complete patches. A tagged fix is its own source.
    fn source(self, wanted: Version) -> String {
        if let [parent] = self.parents.as_slice()
            && let Some(files) = self.files
            && !files.is_empty()
            && files.len() < 300
            && files.iter().all(|edit| edit.version_only(wanted))
        {
            return parent.sha.clone();
        }
        self.sha
    }
}

impl Edit {
    fn version_only(&self, wanted: Version) -> bool {
        let Some(patch) = &self.patch else {
            return false;
        };
        if self.status != "modified"
            || self.additions == 0
            || self.additions != self.deletions
            || !matches!(
                self.filename.rsplit('/').next(),
                Some("Cargo.toml" | "Cargo.lock")
            )
        {
            return false;
        }
        let mut added = 0;
        let mut removed = 0;
        for line in patch.lines() {
            let (sign, text) = match line.as_bytes().first() {
                Some(b'+') => ('+', &line[1..]),
                Some(b'-') => ('-', &line[1..]),
                _ => continue,
            };
            let Some(version) = text
                .strip_prefix("version = \"")
                .and_then(|s| s.strip_suffix('"'))
                .and_then(Version::parse)
            else {
                return false;
            };
            if sign == '+' {
                if version != wanted {
                    return false;
                }
                added += 1;
            } else {
                removed += 1;
            }
        }
        added == self.additions && removed == self.deletions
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

pub(in crate::run) async fn readings(
    rows: &[Release],
    stands: &BTreeMap<String, LoopRelease>,
    running: Version,
    wanted: Vec<ReleaseFact>,
    received: Instant,
) -> Vec<FactSample> {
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
                        dir: Path::new("."),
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
    let mut readings = Vec::with_capacity(wanted.len());
    for fact in wanted {
        tokio::task::yield_now().await;
        let offset = received.elapsed().as_secs();
        let name = fact.row.as_deref().unwrap_or("");
        let mut seen = None;
        let read = async {
            if tokio::time::Instant::now() >= deadline {
                return Read::Unread("facts reading deadline passed".into());
            }
            match evidence
                .get(name)
                .filter(|e| e.gh.repo.eq_ignore_ascii_case(&fact.repo))
            {
                None if fact.kind == FactKind::Pull => Read::Unread("no pull reading".into()),
                None => Read::Unread(format!("no release {name} for {}", fact.repo)),
                Some(_) if fact.version.is_none() && fact.commit.is_none() => {
                    Read::Unread("missing merge commit".into())
                }
                Some(e) => match e.observe(&fact, running).await {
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
        if answer != Answer::Yes
            && let Some(row) = stands.get(name)
        {
            reason.push_str(&format!(". {}", row.stands));
        }
        readings.push(FactSample {
            key: fact.key,
            offset,
            answer,
            seen,
            reason: Some(unsigned(&reason)),
        });
    }
    readings
}
