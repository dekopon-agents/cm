use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::evidence::exact_sha;
use crate::forge::{
    CheckState, CommitSha, Forge, ForgeError, GithubRepo, Pull, PullState, TagName,
};
use crate::plan::{self, Observed, Units};
use crate::state::{Phase, Release, Track};

type PullReads = BTreeMap<String, Result<Pull, ForgeError>>;
type CheckReads = BTreeMap<(GithubRepo, CommitSha), Result<Vec<CheckState>, ForgeError>>;
type PullRecords = BTreeMap<String, Observed>;

pub(crate) enum PullLedger {
    Read(PullRecords),
    Missing,
    Unreadable,
}

impl PullLedger {
    pub(crate) fn read(root: &Path) -> Self {
        match std::fs::read_to_string(plan::pulls_path(root)) {
            Ok(text) => serde_json::from_str(&text).map_or(Self::Unreadable, Self::Read),
            Err(error) if error.kind() == ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Unreadable,
        }
    }

    pub(crate) fn stored(&self, url: &str, target: &str) -> Option<&Observed> {
        match self {
            Self::Read(records) => records.get(url).filter(|record| record.target == target),
            Self::Missing | Self::Unreadable => None,
        }
    }
}

pub(crate) struct Observer<'a> {
    forge: &'a dyn Forge,
    pulls: RefCell<PullReads>,
    checks: RefCell<CheckReads>,
    issues: RefCell<BTreeSet<(&'static str, String)>>,
}

impl<'a> Observer<'a> {
    pub(crate) fn new(forge: &'a dyn Forge) -> Self {
        Self {
            forge,
            pulls: RefCell::default(),
            checks: RefCell::default(),
            issues: RefCell::default(),
        }
    }

    pub(crate) fn issue(&self, source: &'static str, subject: &str) {
        self.issues
            .borrow_mut()
            .insert((source, subject.to_owned()));
    }

    pub(crate) fn report(self) -> Value {
        let issues: Vec<_> = self
            .issues
            .into_inner()
            .into_iter()
            .map(|(source, subject)| json!({ "source": source, "subject": subject }))
            .collect();
        json!({
            "status": if issues.is_empty() { "complete" } else { "incomplete" },
            "issues": issues,
        })
    }

    pub(crate) fn verify(&self, units: &Units, observed: &PullLedger) {
        if matches!(observed, PullLedger::Unreadable) {
            self.issue("pull-ledger-unreadable", ".cm/pulls.json");
        }
        for (target, step) in plan::steps(units) {
            let release = Release::of_target(&target).is_some();
            if step.parts.is_empty() {
                self.verify_track(&target, &step.track, release, observed);
            } else {
                for (part, track) in &step.parts {
                    self.verify_track(&format!("{target}#{part}"), track, release, observed);
                }
            }
        }
    }

    // `release`: review qualification reads the PR's head branch and repository, so both must be
    // present rather than equally absent.
    fn verify_track(&self, target: &str, track: &Track, release: bool, observed: &PullLedger) {
        if track.state != Phase::PrOpen {
            return;
        }
        let Some(url) = track.evidence.pr.as_deref() else {
            self.issue("pull-reference-missing", target);
            return;
        };
        let cached = observed.stored(url, target);
        if cached.is_none() {
            self.issue("pull-observation-missing", target);
        }
        let Some(repo) = GithubRepo::of_pr(url).filter(|_| crate::commands::is_pr_url(url)) else {
            self.issue("pull-reference-invalid", target);
            return;
        };
        let Ok(pull) = self.pull(url) else {
            return;
        };
        match pull.state {
            PullState::Merged => self.issue("pull-merged-unreconciled", target),
            PullState::Closed => self.issue("pull-closed-unmerged", target),
            PullState::Open => {}
        }
        let Some(cached) = cached.filter(|_| pull.state == PullState::Open) else {
            return;
        };
        let (Some(head), Some(base), Some(mergeable)) =
            (&pull.head, &pull.base, &pull.mergeable_state)
        else {
            self.issue("pull-fields-missing", target);
            return;
        };
        if release && (pull.head_ref.is_none() || pull.head_repo.is_none()) {
            self.issue("pull-fields-missing", target);
            return;
        }
        if !exact_sha(head.as_str()) || !exact_sha(base.as_str()) {
            self.issue("pull-fields-invalid", target);
            return;
        }
        if cached.head.as_deref() != Some(head.as_str())
            || cached.base.as_deref() != Some(base.as_str())
            || cached.head_ref != pull.head_ref
            || cached.head_repo != pull.head_repo
            || cached.mergeable_state.as_ref() != Some(mergeable)
        {
            self.issue("pull-observation-stale", target);
            return;
        }
        if let Ok(checks) = self.checks(&repo, head) {
            if checks.iter().any(CheckState::conclusion_missing) {
                self.issue("check-conclusion-missing", target);
                return;
            }
            let completed = !checks.is_empty() && checks.iter().all(CheckState::completed);
            let green = completed.then(|| crate::forge::ci_green(&checks));
            if cached.ci_green != green
                || (completed && cached.ci_head.as_deref() != Some(head.as_str()))
            {
                self.issue("check-observation-stale", target);
            }
        }
    }
}

impl Forge for Observer<'_> {
    fn pull(&self, url: &str) -> Result<Pull, ForgeError> {
        self.pulls
            .borrow_mut()
            .entry(url.to_owned())
            .or_insert_with(|| {
                self.forge
                    .pull(url)
                    .inspect_err(|_| self.issue("forge-pull", url))
            })
            .clone()
    }

    fn ready_pull(&self, url: &str, timeout: Duration) -> Result<Option<Pull>, ForgeError> {
        self.forge
            .ready_pull(url, timeout)
            .inspect_err(|_| self.issue("forge-worker-pull", url))
    }

    fn checks(&self, repo: &GithubRepo, sha: &CommitSha) -> Result<Vec<CheckState>, ForgeError> {
        self.checks
            .borrow_mut()
            .entry((repo.clone(), sha.clone()))
            .or_insert_with(|| {
                self.forge.checks(repo, sha).inspect_err(|_| {
                    self.issue("forge-checks", &format!("{repo}@{sha}"));
                })
            })
            .clone()
    }

    fn tag_exists(&self, repo: &GithubRepo, tag: &TagName) -> Result<bool, ForgeError> {
        self.forge.tag_exists(repo, tag)
    }

    fn tag_contains(
        &self,
        repo: &GithubRepo,
        tag: &TagName,
        sha: &CommitSha,
    ) -> Result<bool, ForgeError> {
        self.forge.tag_contains(repo, tag, sha)
    }
}
