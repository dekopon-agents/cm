//! Evidence for one facts pass. No observation survives into the next one.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::condition::Read;
use super::deploy::Workload;
use super::{Gh, PAGES, Problem, Release, Reverted, Version};
use crate::api::types::{
    Answer, FactKind, FactSample, LoopRelease, ReleaseFact, ReleaseKind, ReleaseRow,
};
use crate::git::{self, unsigned};

#[derive(Deserialize, Serialize)]
struct Publication {
    tag_name: String,
    draft: bool,
    body: Option<String>,
}

/// Non-draft releases by core version. The body identifies images by digest.
type Publications = BTreeMap<Version, String>;

struct Evidence<'a> {
    row: &'a Release,
    gh: Gh<'a>,
    publications: OnceCell<Result<Publications, String>>,
    live: tokio::sync::OnceCell<Result<Workload, Read>>,
}

enum Live<'a> {
    Loop,
    Pods(&'a super::deploy::Settings),
}

impl Release {
    fn live(&self) -> Option<Live<'_>> {
        if self.name == "cm" {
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

impl Evidence<'_> {
    fn publications(&self) -> Result<&Publications, Read> {
        self.publications
            .get_or_init(|| {
                let path = format!("repos/{}/releases?per_page=100", self.gh.repo);
                let releases: Vec<Publication> =
                    self.gh.pages(&path).map_err(|why| why.to_string())?;
                Ok(releases
                    .into_iter()
                    .filter(|r| !r.draft)
                    .filter_map(|r| {
                        let v = Version::parse(r.tag_name.strip_prefix(&self.row.tag_prefix)?)?;
                        Some((v, r.body.unwrap_or_default()))
                    })
                    .collect())
            })
            .as_ref()
            .map_err(|why| Read::Unread(why.clone()))
    }

    async fn observe(&self, kind: FactKind, running: Version) -> Result<Workload, Read> {
        let healthy = |version| Workload {
            version,
            unhealthy: None,
        };
        match kind {
            FactKind::Released => self
                .publications()?
                .keys()
                .next_back()
                .copied()
                .map(healthy)
                .ok_or_else(|| Read::Unmet("no published release yet".into())),
            FactKind::Live => match self.row.live() {
                Some(Live::Loop) => Ok(healthy(running)),
                Some(Live::Pods(settings)) => self
                    .live
                    .get_or_init(|| settings.running(|| self.publications()))
                    .await
                    .clone(),
                None => Err(Read::Unread("no workload to check".into())),
            },
            FactKind::Pull => Err(Read::Unread("no pull reading".into())),
        }
    }

    async fn includes(&self, seen: Version, fact: &ReleaseFact) -> Result<Read, Problem> {
        let commit = |v| self.gh.tag_commit(&format!("{}{v}", self.row.tag_prefix));
        let target = if let Some(version) = &fact.version {
            let Some(wanted) = Version::loose(version, &self.row.tag_prefix) else {
                return Ok(Read::Unread(format!("invalid version {version}")));
            };
            if seen == wanted {
                return Ok(Read::Met(format!("found {seen}")));
            }
            let sha = commit(wanted)?;
            // A version-only commit can be a sibling of the next release.
            self.gh
                .line(&sha, self.row, &mut BTreeMap::new(), None)?
                .source
        } else if let Some(target) = &fact.commit {
            match git::Oid::parse(target) {
                Ok(oid) => oid.to_string(),
                Err(why) => return Ok(Read::Unread(why)),
            }
        } else {
            return Ok(Read::Unread("missing merge commit".into()));
        };
        let head = commit(seen)?;
        self.gh.contains(&target, &head).await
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
    async fn contains(&self, target: &str, head: &str) -> Result<Read, Problem> {
        if head == target {
            return Ok(Read::Met(format!("built at {head}")));
        }
        let mut changes = Vec::new();
        for page in 1..=PAGES {
            let path = format!(
                "repos/{}/compare/{target}...{head}?per_page=100&page={page}",
                self.repo
            );
            tokio::task::yield_now().await;
            let comparison: Comparison = self.api(&path)?;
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
                    publications: OnceCell::new(),
                    live: tokio::sync::OnceCell::new(),
                },
            )
        })
        .collect();
    let mut readings = Vec::with_capacity(wanted.len());
    for fact in wanted {
        tokio::task::yield_now().await;
        let offset = received.elapsed().as_secs();
        let name = fact.row.as_deref().unwrap_or("");
        let mut seen = None;
        let read = match evidence
            .get(name)
            .filter(|e| e.gh.repo.eq_ignore_ascii_case(&fact.repo))
        {
            None => Read::Unread(format!("no release {name} for {}", fact.repo)),
            Some(_) if fact.version.is_none() && fact.commit.is_none() => {
                Read::Unread("missing merge commit".into())
            }
            Some(e) => match e.observe(fact.kind, running).await {
                Err(why) => why,
                Ok(workload) => {
                    seen = Some(workload.version.to_string());
                    match workload.unhealthy {
                        Some(why) => Read::Unmet(why),
                        None => e
                            .includes(workload.version, &fact)
                            .await
                            .unwrap_or_else(|e| Read::Unread(e.to_string())),
                    }
                }
            },
        };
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
