use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use cm::commands::{self, Declaration, MergeGate, Remote};
use cm::forge::{
    CheckState, CommitSha, Forge, ForgeError, Gh, GithubRepo, Pull, PullState, TagName, ci_green,
};
use cm::host::Host;
use cm::lint::lint;
use cm::outcome::Outcome;
use cm::plan;
use cm::state::{Evidence, Lane, Phase};
use cm::store::{self, parse_target};
use cm::verdict::{self, CleanUpdateError, Lineage};
use jiff::Timestamp;
use sha2::{Digest, Sha256};

#[allow(dead_code)]
mod support;

#[path = "support/verdict.rs"]
mod review_fixture;

#[path = "support/readers.rs"]
mod readers;
use readers::both as sync;

impl readers::Twin for FakeForge {
    fn twin(&self, root: &Path) -> Self {
        FakeForge {
            campaign: self.campaign.as_ref().map(|_| root.to_path_buf()),
            ..self.clone()
        }
    }
}

impl readers::Twin for forge_fixture::FakeForge {
    fn twin(&self, root: &Path) -> Self {
        forge_fixture::FakeForge::twin(self, root)
    }
}

// For a `gh` script that keeps no state between calls.
impl readers::Twin for Gh {
    fn twin(&self, _: &Path) -> Self {
        Gh {
            program: self.program.clone(),
            timeout: self.timeout,
        }
    }
}

struct Fake {
    now: Timestamp,
}

impl Host for Fake {
    fn now(&self) -> Timestamp {
        self.now
    }

    fn free_bytes(&self, _: &Path) -> io::Result<u64> {
        Ok(100 << 30)
    }

    fn heavy_builds(&self) -> io::Result<u32> {
        Ok(0)
    }
}

fn at(now: &str) -> Fake {
    Fake {
        now: now.parse().unwrap(),
    }
}

/// GitHub as one PR at `head` with `mergeable_state` and these checks on it; `down` fails every read.
#[derive(Clone)]
struct FakeForge {
    head: String,
    state: PullState,
    merged_at: Option<String>,
    mergeable: &'static str,
    checks: Vec<(&'static str, &'static str)>,
    down: bool,
    base: Option<String>,
    base_checks: Vec<(&'static str, &'static str)>,
    parts: std::collections::BTreeMap<String, FakeForge>,
    tags: std::collections::BTreeMap<(String, String), std::collections::BTreeSet<String>>,
    branches: std::collections::BTreeMap<(String, String), std::collections::BTreeSet<String>>,
    campaign: Option<PathBuf>,
}

impl FakeForge {
    fn assert_unlocked(&self) {
        if let Some(root) = &self.campaign {
            assert_eq!(
                forge_fixture::lock_holder(root),
                None,
                "forge read held the campaign lock"
            );
        }
    }

    fn open(head: &str, checks: &[(&'static str, &'static str)]) -> Self {
        FakeForge {
            head: head.to_owned(),
            state: PullState::Open,
            merged_at: None,
            mergeable: "clean",
            checks: checks.to_vec(),
            down: false,
            base: None,
            base_checks: Vec::new(),
            parts: Default::default(),
            tags: Default::default(),
            branches: Default::default(),
            campaign: None,
        }
    }
}

impl Forge for FakeForge {
    fn pull(&self, url: &str) -> Result<Pull, ForgeError> {
        if let Some(part) = self.parts.get(url) {
            return part.pull(url);
        }
        if self.down {
            return Err(ForgeError::Exit(Some(1)));
        }
        Ok(Pull {
            state: self.state,
            merged_at: self.merged_at.clone(),
            merge_commit: (self.state == PullState::Merged)
                .then(|| CommitSha::new(self.head.clone())),
            head: Some(CommitSha::new(self.head.clone())),
            head_ref: None,
            head_repo: None,
            base: self.base.clone().map(CommitSha::new),
            mergeable_state: Some(self.mergeable.to_owned().into()),
        })
    }

    fn checks(&self, _repo: &GithubRepo, sha: &CommitSha) -> Result<Vec<CheckState>, ForgeError> {
        self.assert_unlocked();
        if let Some(part) = self.parts.values().find(|part| part.head == sha.as_str()) {
            return part.checks(_repo, sha);
        }
        if self.down {
            return Err(ForgeError::Exit(Some(1)));
        }
        let checks = if self.base.as_deref() == Some(sha.as_str()) {
            &self.base_checks
        } else {
            assert_eq!(
                sha.as_str(),
                self.head,
                "CI is read at the PR head or its base"
            );
            &self.checks
        };
        Ok(checks
            .iter()
            .map(|(name, state)| CheckState {
                name: (*name).to_owned(),
                state: (*state).to_owned().into(),
            })
            .collect())
    }

    fn latest_completed_checks(
        &self,
        _: &GithubRepo,
        _: &CommitSha,
        names: &[String],
    ) -> Result<Vec<CheckState>, ForgeError> {
        if self.down {
            return Err(ForgeError::Exit(Some(1)));
        }
        Ok(self
            .base_checks
            .iter()
            .filter(|(name, state)| {
                names.iter().any(|wanted| wanted == name)
                    && !["pending", "in_progress", "queued"].contains(state)
            })
            .map(|(name, state)| CheckState {
                name: (*name).into(),
                state: (*state).to_owned().into(),
            })
            .collect())
    }

    fn tag_exists(&self, repo: &GithubRepo, tag: &TagName) -> Result<bool, ForgeError> {
        self.assert_unlocked();
        if self.down {
            return Err(ForgeError::Exit(Some(1)));
        }
        Ok(self.tags.contains_key(&(repo.to_string(), tag.to_string())))
    }

    fn tag_contains(
        &self,
        repo: &GithubRepo,
        tag: &TagName,
        sha: &CommitSha,
    ) -> Result<bool, ForgeError> {
        self.assert_unlocked();
        if self.down {
            return Err(ForgeError::Exit(Some(1)));
        }
        let key = (repo.to_string(), tag.to_string());
        Ok(self
            .tags
            .get(&key)
            .or_else(|| self.branches.get(&key))
            .is_some_and(|shas| shas.contains(sha.as_str())))
    }
}

/// `sha256sum`'s hex digest of `path`, or of nothing when it does not exist.
fn sha256(path: &Path) -> String {
    Sha256::digest(fs::read(path).unwrap_or_default())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn rules(outcome: &Outcome) -> Vec<&'static str> {
    let mut rules: Vec<_> = outcome.violations.iter().map(|v| v.rule).collect();
    rules.sort_unstable();
    rules
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=cm", "-c", "user.email=cm@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

const STEP: &str = "01-a/u/S1";
const PR: &str = "https://github.com/o/r/pull/7";

struct Campaign {
    _temp: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
}

/// A campaign with the codex step S1 launched remotely and, with `pr`, at pr-open on PR 7.
fn campaign(host: &Fake, pr: bool) -> Campaign {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("campaign");
    assert!(commands::init(host, &root).unwrap().ok());
    git(&root, &["init", "-q"]);
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "head"]);
    let declaration = Declaration {
        lane: Some(Lane::Codex),
        ..Declaration::default()
    };
    assert!(
        commands::declare(host, &root.join(STEP), &declaration)
            .unwrap()
            .ok()
    );
    fs::write(root.join(STEP).join("kickoff.md"), "Build the thing.\n").unwrap();
    let remote = Remote {
        no_parts: None,
        coordinator: Some("session_a".into()),
        cap_min: None,
    };
    let launched = commands::launch_remote(host, &root, &target(), None, &remote).unwrap();
    assert!(launched.ok(), "{:?}", launched.violations);
    let c = Campaign {
        _temp: temp,
        root,
        repo,
    };
    if pr {
        let opened = commands::advance(
            host,
            &c.root,
            &target(),
            &Phase::PrOpen,
            &Evidence {
                pr: Some(PR.into()),
                sha: Some(c.head()),
                ..Evidence::default()
            },
            None,
            Some(&c.repo),
        )
        .unwrap();
        assert!(opened.ok(), "{:?}", opened.violations);
    }
    c
}

impl Campaign {
    fn head(&self) -> String {
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn report(&self, name: &str, head: &str, findings: &[&str], verdict: &str) -> PathBuf {
        let mut block = format!("head: {head}\n");
        for finding in findings {
            block.push_str(finding);
            block.push('\n');
        }
        // A report named for an Astra review dir is that review's report.md, beside its receipt.
        let rel = if name.starts_with("astra-review") {
            format!("{STEP}/evidence/{name}/report.md")
        } else {
            format!("drafts/{name}.md")
        };
        self.write(
            &rel,
            &format!("# Review\n\nProse.\n\n```cm-review\n{block}```\n\n{verdict}\n"),
        )
    }

    fn report_after_fixes(
        &self,
        name: &str,
        head: &str,
        findings: &[&str],
        verdict: &str,
        fixed: &[(usize, usize)],
    ) -> PathBuf {
        let answers: Vec<_> = fixed
            .iter()
            .flat_map(|&(round, count)| {
                (1..=count).map(move |id| {
                    format!("answer: R{round}.F{id} | src/lib.rs:{id} | fixed at {head}")
                })
            })
            .collect();
        if answers.is_empty() {
            return self.report(name, head, findings, verdict);
        }
        let block: Vec<_> = findings
            .iter()
            .copied()
            .chain(["confirm:"])
            .chain(answers.iter().map(String::as_str))
            .collect();
        self.report(name, head, &block, verdict)
    }

    fn receipt(&self, dir: &str, head: &str, model: &str, effort: &str) {
        self.receipt_with(dir, head, model, effort, |_| {});
    }

    /// An `astra-review.sh collect` receipt for a review that happened, changed by `edit`; its
    /// report_sha256 is that of `<dir>/report.md` when one is written.
    fn receipt_with(
        &self,
        dir: &str,
        head: &str,
        model: &str,
        effort: &str,
        edit: impl FnOnce(&mut serde_json::Value),
    ) {
        let mut receipt = serde_json::json!({
            "repo": "o/r",
            "pr": 7,
            "head": head,
            "requested": {"model": "gpt-6-astra", "effort": "xhigh"},
            "effective": {"model": model, "effort": effort, "source": "harness thread/read"},
            "thread_fresh": {"forkedFromId": null, "parentThreadId": null, "turns_in_thread": 1},
            "turn": {"status": "completed", "error": null},
            "report_sha256": sha256(&self.root.join(format!("{STEP}/evidence/{dir}/report.md"))),
            "verdict": "ACCEPT",
        });
        edit(&mut receipt);
        self.write(
            &format!("{STEP}/evidence/{dir}/receipt.json"),
            &serde_json::to_string_pretty(&receipt).unwrap(),
        );
    }

    fn state(&self) -> Phase {
        store::load_unit(&self.root.join("01-a/u")).unwrap().steps["S1"]
            .track
            .state
            .clone()
    }

    fn merge(&self, host: &Fake, gate: &MergeGate) -> Outcome {
        commands::advance_gated(
            host,
            &self.root,
            &target(),
            commands::Advance {
                to: &Phase::Merged,
                given: &Evidence {
                    sha: Some(self.head()),
                    ..Evidence::default()
                },
                file: None,
                repo: Some(&self.repo),
                part: None,
                by: &[],
            },
            gate,
        )
        .unwrap()
    }
}

fn target() -> store::Target {
    parse_target(STEP, true).unwrap()
}

fn record(host: &Fake, c: &Campaign, report: &Path, reviewer: &str) -> Outcome {
    verdict::record(host, &c.root, &target(), report, Some(reviewer), None).unwrap()
}

#[test]
#[should_panic(expected = "no lock file to watch at")]
fn the_lock_probe_has_no_answer_for_a_campaign_without_a_lock_file() {
    let dir = tempfile::tempdir().unwrap();
    forge_fixture::lock_holder(&dir.path().join("typo"));
}

#[test]
fn released_without_a_checkout_reads_tag_containment_from_the_forge() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let mut forge = FakeForge::open(&head, &[]);
    assert!(
        c.merge(
            &host,
            &MergeGate {
                forge: Some(&forge),
                waiver: Some(c.write("waiver.md", "Proceed with the merge.\n")),
                ..MergeGate::default()
            }
        )
        .ok()
    );
    let release = |forge: &FakeForge| {
        commands::advance_gated(
            &host,
            &c.root,
            &target(),
            commands::Advance {
                to: &Phase::Released,
                given: &Evidence {
                    tag: Some("v1.0.0".into()),
                    ..Evidence::default()
                },
                file: None,
                repo: None,
                part: None,
                by: &[],
            },
            &MergeGate {
                forge: Some(forge),
                ..MergeGate::default()
            },
        )
        .unwrap()
    };
    forge.campaign = Some(c.root.clone());
    forge
        .tags
        .insert(("o/r".into(), "v1.0.0".into()), Default::default());
    let before = sha256(&store::state_path(&c.root.join("01-a/u")));
    let journal = sha256(&c.root.join("JOURNAL.md"));
    assert_eq!(rules(&release(&forge)), ["tag-lineage"]);
    forge.down = true;
    assert_eq!(rules(&release(&forge)), ["evidence-tag"]);
    assert_eq!(sha256(&store::state_path(&c.root.join("01-a/u"))), before);
    assert_eq!(sha256(&c.root.join("JOURNAL.md")), journal);
    forge.down = false;
    forge
        .tags
        .insert(("o/r".into(), "v1.0.0".into()), [head].into());
    let released = release(&forge);
    assert!(released.ok(), "{:?}", released.violations);
    assert_eq!(c.state(), Phase::Released);
}

#[test]
fn released_without_a_checkout_refuses_a_containing_branch() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let mut forge = FakeForge::open(&head, &[]);
    assert!(
        c.merge(
            &host,
            &MergeGate {
                forge: Some(&forge),
                waiver: Some(c.write("waiver.md", "Proceed with the merge.\n")),
                ..MergeGate::default()
            }
        )
        .ok()
    );
    forge
        .branches
        .insert(("o/r".into(), "main".into()), [head].into());
    let before = sha256(&store::state_path(&c.root.join("01-a/u")));
    let journal = sha256(&c.root.join("JOURNAL.md"));
    let refused = commands::advance_gated(
        &host,
        &c.root,
        &target(),
        commands::Advance {
            to: &Phase::Released,
            given: &Evidence {
                tag: Some("main".into()),
                ..Evidence::default()
            },
            file: None,
            repo: None,
            part: None,
            by: &[],
        },
        &MergeGate {
            forge: Some(&forge),
            ..MergeGate::default()
        },
    )
    .unwrap();
    assert_eq!(rules(&refused), ["evidence-tag"]);
    assert_eq!(sha256(&store::state_path(&c.root.join("01-a/u"))), before);
    assert_eq!(sha256(&c.root.join("JOURNAL.md")), journal);
}

#[test]
fn a_tag_only_release_without_a_checkout_uses_its_declared_repository() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, false);
    let head = c.head();
    let step = parse_target("00-release/widget/1.0.0", false).unwrap();
    assert!(
        commands::declare(
            &host,
            &c.root.join("00-release/widget/1.0.0"),
            &Declaration {
                lane: Some(Lane::Coordinator),
                ships: commands::Ships {
                    github: Some("o/widget".parse().unwrap()),
                    ..commands::Ships::default()
                },
                ..Declaration::default()
            }
        )
        .unwrap()
        .ok()
    );
    let mut forge = FakeForge::open(&head, &[]);
    let release = |sha, forge: &FakeForge| {
        commands::advance_gated(
            &host,
            &c.root,
            &step,
            commands::Advance {
                to: &Phase::Released,
                given: &Evidence {
                    sha,
                    tag: Some("v1.0.0".into()),
                    ..Evidence::default()
                },
                file: None,
                repo: None,
                part: None,
                by: &[],
            },
            &MergeGate {
                forge: Some(forge),
                ..MergeGate::default()
            },
        )
        .unwrap()
    };
    forge
        .tags
        .insert(("o/widget".into(), "v1.0.0".into()), Default::default());
    assert_eq!(rules(&release(None, &forge)), ["evidence-missing"]);
    assert_eq!(rules(&release(Some(head.clone()), &forge)), ["tag-lineage"]);
    forge
        .tags
        .insert(("o/widget".into(), "v1.0.0".into()), [head.clone()].into());
    let released = release(Some(head.clone()), &forge);
    assert!(released.ok(), "{:?}", released.violations);
    assert_eq!(released.fields["evidence"]["sha"], head);
}

#[test]
fn record_computes_the_verdict_from_the_block() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let report = c.report(
        "r1",
        &head,
        &[
            "F1 | contract | introduced | src/lib.rs:40 | the refusal drops its reason",
            "F2 | contract | inherited | src/old.rs:3 | an old leak",
            "F3 | guideline | introduced | src/lib.rs:9-12 | a name the guidelines forbid",
        ],
        "FIX REQUIRED",
    );
    let recorded = record(&host, &c, &report, "astra");
    assert!(recorded.ok(), "{:?}", recorded.violations);
    assert_eq!(recorded.fields["verdict"], "FIX REQUIRED");
    assert_eq!(recorded.fields["blocking"], serde_json::json!(["R1.F1"]));
    assert_eq!(
        recorded.fields["followups"],
        serde_json::json!(["R1.F2", "R1.F3"])
    );
    let copy = c.root.join(recorded.fields["report"].as_str().unwrap());
    assert_eq!(copy, c.root.join(STEP).join("evidence/reviews/R1-astra.md"));
    assert_eq!(
        fs::read_to_string(&copy).unwrap(),
        fs::read_to_string(&report).unwrap()
    );
    let ledger = verdict::load(&c.root).unwrap();
    assert_eq!(ledger.reviews[0].pr.as_deref(), Some(PR));
    assert_eq!(
        rules(&record(&host, &c, &report, "claude")),
        vec!["review-duplicate"]
    );

    let inherited_only = c.report(
        "r2",
        &head,
        &["F1 | contract | inherited | src/old.rs:3 | an old leak"],
        "FIX REQUIRED",
    );
    let second = record(&host, &c, &inherited_only, "claude");
    assert_eq!(second.fields["verdict"], "ACCEPT");
    assert!(
        second
            .lines
            .iter()
            .any(|line| line.contains("the report says FIX REQUIRED")),
        "{:?}",
        second.lines
    );
    assert!(
        lint(&c.root).unwrap().ok(),
        "{:?}",
        lint(&c.root).unwrap().violations
    );
}

#[test]
fn record_rejects_a_report_without_a_well_formed_block() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let bare = c.write("drafts/bare.md", "# Review\n\nLooks fine.\n\nACCEPT\n");
    assert_eq!(
        rules(&record(&host, &c, &bare, "astra")),
        vec!["review-block"]
    );
    let bad = c.report(
        "bad",
        "nope",
        &["F1 | contract | new | src/a.rs | x"],
        "ACCEPT",
    );
    let refused = record(&host, &c, &bad, "astra");
    assert_eq!(
        rules(&refused),
        vec!["review-block", "review-block", "review-block"],
        "{:?}",
        refused.violations
    );
    let missing = verdict::record(
        &host,
        &c.root,
        &target(),
        &c.root.join("nope.md"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(rules(&missing), vec!["review-report"]);
    assert!(verdict::load(&c.root).unwrap().reviews.is_empty());
    assert!(!c.root.join(STEP).join("evidence/reviews").exists());
}

#[test]
fn merge_gate_needs_astra_a_cleared_review_and_green_ci_at_the_head() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let green = FakeForge::open(
        &head,
        &[("fmt, clippy, test", "success"), ("lint", "skipped")],
    );
    let gate = MergeGate {
        forge: Some(&green),
        ..MergeGate::default()
    };
    let bare = c.merge(&host, &gate);
    assert_eq!(
        rules(&bare),
        vec!["merge-gate", "merge-gate"],
        "{:?}",
        bare.violations
    );

    c.receipt(
        "astra-review-7-old",
        "0000000000000000000000000000000000000000",
        "gpt-6-astra",
        "xhigh",
    );
    c.receipt("astra-review-7-sol", &head, "gpt-6-sol", "xhigh");
    let fix = c.report(
        "astra-review-7",
        &head,
        &["F1 | contract | exposed | src/lib.rs:40 | now reachable"],
        "FIX REQUIRED",
    );
    assert!(record(&host, &c, &fix, "astra").ok());
    let refused = c.merge(&host, &gate);
    let messages: Vec<&str> = refused
        .violations
        .iter()
        .map(|v| v.message.as_str())
        .collect();
    assert_eq!(
        rules(&refused),
        vec!["merge-gate", "merge-gate"],
        "{messages:?}"
    );
    assert!(
        messages[0].contains("effective gpt-6-sol/xhigh"),
        "{messages:?}"
    );
    assert!(messages[1].contains("R1.F1 unresolved"), "{messages:?}");

    c.receipt("astra-review-7", &head, "gpt-6-astra", "xhigh");
    let ruling = c.write(
        &format!("{STEP}/evidence/coordinator-scope.md"),
        "- the edge is in scope\n",
    );
    let resolved = verdict::resolve(
        &host,
        &c.root,
        &target(),
        "F1",
        &ruling.to_string_lossy(),
        &ruling,
    )
    .unwrap();
    assert!(resolved.ok(), "{:?}", resolved.violations);
    assert_eq!(resolved.fields["id"], "R1.F1");
    let again = verdict::resolve(
        &host,
        &c.root,
        &target(),
        "R1.F1",
        "abcdef1",
        Path::new("abcdef1"),
    )
    .unwrap();
    assert_eq!(rules(&again), vec!["resolve-done"]);
    // Resolved findings are no ACCEPT, and a model lane's head needs Astra's and a Claude
    // reviewer's.
    assert!(
        c.merge(&host, &gate).violations[0]
            .message
            .contains("no astra or claude ACCEPT")
    );
    claude_accept(&host, &c, &head);
    astra_accept(&host, &c, &head);

    let red = FakeForge::open(&head, &[("fmt, clippy, test", "failure")]);
    let refused = c.merge(
        &host,
        &MergeGate {
            forge: Some(&red),
            ..MergeGate::default()
        },
    );
    assert_eq!(rules(&refused), vec!["merge-gate"]);
    assert!(
        refused.violations[0]
            .message
            .contains("fmt, clippy, test failure")
    );

    let merged = c.merge(&host, &gate);
    assert!(merged.ok(), "{:?}", merged.violations);
    assert_eq!(c.state(), Phase::Merged);
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.contains(&format!("- CI green at {head} (2 check(s))")),
        "{journal}"
    );
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn merge_gate_refuses_unknown_ci_unless_verified_and_overrides_only_with_evidence() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let accept = c.report(
        "astra-review-7",
        &head,
        &["F1 | taste | introduced | - | a nit"],
        "ACCEPT",
    );
    c.receipt("astra-review-7", &head, "gpt-6-astra", "xhigh");
    assert!(record(&host, &c, &accept, "astra").ok());
    claude_accept(&host, &c, &head);
    let down = FakeForge {
        down: true,
        ..FakeForge::open(&head, &[])
    };
    let offline = MergeGate {
        forge: Some(&down),
        ..MergeGate::default()
    };
    let refused = c.merge(&host, &offline);
    assert_eq!(rules(&refused), vec!["merge-gate"]);
    assert!(
        refused.violations[0].message.contains("--ci-verified"),
        "{:?}",
        refused.violations
    );
    let empty = c.write("ci.md", "");
    let empty_override = c.merge(
        &host,
        &MergeGate {
            waiver: Some(empty.clone()),
            ..MergeGate::default()
        },
    );
    assert_eq!(rules(&empty_override), vec!["evidence-file"]);
    let verified = c.write("ci.md", "CI run 41 green at the head.\n");
    let merged = c.merge(
        &host,
        &MergeGate {
            forge: Some(&down),
            ci_verified: Some(verified),
            ..MergeGate::default()
        },
    );
    assert!(merged.ok(), "{:?}", merged.violations);
    assert!(
        fs::read_to_string(c.root.join("JOURNAL.md"))
            .unwrap()
            .contains("- CI verified by ci.md (cannot read")
    );

    let other = campaign(&host, true);
    let why = other.write("waiver.md", "Owner: merge without the review; outage.\n");
    let waived = other.merge(
        &host,
        &MergeGate {
            waiver: Some(why),
            ..MergeGate::default()
        },
    );
    assert!(waived.ok(), "{:?}", waived.violations);
    let journal = fs::read_to_string(other.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.contains("- merge gate overridden by waiver.md"),
        "{journal}"
    );
    assert!(
        journal.contains("- waived: no Astra receipt.json"),
        "{journal}"
    );
}

#[test]
fn a_pi_step_merges_without_the_gate_and_refuses_its_flags() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let unit = c.root.join("01-a/u");
    let mut state = store::load_unit(&unit).unwrap();
    state.steps.get_mut("S1").unwrap().lane = Some(Lane::Pi);
    commands::write_unit(&unit, &state).unwrap();
    let why = c.write("waiver.md", "x\n");
    let flagged = c.merge(
        &host,
        &MergeGate {
            waiver: Some(why),
            ..MergeGate::default()
        },
    );
    assert_eq!(rules(&flagged), vec!["evidence-unexpected"]);
    assert!(c.merge(&host, &MergeGate::default()).ok());
}

#[test]
fn three_fix_required_rounds_with_falling_counts_do_not_block_or_queue() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let queue = sha256(&c.root.join("OWNER-QUEUE.md"));
    for (round, count) in [3, 2, 1].into_iter().enumerate() {
        let report = c.report_after_fixes(
            &format!("r{round}"),
            &format!("{round:08x}"),
            &review_fixture::BLOCKING[..count],
            "FIX REQUIRED",
            &[(round, if round == 0 { 0 } else { count + 1 })],
        );
        let recorded = record(&host, &c, &report, "astra");
        assert!(recorded.ok(), "{:?}", recorded.violations);
        assert_eq!(recorded.fields["rounds"], round + 1);
        assert_eq!(recorded.fields["converging"], true);
        assert_eq!(recorded.fields["blocked"], false);
        assert_eq!(recorded.fields["owner_queue"], serde_json::Value::Null);
    }
    assert_eq!(c.state(), Phase::PrOpen);
    assert_eq!(sha256(&c.root.join("OWNER-QUEUE.md")), queue);
}

#[test]
fn rising_counts_request_a_fresh_reader_until_one_is_recorded() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let first = c.report(
        "first",
        "aaaaaaa1",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
    );
    assert!(record(&host, &c, &first, "astra").ok());
    let rise = c.report_after_fixes(
        "rise",
        "bbbbbbb2",
        &review_fixture::BLOCKING[..2],
        "FIX REQUIRED",
        &[(1, 1)],
    );
    let recorded = record(&host, &c, &rise, "astra");
    assert_eq!(recorded.fields["converging"], false);
    assert_eq!(recorded.fields["blocked"], false);
    assert_eq!(recorded.fields["owner_queue"], serde_json::Value::Null);
    assert!(
        recorded
            .lines
            .iter()
            .any(|line| line == "converging: false")
    );
    let command = format!("cm review record {STEP} '<fresh-review-report>' --reviewer fresh-opus");
    for target in [None, Some(target())] {
        let next = plan::next_at(&c.root, target.as_ref(), None, host.now).unwrap();
        assert!(next.ok(), "{:?}", next.violations);
        assert_eq!(next.fields["fresh_readers"][0]["command"], command);
        assert_eq!(next.fields["fresh_readers"][0]["review"], "R2");
        assert!(next.lines.iter().any(|line| line
            == &format!("1. fresh reader {STEP}: independent Opus, high effort — `{command}`")));
    }
    // Another pass by the original reviewer does not substitute for an independent read.
    let falling = c.report_after_fixes(
        "falling",
        "ccccccc3",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
        &[(2, 2)],
    );
    assert!(record(&host, &c, &falling, "astra").ok());
    assert_eq!(
        plan::next(&c.root, None, None).unwrap().fields["fresh_readers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    file_review_question(&host, &c, STEP);
    let fresh = c.report_after_fixes("fresh", "ddddddd4", &[], "ACCEPT", &[(3, 1)]);
    assert!(record(&host, &c, &fresh, "fresh-opus").ok());
    assert_eq!(
        plan::next(&c.root, None, None).unwrap().fields["fresh_readers"],
        serde_json::json!([])
    );
}

#[test]
fn a_pr_open_stale_pin_stays_visible_with_a_pending_fresh_review() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let stale = review_fixture::stale_pin(&c.root, STEP);
    for count in 1..=2 {
        let report = c.report_after_fixes(
            &format!("r{count}"),
            &format!("{count:08x}"),
            &review_fixture::BLOCKING[..count],
            "FIX REQUIRED",
            &[(1, count - 1)],
        );
        assert!(record(&host, &c, &report, "astra").ok());
    }
    for target in [None, Some(target())] {
        let next = plan::next_at(&c.root, target.as_ref(), None, host.now).unwrap();
        assert_eq!(next.fields["steps"], serde_json::json!([]));
        assert_eq!(next.fields["fresh_readers"].as_array().unwrap().len(), 1);
        assert_eq!(next.fields["fresh_readers"][0]["target"], STEP);
        assert_eq!(
            next.fields["fresh_readers"][0]["command"],
            format!("cm review record {STEP} '<fresh-review-report>' --reviewer fresh-opus")
        );
        assert_eq!(next.fields["waiting"][0]["target"], STEP);
        assert_eq!(
            next.fields["waiting"][0]["waits_on"],
            serde_json::json!([stale])
        );
        assert_eq!(
            next.fields["waiting"][0]["command"],
            format!("cm next {STEP}")
        );
    }
    let units = plan::load_units(&c.root).unwrap();
    let card = cm::render::card(
        &c.root,
        host.now,
        "campaign",
        &units,
        &plan::summary(&c.root, &units),
    );
    assert!(
        card.lines()
            .any(|line| line == format!("1. `{STEP}` waits on {stale} — `cm next {STEP}`"))
    );
    let linted = lint(&c.root).unwrap();
    assert!(
        linted.fields["warnings"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(format!(
                "pin-unmet: {STEP}: {stale}; recheck with `cm next {STEP}`"
            )))
    );
}

#[test]
fn a_step_without_a_pr_still_requests_a_fresh_reader() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, false);
    for count in 1..=2 {
        let report = c.report_after_fixes(
            &format!("r{count}"),
            &format!("{count:08x}"),
            &review_fixture::BLOCKING[..count],
            "FIX REQUIRED",
            &[(1, count - 1)],
        );
        assert!(record(&host, &c, &report, "astra").ok());
    }
    for target in [None, Some(target())] {
        let next = plan::next(&c.root, target.as_ref(), None).unwrap();
        assert!(next.ok(), "{:?}", next.violations);
        let requests = next.fields["fresh_readers"].as_array().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["target"], STEP);
        assert_eq!(requests[0]["pr"], serde_json::Value::Null);
        assert_eq!(
            requests[0]["command"],
            format!("cm review record {STEP} '<fresh-review-report>' --reviewer fresh-opus")
        );
    }
}

#[test]
fn a_failing_fresh_read_queues_the_owner_without_replacing_an_unrelated_block() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    for cycle in 0..2 {
        for count in 1..=2 {
            let fixed = match (cycle, count) {
                (0, 1) => vec![],
                (1, 1) => vec![(2, 2), (3, 3)],
                _ => vec![(cycle * 3 + 1, 1)],
            };
            let report = c.report_after_fixes(
                &format!("normal{cycle}-{count}"),
                &format!("{cycle:07x}{count}"),
                &review_fixture::BLOCKING[..count],
                "FIX REQUIRED",
                &fixed,
            );
            assert!(record(&host, &c, &report, "astra").ok());
        }
        if cycle == 0 {
            assert!(
                commands::advance(
                    &host,
                    &c.root,
                    &target(),
                    &Phase::Blocked("ci".into()),
                    &Evidence::default(),
                    None,
                    None
                )
                .unwrap()
                .ok()
            );
        }
        let before = store::load_unit(&c.root.join("01-a/u")).unwrap().steps["S1"]
            .track
            .clone();
        let report = c.report_after_fixes(
            &format!("fresh{cycle}"),
            &format!("{cycle:07x}2"),
            &review_fixture::BLOCKING,
            "FIX REQUIRED",
            &[(cycle * 3 + 1, 1)],
        );
        let recorded = record(&host, &c, &report, "fresh-opus");
        assert!(recorded.ok(), "{:?}", recorded.violations);
        assert_eq!(recorded.fields["converging"], false);
        assert_eq!(recorded.fields["blocked"], false);
        assert_eq!(
            recorded.fields["owner_queue"],
            if cycle == 0 {
                serde_json::json!(1)
            } else {
                serde_json::Value::Null
            }
        );
        let after = store::load_unit(&c.root.join("01-a/u")).unwrap().steps["S1"]
            .track
            .clone();
        assert_eq!(after, before);
        assert_eq!(after.state, Phase::Blocked("ci".into()));
        assert_eq!(after.blocked_from, Some(Phase::PrOpen));
    }
    let queue = fs::read_to_string(c.root.join("OWNER-QUEUE.md")).unwrap();
    let titles: Vec<_> = cm::markdown::headings(&queue)
        .into_iter()
        .filter(|heading| heading.level == 2)
        .map(|heading| heading.text)
        .collect();
    assert_eq!(titles, ["1. 01-a/u/S1: non-converging fresh reader"]);
    let evidence = c.write("ci-fixed.md", "CI is green.\n");
    assert!(
        commands::unblock(&host, &c.root, &target(), Some(&evidence))
            .unwrap()
            .ok()
    );
    assert_eq!(c.state(), Phase::PrOpen);
    assert_eq!(
        fs::read_to_string(c.root.join("OWNER-QUEUE.md")).unwrap(),
        queue
    );
    assert!(cm::templates::queue_open_in(&c.root).unwrap());
}

#[test]
fn a_fresh_read_without_a_pending_request_uses_the_previous_report() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let report = c.report(
        "normal",
        "aaaaaaa1",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
    );
    assert!(record(&host, &c, &report, "astra").ok());
    assert_eq!(
        plan::next(&c.root, None, None).unwrap().fields["fresh_readers"],
        serde_json::json!([])
    );
    let fresh = c.report_after_fixes(
        "fresh",
        "bbbbbbb2",
        &review_fixture::BLOCKING[..2],
        "FIX REQUIRED",
        &[(1, 1)],
    );
    let recorded = record(&host, &c, &fresh, "fresh-opus");
    assert!(recorded.ok(), "{:?}", recorded.violations);
    assert_eq!(recorded.fields["converging"], false);
    assert_eq!(recorded.fields["blocked"], true);
    assert_eq!(recorded.fields["owner_queue"], 1);
    let again = c.report_after_fixes(
        "fresh-again",
        "ccccccc3",
        &review_fixture::BLOCKING,
        "FIX REQUIRED",
        &[(2, 2)],
    );
    let duplicate_escalation = record(&host, &c, &again, "fresh-opus");
    assert!(
        duplicate_escalation.ok(),
        "{:?}",
        duplicate_escalation.violations
    );
    assert_eq!(duplicate_escalation.fields["converging"], false);
    assert_eq!(
        duplicate_escalation.fields["owner_queue"],
        serde_json::Value::Null
    );
}

#[test]
fn fresh_read_baselines_use_the_head_maximum_in_either_recording_order() {
    let host = at("2026-10-25T06:00:00Z");
    for pending in [false, true] {
        for reverse in [false, true] {
            for fresh_count in [2, 3] {
                let c = campaign(&host, true);
                let older = c.report(
                    "older",
                    "eeeeeee0",
                    &review_fixture::BLOCKING,
                    "FIX REQUIRED",
                );
                assert!(record(&host, &c, &older, "gpt-other").ok());
                if pending {
                    for (reviewer, head, fixed) in
                        [("sol", "aaaaaaa0", 3), ("terra", "bbbbbbb0", 0)]
                    {
                        let report = c.report_after_fixes(
                            &format!("initial-{reviewer}"),
                            head,
                            &[],
                            "ACCEPT",
                            &[(1, fixed)],
                        );
                        assert!(record(&host, &c, &report, reviewer).ok());
                    }
                }
                let mut reports = [("sol", 1), ("terra", 2)];
                if reverse {
                    reports.reverse();
                }
                for (reviewer, count) in reports {
                    let report = c.report_after_fixes(
                        reviewer,
                        "ccccccc1",
                        &review_fixture::BLOCKING[..count],
                        "FIX REQUIRED",
                        &[(1, if pending { 0 } else { 3 })],
                    );
                    assert!(record(&host, &c, &report, reviewer).ok());
                }
                assert_eq!(
                    plan::next(&c.root, None, None).unwrap().fields["fresh_readers"]
                        .as_array()
                        .unwrap()
                        .len(),
                    usize::from(pending)
                );
                let first = if pending { 4 } else { 2 };
                let first_count = if reverse { 2 } else { 1 };
                let fresh = c.report_after_fixes(
                    "fresh",
                    "ddddddd2",
                    &review_fixture::BLOCKING[..fresh_count],
                    "FIX REQUIRED",
                    &[(first, first_count), (first + 1, 3 - first_count)],
                );
                let recorded = record(&host, &c, &fresh, "fresh-opus");
                assert!(recorded.ok(), "{:?}", recorded.violations);
                let escalating = fresh_count > 2;
                assert_eq!(
                    recorded.fields["converging"], !escalating,
                    "pending={pending}, reverse={reverse}, fresh_count={fresh_count}"
                );
                assert_eq!(recorded.fields["blocked"], escalating);
                assert_eq!(
                    recorded.fields["owner_queue"],
                    if escalating {
                        serde_json::json!(1)
                    } else {
                        serde_json::Value::Null
                    }
                );
                assert_eq!(
                    c.state(),
                    if escalating {
                        Phase::Blocked("non-convergence".into())
                    } else {
                        Phase::PrOpen
                    }
                );
                assert_eq!(cm::templates::queue_open_in(&c.root).unwrap(), escalating);
            }
        }
    }
}

#[test]
fn a_fresh_read_without_a_previous_report_has_no_convergence_verdict() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let report = c.report(
        "fresh",
        "aaaaaaa1",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
    );
    let recorded = record(&host, &c, &report, "fresh-opus");
    assert!(recorded.ok(), "{:?}", recorded.violations);
    assert_eq!(recorded.fields["converging"], serde_json::Value::Null);
    assert_eq!(recorded.fields["blocked"], false);
    assert_eq!(recorded.fields["owner_queue"], serde_json::Value::Null);
}

#[test]
fn a_fresh_round_compares_with_its_trigger_and_each_block_queues_the_owner() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    for cycle in 0..2 {
        for count in 1..=2 {
            let fixed = match (cycle, count) {
                (0, 1) => vec![],
                (1, 1) => vec![(2, 2), (3, 3)],
                _ => vec![(cycle * 3 + 1, 1)],
            };
            let report = c.report_after_fixes(
                &format!("normal{cycle}-{count}"),
                &format!("{cycle:07x}{count}"),
                &review_fixture::BLOCKING[..count],
                "FIX REQUIRED",
                &fixed,
            );
            assert!(record(&host, &c, &report, "sol").ok());
        }
        let report = c.report_after_fixes(
            &format!("fresh{cycle}"),
            &format!("{cycle:07x}2"),
            &review_fixture::BLOCKING,
            "FIX REQUIRED",
            &[(cycle * 3 + 1, 1)],
        );
        let recorded = record(&host, &c, &report, "fresh-opus");
        assert!(recorded.ok(), "{:?}", recorded.violations);
        assert_eq!(recorded.fields["converging"], false);
        assert_eq!(recorded.fields["blocked"], true);
        assert_eq!(recorded.fields["owner_queue"], cycle + 1);
        assert_eq!(c.state(), Phase::Blocked("non-convergence".into()));
        if cycle == 0 {
            assert!(
                cm::ledger::owner_queue_answer(&host, &c.root, 1, "Continue with the fix.")
                    .unwrap()
                    .ok()
            );
            let evidence = c.write("decision.md", "Continue with the fix.\n");
            assert!(
                commands::unblock(&host, &c.root, &target(), Some(&evidence))
                    .unwrap()
                    .ok()
            );
        }
    }
    let queue = fs::read_to_string(c.root.join("OWNER-QUEUE.md")).unwrap();
    let titles: Vec<_> = cm::markdown::headings(&queue)
        .into_iter()
        .filter(|heading| heading.level == 2)
        .map(|heading| heading.text)
        .collect();
    assert_eq!(titles, ["2. 01-a/u/S1: non-converging fresh reader"]);
}

#[test]
fn a_refused_owner_queue_escalation_leaves_no_orphan_report() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let first = c.report(
        "first",
        "aaaaaaa1",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
    );
    assert!(record(&host, &c, &first, "astra").ok());
    let rise = c.report_after_fixes(
        "rise",
        "bbbbbbb2",
        &review_fixture::BLOCKING[..2],
        "FIX REQUIRED",
        &[(1, 1)],
    );
    assert!(record(&host, &c, &rise, "astra").ok());
    let resume = fs::read_to_string(c.root.join("RESUME.md")).unwrap();
    fs::write(c.root.join("RESUME.md"), "Missing banner.\n").unwrap();
    let report = c.report_after_fixes(
        "fresh",
        "bbbbbbb2",
        &review_fixture::BLOCKING,
        "FIX REQUIRED",
        &[(1, 1)],
    );
    let refused = record(&host, &c, &report, "fresh-opus");
    assert_eq!(rules(&refused), vec!["resume-banner"]);
    assert!(
        !c.root
            .join(STEP)
            .join("evidence/reviews/R3-fresh-opus.md")
            .exists()
    );
    fs::write(c.root.join("RESUME.md"), resume).unwrap();
    let retried = record(&host, &c, &report, "fresh-opus");
    assert!(retried.ok(), "{:?}", retried.violations);
    assert_eq!(retried.fields["owner_queue"], 1);
}

#[test]
fn counts_compare_the_same_reviewer_and_pr_and_include_accepted_rounds() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let first = c.report(
        "first",
        "aaaaaaa1",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
    );
    assert!(record(&host, &c, &first, "astra").ok());
    let other = c.report_after_fixes(
        "other",
        "bbbbbbb2",
        &review_fixture::BLOCKING,
        "FIX REQUIRED",
        &[(1, 1)],
    );
    assert_eq!(
        record(&host, &c, &other, "claude").fields["converging"],
        true
    );
    let equal = c.report_after_fixes(
        "equal",
        "ccccccc3",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
        &[(2, 3)],
    );
    assert_eq!(
        record(&host, &c, &equal, "astra").fields["converging"],
        true
    );
    file_review_question(&host, &c, STEP);
    let accepted = c.report_after_fixes("accepted", "ddddddd4", &[], "ACCEPT", &[(3, 1)]);
    assert!(record(&host, &c, &accepted, "astra").ok());
    let returned = c.report(
        "returned",
        "eeeeeee5",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
    );
    assert_eq!(
        record(&host, &c, &returned, "astra").fields["converging"],
        false
    );
    let mut unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    unit.steps.get_mut("S1").unwrap().track.evidence.pr =
        Some("https://github.com/o/r/pull/8".into());
    commands::write_unit(&c.root.join("01-a/u"), &unit).unwrap();
    let changed_pr = c.report(
        "changed-pr",
        "fffffff6",
        &review_fixture::BLOCKING,
        "FIX REQUIRED",
    );
    assert_eq!(
        record(&host, &c, &changed_pr, "astra").fields["converging"],
        true
    );
    assert_eq!(
        plan::next(&c.root, None, None).unwrap().fields["fresh_readers"],
        serde_json::json!([])
    );
}

#[test]
fn part_rounds_use_the_parts_pr_and_do_not_mix_counts() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let amendment = commands::Amendment {
        parts: vec!["-one".into(), "two".into()],
        ..Default::default()
    };
    assert!(
        commands::amend(&host, &c.root, &target(), &amendment)
            .unwrap()
            .ok()
    );
    let second_pr = "https://github.com/o/r/pull/8";
    assert!(
        commands::advance_gated(
            &host,
            &c.root,
            &target(),
            commands::Advance {
                to: &Phase::PrOpen,
                given: &Evidence {
                    pr: Some(second_pr.into()),
                    sha: Some(c.head()),
                    ..Default::default()
                },
                file: None,
                repo: Some(&c.repo),
                part: Some("two"),
                by: &[],
            },
            &MergeGate::default()
        )
        .unwrap()
        .ok()
    );
    let report = c.report(
        "first",
        "aaaaaaa1",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
    );
    let before = sha256(&c.root.join(".cm/verdicts.json"));
    assert_eq!(
        rules(&record(&host, &c, &report, "astra")),
        vec!["review-part"]
    );
    let unknown = verdict::record(
        &host,
        &c.root,
        &target(),
        &report,
        Some("astra"),
        Some("missing"),
    )
    .unwrap();
    assert_eq!(rules(&unknown), vec!["part-unknown"]);
    assert_eq!(sha256(&c.root.join(".cm/verdicts.json")), before);
    file_review_question(&host, &c, STEP);
    for (part, count, round, converging, fixed) in [
        ("-one", 1, 1, true, (0, 0)),
        ("two", 3, 1, true, (0, 0)),
        ("-one", 2, 2, false, (1, 1)),
        ("two", 2, 2, true, (2, 3)),
    ] {
        let report = c.report_after_fixes(
            &format!("{part}{round}"),
            &format!("{round:07x}{}", if part == "-one" { "a" } else { "b" }),
            &review_fixture::BLOCKING[..count],
            "FIX REQUIRED",
            &[fixed],
        );
        let recorded = verdict::record(
            &host,
            &c.root,
            &target(),
            &report,
            Some("astra"),
            Some(part),
        )
        .unwrap();
        assert!(recorded.ok(), "{:?}", recorded.violations);
        assert_eq!(recorded.fields["rounds"], round);
        assert_eq!(recorded.fields["converging"], converging);
    }
    let reviews = verdict::load(&c.root).unwrap().reviews;
    assert_eq!(reviews[0].part.as_deref(), Some("-one"));
    assert_eq!(reviews[0].pr.as_deref(), Some(PR));
    assert_eq!(reviews[1].part.as_deref(), Some("two"));
    assert_eq!(reviews[1].pr.as_deref(), Some(second_pr));
    let next = plan::next(&c.root, None, None).unwrap();
    assert_eq!(next.fields["fresh_readers"][0]["part"], "-one");
    assert_eq!(
        next.fields["fresh_readers"][0]["command"],
        format!(
            "cm review record {STEP} '<fresh-review-report>' --reviewer fresh-opus --part=-one"
        )
    );
    let duplicate = verdict::record(
        &host,
        &c.root,
        &target(),
        &c.root.join(reviews[0].report.as_str()),
        Some("astra"),
        Some("two"),
    )
    .unwrap();
    assert_eq!(rules(&duplicate), vec!["review-duplicate"]);
    let report = c.report_after_fixes("cli-part", "ccccccc3", &[], "ACCEPT", &[(3, 2)]);
    let command = next.fields["fresh_readers"][0]["command"]
        .as_str()
        .unwrap()
        .replacen(
            "cm ",
            &format!(
                "'{}' -C '{}' --json ",
                env!("CARGO_BIN_EXE_cm"),
                c.root.display()
            ),
            1,
        )
        .replace(
            "'<fresh-review-report>'",
            &format!("'{}'", report.display()),
        );
    let output = Command::new("sh").args(["-c", &command]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let saved: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(saved["part"], "-one");
    assert_eq!(
        verdict::load(&c.root)
            .unwrap()
            .reviews
            .last()
            .unwrap()
            .pr
            .as_deref(),
        Some(PR)
    );
}

#[test]
fn the_fix_pass_cap_ignores_accepts_second_reviewers_and_earlier_prs() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    file_review_question(&host, &c, STEP);
    let old = c.report(
        "old",
        "aaaaaaaa",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
    );
    assert!(record(&host, &c, &old, "astra").ok());
    let mut unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    unit.steps.get_mut("S1").unwrap().track.evidence.pr =
        Some("https://github.com/o/r/pull/8".into());
    commands::write_unit(&c.root.join("01-a/u"), &unit).unwrap();
    for round in 1..=10 {
        for (kind, count) in [("astra", 1), ("claude", 2)] {
            let fixed = if round == 1 {
                vec![]
            } else {
                vec![(2 * round - 2, 1), (2 * round - 1, 2)]
            };
            let report = c.report_after_fixes(
                &format!("{kind}{round}"),
                &format!("{round:040x}"),
                &review_fixture::BLOCKING[..count],
                "FIX REQUIRED",
                &fixed,
            );
            let recorded = record(&host, &c, &report, kind);
            assert!(recorded.ok(), "{:?}", recorded.violations);
            assert_eq!(recorded.fields["passes"], round);
        }
    }
    for round in 1..=11 {
        let fixed = if round == 1 {
            vec![(20, 1), (21, 2)]
        } else {
            vec![]
        };
        let report = c.report_after_fixes(
            &format!("accept{round}"),
            &format!("{round:039x}a"),
            &[],
            "ACCEPT",
            &fixed,
        );
        let accepted = record(&host, &c, &report, "astra");
        assert!(accepted.ok(), "{:?}", accepted.violations);
        assert_eq!(accepted.fields["passes"], 10);
    }
    let report = c.report(
        "r11",
        "bbbbbbb1",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
    );
    let paths = [
        ".cm/verdicts.json",
        "JOURNAL.md",
        "OWNER-QUEUE.md",
        "RESUME.md",
    ];
    let before = paths.map(|path| sha256(&c.root.join(path)));
    let number = verdict::load(&c.root).unwrap().reviews.len() + 1;
    let refused = record(&host, &c, &report, "astra");
    assert_eq!(rules(&refused), vec!["review-cap"]);
    assert_eq!(
        refused.violations[0].message,
        "session cap of 10 passes; an 11th fix pass on the current PR is refused; an owner ruling raises it: `cm review cap-raise <step> --by <1-3> --ruling <file>`"
    );
    assert_eq!(paths.map(|path| sha256(&c.root.join(path))), before);
    assert!(
        !c.root
            .join(STEP)
            .join(format!("evidence/reviews/R{number}-astra.md"))
            .exists()
    );
}

#[test]
fn fresh_reader_items_stop_when_the_step_is_merged() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    for count in 1..=2 {
        let report = c.report_after_fixes(
            &format!("r{count}"),
            &format!("{count:08x}"),
            &review_fixture::BLOCKING[..count],
            "FIX REQUIRED",
            &[(1, count - 1)],
        );
        assert!(record(&host, &c, &report, "astra").ok());
    }
    assert_eq!(
        plan::next(&c.root, None, None).unwrap().fields["fresh_readers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    for phase in [Phase::Merged, Phase::Released, Phase::Deployed] {
        let mut unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
        unit.steps.get_mut("S1").unwrap().track.state = phase;
        commands::write_unit(&c.root.join("01-a/u"), &unit).unwrap();
        assert_eq!(
            plan::next(&c.root, None, None).unwrap().fields["fresh_readers"],
            serde_json::json!([])
        );
    }
}

#[test]
fn merge_gate_repair_commands_select_the_part_in_advance_and_sync() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let amendment = commands::Amendment {
        parts: vec!["-one".into(), "two".into()],
        ..Default::default()
    };
    assert!(
        commands::amend(&host, &c.root, &target(), &amendment)
            .unwrap()
            .ok()
    );
    let head = c.head();
    let forge = FakeForge::open(&head, &[("test", "success")]);
    let gate = MergeGate {
        forge: Some(&forge),
        ..Default::default()
    };
    let advance = || {
        commands::advance_gated(
            &host,
            &c.root,
            &target(),
            commands::Advance {
                to: &Phase::Merged,
                given: &Evidence {
                    sha: Some(head.clone()),
                    ..Default::default()
                },
                file: None,
                repo: Some(&c.repo),
                part: Some("-one"),
                by: &[],
            },
            &gate,
        )
        .unwrap()
    };
    let missing = advance();
    assert!(missing.violations.iter().any(|violation| violation.message
        == format!(
            "no review of {head} is recorded; `cm review record {STEP} <report> --reviewer <astra|claude> --part=-one`"
        )));
    let report = c.report("astra-review-7-part", &head, &[], "ACCEPT");
    c.receipt("astra-review-7-part", &head, "gpt-6-astra", "xhigh");
    let unrecorded = advance();
    let expected = format!(
        "cm review record {STEP} {STEP}/evidence/astra-review-7-part/report.md --reviewer astra --part=-one"
    );
    assert!(
        unrecorded
            .violations
            .iter()
            .any(|violation| violation.message.split('`').any(|text| text == expected))
    );
    let merged = FakeForge {
        state: PullState::Merged,
        ..forge
    };
    let synced = sync(&host, &merged, &c.root).unwrap();
    assert!(
        synced
            .violations
            .iter()
            .any(|violation| violation.message.split('`').any(|text| text == expected))
    );
    let saved = verdict::record(
        &host,
        &c.root,
        &target(),
        &report,
        Some("astra"),
        Some("-one"),
    )
    .unwrap();
    assert!(saved.ok(), "{:?}", saved.violations);
}

#[test]
fn a_legacy_third_fix_block_and_review_without_a_part_still_load_and_unblock() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let report = c.report("legacy", "aaaaaaa1", &[], "ACCEPT");
    assert!(record(&host, &c, &report, "astra").ok());
    let saved: serde_json::Value = store::read_json(&c.root.join(".cm/verdicts.json")).unwrap();
    assert!(saved["reviews"][0].get("part").is_none());
    assert_eq!(verdict::load(&c.root).unwrap().reviews[0].part, None);
    assert!(
        commands::advance(
            &host,
            &c.root,
            &target(),
            &Phase::Blocked("third-fix".into()),
            &Evidence::default(),
            None,
            None
        )
        .unwrap()
        .ok()
    );
    assert_eq!(c.state(), Phase::Blocked("third-fix".into()));
    let evidence = c.write("ruling.md", "Continue the review.\n");
    assert!(
        commands::unblock(&host, &c.root, &target(), Some(&evidence))
            .unwrap()
            .ok()
    );
    assert_eq!(c.state(), Phase::PrOpen);
}

#[test]
fn rulings_append_to_the_scope_file_and_the_brief_carries_it() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, false);
    let without = verdict::brief(&c.root, &target()).unwrap();
    assert!(without.fields["scope"].is_null());
    assert!(
        without.fields["brief"]
            .as_str()
            .unwrap()
            .contains("No rulings are recorded")
    );
    let first = verdict::ruling(&host, &c.root, &target(), "the sha2 edge is in scope").unwrap();
    assert!(first.ok(), "{:?}", first.violations);
    let later = at("2026-10-26T01:00:00Z");
    assert!(
        verdict::ruling(&later, &c.root, &target(), "--attach stays refused")
            .unwrap()
            .ok()
    );
    assert_eq!(
        rules(&verdict::ruling(&later, &c.root, &target(), "two\nlines").unwrap()),
        vec!["ledger-field"]
    );
    let scope =
        fs::read_to_string(c.root.join(STEP).join("evidence/coordinator-scope.md")).unwrap();
    assert_eq!(
        scope,
        "# Scope and coordinator rulings: 01-a/u/S1\n\n- 2026-10-25: the sha2 edge is in scope\n- 2026-10-26: --attach stays refused\n"
    );
    let brief = verdict::brief(&c.root, &target()).unwrap();
    assert_eq!(
        brief.fields["brief"],
        format!(
            "Build the thing.\n\n{}\n\n{}",
            verdict::SCOPE_HEADING,
            scope.trim_end()
        )
    );
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(journal.contains("— ruling 01-a/u/S1"));
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn next_and_sync_flag_a_stalled_codex_launch_and_a_dirty_pr() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, false);
    let soon = plan::next_at(&c.root, None, None, at("2026-10-25T07:59:00Z").now).unwrap();
    assert_eq!(soon.fields["stalled"], serde_json::json!([]));
    let late = plan::next_at(&c.root, None, None, at("2026-10-25T08:30:00Z").now).unwrap();
    assert_eq!(late.fields["stalled"][0]["target"], STEP);
    assert_eq!(late.fields["stalled"][0]["since"], "2026-10-25T06:00:00Z");
    assert_eq!(late.fields["stalled"][0]["hours"], 2.5);
    assert!(
        late.lines
            .iter()
            .any(|line| line.starts_with("1. stalled 01-a/u/S1: codex launch with no PR"))
    );
    let limits = fs::read_to_string(c.root.join("LIMITS.toml"))
        .unwrap()
        .replace("codex_stall_hours = 2", "codex_stall_hours = 3");
    fs::write(c.root.join("LIMITS.toml"), limits).unwrap();
    let raised = plan::next_at(&c.root, None, None, at("2026-10-25T08:30:00Z").now).unwrap();
    assert_eq!(raised.fields["stalled"], serde_json::json!([]));

    let late_host = at("2026-10-25T10:00:00Z");
    let opened = commands::advance(
        &late_host,
        &c.root,
        &target(),
        &Phase::PrOpen,
        &Evidence {
            pr: Some(PR.into()),
            sha: Some(c.head()),
            ..Evidence::default()
        },
        None,
        Some(&c.repo),
    )
    .unwrap();
    assert!(opened.ok());
    let dirty = FakeForge {
        mergeable: "dirty",
        ..FakeForge::open(&c.head(), &[])
    };
    let synced = sync(&late_host, &dirty, &c.root).unwrap();
    assert!(synced.ok(), "{:?}", synced.violations);
    assert_eq!(synced.fields["stalled"], serde_json::json!([]));
    assert_eq!(synced.fields["dirty"][0]["target"], STEP);
    assert_eq!(synced.fields["dirty"][0]["pr"], PR);
    assert!(
        synced
            .lines
            .iter()
            .any(|line| line.starts_with("dirty 01-a/u/S1: https://github.com/o/r/pull/7"))
    );
    let next = plan::next_at(&c.root, None, None, late_host.now).unwrap();
    assert_eq!(
        next.fields["dirty"][0]["observed_at"],
        "2026-10-25T10:00:00Z"
    );
    let clean = FakeForge::open(&c.head(), &[]);
    assert_eq!(
        sync(&late_host, &clean, &c.root).unwrap().fields["dirty"],
        serde_json::json!([])
    );
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn followups_list_every_non_blocking_finding_and_close_one() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let report = c.report(
        "r1",
        &head,
        &[
            "F1 | contract | introduced | src/lib.rs:40 | blocking",
            "F2 | guideline | introduced | src/lib.rs:9 | rename it",
            "F3 | contract | inherited | src/old.rs:3 | an old leak",
        ],
        "FIX REQUIRED",
    );
    assert!(record(&host, &c, &report, "astra").ok());
    let all = verdict::followups(&c.root, false).unwrap();
    let ids: Vec<&str> = all.fields["followups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|followup| followup["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["R1.F2", "R1.F3"]);
    assert_eq!(all.fields["followups"][1]["pr"], PR);
    assert_eq!(all.fields["followups"][1]["origin"], "inherited");
    assert_eq!(all.fields["followups"][1]["status"], "open");
    assert_eq!(
        all.lines[0],
        "R1.F2 open 01-a/u/S1 o/r#7 guideline/introduced src/lib.rs:9 — rename it"
    );
    assert_eq!(
        rules(&verdict::close_followup(&host, &c.root, "R1.F1", "abc1234").unwrap()),
        vec!["followup-blocking"]
    );
    assert_eq!(
        rules(&verdict::close_followup(&host, &c.root, "R9.F2", "abc1234").unwrap()),
        vec!["finding-unknown"]
    );
    let closed = verdict::close_followup(&host, &c.root, "R1.F2", "fixed in abc1234").unwrap();
    assert!(closed.ok(), "{:?}", closed.violations);
    assert_eq!(
        rules(&verdict::close_followup(&host, &c.root, "R1.F2", "again").unwrap()),
        vec!["followup-closed"]
    );
    let listed = verdict::followups(&c.root, false).unwrap();
    assert_eq!(listed.fields["followups"][0]["status"], "closed");
    let epoch = verdict::followups(&c.root, true).unwrap();
    assert_eq!(epoch.fields["followups"].as_array().unwrap().len(), 1);
    assert_eq!(epoch.lines[0], "### o/r");
    assert_eq!(
        epoch.lines[2],
        "- [ ] `src/old.rs:3` (contract, inherited): an old leak — R1.F3, 01-a/u/S1 o/r#7"
    );
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn sync_holds_a_codex_merge_at_pr_open_until_its_gate_holds() {
    for merged_at in [Some(review_fixture::MERGED_AT), None] {
        let host = at("2026-10-25T06:00:00Z");
        let c = campaign(&host, true);
        let head = c.head();
        let merged = FakeForge {
            state: PullState::Merged,
            merged_at: merged_at.map(str::to_owned),
            ..FakeForge::open(&head, &[("fmt, clippy, test", "success")])
        };
        let held = sync(&host, &merged, &c.root).unwrap();
        assert_eq!(
            rules(&held),
            vec!["merge-gate", "merge-gate"],
            "{:?}",
            held.violations
        );
        assert_eq!(c.state(), Phase::PrOpen);
        let accept = c.report("astra-review-7", &head, &[], "ACCEPT");
        c.receipt("astra-review-7", &head, "gpt-6-astra", "xhigh");
        assert!(record(&host, &c, &accept, "astra").ok());
        claude_accept(&host, &c, &head);
        let later = at("2026-10-25T07:00:00Z");
        let moved = sync(&later, &merged, &c.root).unwrap();
        assert!(moved.ok(), "{:?}", moved.violations);
        assert_eq!(c.state(), Phase::Merged);
        let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
        let track = &unit.steps["S1"].track;
        assert_eq!(track.evidence.merged_at.as_deref(), merged_at);
        assert_eq!(track.since, cm::host::instant(later.now()));
        assert_eq!(
            unit.history.last().unwrap().evidence.merged_at.as_deref(),
            merged_at
        );
        let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
        let suffix = merged_at
            .map(|at| format!("; merged_at {at}"))
            .unwrap_or_default();
        assert_eq!(
            journal
                .lines()
                .find(|line| line.starts_with("- 01-a/u/S1: pr-open → merged ")),
            Some(format!("- {STEP}: pr-open → merged (sha {head}{suffix})").as_str()),
        );
        assert!(sync(&later, &merged, &c.root).unwrap().ok());
        let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
        assert_eq!(
            card.split("## In flight\n\n")
                .nth(1)
                .unwrap()
                .split("\n## ")
                .next()
                .unwrap()
                .trim(),
            "Nothing is in flight."
        );
    }
}

#[test]
fn advance_merged_with_pr_records_merge_time_and_refuses_a_different_pr() {
    for (state, reported, expected) in [
        (
            PullState::Merged,
            Some(review_fixture::MERGED_AT),
            Some(review_fixture::MERGED_AT),
        ),
        (PullState::Merged, None, None),
        (PullState::Open, Some(review_fixture::MERGED_AT), None),
    ] {
        let host = at("2026-10-25T06:00:00Z");
        let c = campaign(&host, true);
        let head = c.head();
        let report = c.report("astra-review-7", &head, &[], "ACCEPT");
        c.receipt("astra-review-7", &head, "gpt-6-astra", "xhigh");
        assert!(record(&host, &c, &report, "astra").ok());
        claude_accept(&host, &c, &head);
        let forge = FakeForge {
            state,
            merged_at: reported.map(str::to_owned),
            ..FakeForge::open(&head, &[("test", "success")])
        };
        let later = at("2026-10-25T07:00:00Z");
        let advance = |pr: &str| {
            commands::advance_gated(
                &later,
                &c.root,
                &target(),
                commands::Advance {
                    to: &Phase::Merged,
                    given: &Evidence {
                        sha: Some(head.clone()),
                        pr: Some(pr.into()),
                        ..Evidence::default()
                    },
                    file: None,
                    repo: Some(&c.repo),
                    part: None,
                    by: &[],
                },
                &MergeGate {
                    forge: Some(&forge),
                    ..MergeGate::default()
                },
            )
            .unwrap()
        };
        let before = store::load_unit(&c.root.join("01-a/u")).unwrap();
        let refused = advance(review_fixture::OTHER_PR);
        assert_eq!(rules(&refused), ["evidence-pr"]);
        assert_eq!(store::load_unit(&c.root.join("01-a/u")).unwrap(), before);
        let moved = advance(PR);
        assert!(moved.ok(), "{:?}", moved.violations);
        let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
        assert_eq!(
            unit.steps["S1"].track.evidence.merged_at.as_deref(),
            expected
        );
        assert_eq!(unit.steps["S1"].track.since, cm::host::instant(later.now()));
    }
}

#[test]
fn multipart_merge_time_uses_latest_part_and_requires_every_time() {
    for mode in ["sync", "advance", "settle", "blocked-pr", "blocked-no-pr"] {
        for (first, second, expected) in [
            (
                Some(review_fixture::MERGED_AT),
                Some(review_fixture::EARLIER_MERGED_AT),
                Some(review_fixture::MERGED_AT),
            ),
            (Some(review_fixture::MERGED_AT), None, None),
            (None, Some(review_fixture::EARLIER_MERGED_AT), None),
        ] {
            let host = at("2026-10-25T06:00:00Z");
            let c = review_fixture::multipart_campaign(&host);
            let blocked = mode.starts_with("blocked-");
            if blocked {
                review_fixture::block_multipart_parent(&c, &host);
            }
            let head = c.head();
            let mut forge = FakeForge {
                state: PullState::Merged,
                merged_at: first.map(str::to_owned),
                ..FakeForge::open(&head, &[])
            };
            forge
                .parts
                .insert(review_fixture::OTHER_PR.into(), FakeForge::open(&head, &[]));
            let advance_part = |host: &Fake, part, pr: &str, forge: &FakeForge| {
                let moved = commands::advance_gated(
                    host,
                    &c.root,
                    &target(),
                    commands::Advance {
                        to: &Phase::Merged,
                        given: &Evidence {
                            sha: Some(head.clone()),
                            pr: Some(pr.into()),
                            ..Default::default()
                        },
                        file: None,
                        repo: Some(&c.repo),
                        part: Some(part),
                        by: &[],
                    },
                    &MergeGate {
                        forge: Some(forge),
                        ..Default::default()
                    },
                )
                .unwrap();
                assert!(moved.ok(), "{:?}", moved.violations);
            };
            match mode {
                "sync" | "blocked-pr" | "blocked-no-pr" => {
                    assert!(sync(&host, &forge, &c.root).unwrap().ok())
                }
                "advance" => advance_part(&host, "one", PR, &forge),
                _ => review_fixture::parts_at(&c, &host, Phase::Merged, [first, second]),
            }
            let later = at("2026-10-25T07:00:00Z");
            let last = forge.parts.get_mut(review_fixture::OTHER_PR).unwrap();
            last.state = PullState::Merged;
            last.merged_at = second.map(str::to_owned);
            if mode == "advance" {
                advance_part(&later, "two", review_fixture::OTHER_PR, &forge);
            } else {
                assert!(sync(&later, &forge, &c.root).unwrap().ok());
            }
            let parent_at = if blocked {
                at("2026-10-25T08:00:00Z")
            } else {
                later
            };
            if blocked {
                assert_eq!(c.state(), Phase::Blocked("parts".into()));
                let moved = commands::advance_gated(
                    &parent_at,
                    &c.root,
                    &target(),
                    commands::Advance {
                        to: &Phase::Merged,
                        given: &Evidence {
                            sha: Some(head.clone()),
                            pr: (mode == "blocked-pr").then(|| review_fixture::OTHER_PR.into()),
                            ..Default::default()
                        },
                        file: None,
                        repo: Some(&c.repo),
                        part: None,
                        by: &[],
                    },
                    &MergeGate {
                        forge: Some(&forge),
                        ..Default::default()
                    },
                )
                .unwrap();
                assert!(moved.ok(), "{:?}", moved.violations);
                assert_eq!(
                    moved.fields["evidence"]["merged_at"],
                    serde_json::json!(expected)
                );
            }
            let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
            let track = &unit.steps["S1"].track;
            assert_eq!(track.state, Phase::Merged);
            assert_eq!(track.evidence.merged_at.as_deref(), expected, "{mode}");
            assert_eq!(track.since, cm::host::instant(parent_at.now()));
            let moved = unit
                .history
                .iter()
                .find(|moved| moved.target == STEP && moved.to == Phase::Merged)
                .unwrap();
            assert_eq!(moved.evidence.merged_at.as_deref(), expected, "{mode}");
            assert_eq!(moved.at, cm::host::instant(parent_at.now()));
            review_fixture::parts_at(&c, &parent_at, Phase::Released, [first, second]);
            assert!(sync(&parent_at, &forge, &c.root).unwrap().ok());
            let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
            assert_eq!(unit.steps["S1"].track.state, Phase::Released);
            assert_eq!(
                unit.steps["S1"].track.evidence.merged_at.as_deref(),
                expected,
                "{mode}"
            );
        }
    }
}

#[test]
fn a_receipt_counts_only_for_a_review_that_happened_and_was_recorded() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let green = FakeForge::open(&head, &[("fmt, clippy, test", "success")]);
    let gate = MergeGate {
        forge: Some(&green),
        ..MergeGate::default()
    };
    let claude = c.report("claude", &head, &[], "ACCEPT");
    assert!(record(&host, &c, &claude, "claude").ok());
    for (dir, edit) in [
        ("failed", "/turn/status"),
        ("forked", "/thread_fresh/forkedFromId"),
        ("child", "/thread_fresh/parentThreadId"),
        ("long", "/thread_fresh/turns_in_thread"),
    ] {
        c.receipt_with(dir, &head, "gpt-6-astra", "xhigh", |receipt| {
            *receipt.pointer_mut(edit).unwrap() = match edit {
                "/turn/status" => "failed".into(),
                "/thread_fresh/turns_in_thread" => 2.into(),
                _ => "thread-0".into(),
            };
        });
    }
    // No receipt holds, and so no Astra ACCEPT is recorded either: both gaps are named.
    let refused = c.merge(&host, &gate);
    assert_eq!(
        rules(&refused),
        vec!["merge-gate", "merge-gate"],
        "{:?}",
        refused.violations
    );
    assert!(refused.violations[1].message.contains("no astra ACCEPT"));
    let message = &refused.violations[0].message;
    for why in [
        "turn not completed",
        "thread forked or has a parent",
        "thread holds other than one turn",
    ] {
        assert!(message.contains(why), "{why}: {message}");
    }

    // Astra's FIX REQUIRED receipt with only Claude's ACCEPT recorded does not merge.
    let astra = c.report(
        "astra-review-7",
        &head,
        &["F1 | contract | introduced | src/lib.rs:1 | broken"],
        "FIX REQUIRED",
    );
    c.receipt_with("astra-review-7", &head, "gpt-6-astra", "xhigh", |receipt| {
        receipt["verdict"] = "FIX REQUIRED".into();
    });
    let unrecorded = c.merge(&host, &gate);
    // The receipt binds no recorded review, and so no Astra ACCEPT is recorded either.
    assert_eq!(rules(&unrecorded), vec!["merge-gate", "merge-gate"]);
    assert!(
        unrecorded.violations[0].message.contains(
            "it is not recorded; `cm review record 01-a/u/S1 01-a/u/S1/evidence/astra-review-7/report.md --reviewer astra`"
        ),
        "{:?}",
        unrecorded.violations
    );
    assert!(record(&host, &c, &astra, "astra").ok());
    let blocked = c.merge(&host, &gate);
    assert_eq!(rules(&blocked), vec!["merge-gate"]);
    assert!(blocked.violations[0].message.contains("R2.F1 unresolved"));
    let ruling = c.write("ruling.md", "Coordinator: F1 is out of scope.\n");
    assert!(
        verdict::resolve(&host, &c.root, &target(), "R2.F1", "ruling.md", &ruling)
            .unwrap()
            .ok()
    );
    // A resolved FIX REQUIRED is no ACCEPT: the model lane's head still needs Astra's.
    let unaccepted = c.merge(&host, &gate);
    assert!(
        unaccepted.violations[0].message.contains("no astra ACCEPT"),
        "{:?}",
        unaccepted.violations
    );
    astra_accept(&host, &c, &head);
    assert!(c.merge(&host, &gate).ok());
}

#[test]
fn a_malformed_review_number_names_no_finding() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let report = c.report(
        "r1",
        &c.head(),
        &[
            "F1 | contract | introduced | src/lib.rs:1 | broken",
            "F2 | taste | introduced | - | a nit",
        ],
        "FIX REQUIRED",
    );
    assert!(record(&host, &c, &report, "astra").ok());
    for id in ["Rbogus.F2", "R.F2", "X1.F2"] {
        assert_eq!(
            rules(&verdict::close_followup(&host, &c.root, id, "x").unwrap()),
            vec!["finding-unknown"],
            "{id}"
        );
    }
    for id in ["Rbogus.F1", "R1x.F1"] {
        assert_eq!(
            rules(
                &verdict::resolve(
                    &host,
                    &c.root,
                    &target(),
                    id,
                    "abcdef1",
                    Path::new("abcdef1")
                )
                .unwrap()
            ),
            vec!["finding-unknown"],
            "{id}"
        );
    }
    let ledger = verdict::load(&c.root).unwrap();
    assert!(
        ledger.reviews[0]
            .findings
            .iter()
            .all(|logged| logged.resolution.is_none() && logged.closed.is_none())
    );
}

#[test]
fn ci_reads_every_page_of_checks_and_refuses_a_short_one() {
    let runs = |range: std::ops::RangeInclusive<u32>, conclusion: &str| {
        range
            .map(|n| {
                format!(r#"{{"name":"c{n}","status":"completed","conclusion":"{conclusion}"}}"#)
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    let gh = support::FakeGh::new(&format!(
        r#"case "$2" in
  */check-runs\?per_page=100\&page=1) echo '{{"total_count":101,"check_runs":[{}]}}' ;;
  */check-runs\?per_page=100\&page=2) echo '{{"total_count":101,"check_runs":[{}]}}' ;;
  */status\?per_page=100\&page=1) echo '{{"total_count":0,"statuses":[]}}' ;;
  *) exit 1 ;;
esac
"#,
        runs(1..=100, "success"),
        runs(101..=101, "failure"),
    ));
    let forge = Gh {
        program: gh.program(),
        timeout: Duration::from_secs(10),
    };
    let repo: GithubRepo = "o/r".parse().unwrap();
    let checks = forge.checks(&repo, &CommitSha::new("abc")).unwrap();
    assert_eq!(checks.len(), 101);
    assert!(!ci_green(&checks));
    assert_eq!(checks[100].state, "failure");

    let short = support::FakeGh::new(
        r#"case "$2" in
  */check-runs\?per_page=100\&page=1) echo '{"total_count":101,"check_runs":[]}' ;;
  *) echo '{"total_count":0,"statuses":[]}' ;;
esac
"#,
    );
    let forge = Gh {
        program: short.program(),
        timeout: Duration::from_secs(10),
    };
    assert_eq!(
        forge.checks(&repo, &CommitSha::new("abc")),
        Err(ForgeError::Json)
    );
    let broken = support::FakeGh::new(
        r#"case "$2" in
  */check-runs\?per_page=100\&page=1) echo '{"total_count":101,"check_runs":[{"name":"a","status":"completed","conclusion":"success"}]}' ;;
  *) exit 1 ;;
esac
"#,
    );
    let forge = Gh {
        program: broken.program(),
        timeout: Duration::from_secs(10),
    };
    assert_eq!(
        forge.checks(&repo, &CommitSha::new("abc")),
        Err(ForgeError::Exit(Some(1)))
    );
}

#[test]
fn a_failed_sync_keeps_the_last_dirty_observation() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let dirty = FakeForge {
        mergeable: "dirty",
        ..FakeForge::open(&c.head(), &[])
    };
    assert!(sync(&host, &dirty, &c.root).unwrap().ok());
    let later = at("2026-10-25T07:00:00Z");
    let down = FakeForge {
        down: true,
        ..FakeForge::open(&c.head(), &[])
    };
    let failed = sync(&later, &down, &c.root).unwrap();
    assert_eq!(rules(&failed), vec!["sync-unknown"]);
    assert_eq!(
        failed.fields["dirty"][0]["observed_at"],
        "2026-10-25T06:00:00Z"
    );
    let next = plan::next_at(&c.root, None, None, later.now).unwrap();
    assert_eq!(next.fields["dirty"][0]["target"], STEP);
    let clean = FakeForge::open(&c.head(), &[]);
    assert!(sync(&later, &clean, &c.root).unwrap().ok());
    assert_eq!(
        plan::next_at(&c.root, None, None, later.now)
            .unwrap()
            .fields["dirty"],
        serde_json::json!([])
    );
}

/// Commits `file` with `text` on the current branch of `repo` and returns the new head.
fn commit(repo: &Path, file: &str, text: &str) -> String {
    fs::write(repo.join(file), text).unwrap();
    git(repo, &["add", file]);
    git(repo, &["commit", "-q", "-m", file]);
    git(repo, &["rev-parse", "HEAD"])
}

/// The repo with a feature branch whose tip H1 is reviewed and accepted, and the base branch's
/// name, checked out on the feature branch.
fn reviewed_feature(host: &Fake, c: &Campaign) -> (String, String) {
    let base = git(&c.repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
    git(&c.repo, &["checkout", "-q", "-b", "feature"]);
    let h1 = commit(&c.repo, "shared.txt", "feature\n");
    let report = c.report("astra-review-7-h1", &h1, &[], "ACCEPT");
    c.receipt("astra-review-7-h1", &h1, "gpt-6-astra", "xhigh");
    assert!(record(host, c, &report, "astra").ok());
    claude_accept(host, c, &h1);
    (h1, base)
}

/// Why the gate's walk from the head stopped, read straight from `merge_gaps`.
fn walk_stop(c: &Campaign, base: &str) -> Option<CleanUpdateError> {
    let tip = git(&c.repo, &["rev-parse", base]);
    let lineage = Lineage {
        repo: &c.repo,
        base: Some(&tip),
    };
    verdict::merge_gaps(
        &c.root,
        &target(),
        None,
        Some(PR),
        &c.head(),
        Some(&lineage),
    )
    .unwrap()
    .stop
}

fn merge_with(host: &Fake, c: &Campaign, base: &str) -> Outcome {
    let head = c.head();
    let tip = git(&c.repo, &["rev-parse", base]);
    let forge = FakeForge {
        base: Some(tip),
        ..FakeForge::open(&head, &[("fmt, clippy, test", "success")])
    };
    c.merge(
        host,
        &MergeGate {
            forge: Some(&forge),
            ..MergeGate::default()
        },
    )
}

#[test]
fn a_clean_update_from_the_base_branch_needs_no_new_review() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let (h1, base) = reviewed_feature(&host, &c);
    for round in 0..2 {
        git(&c.repo, &["checkout", "-q", &base]);
        commit(&c.repo, &format!("main-{round}.txt"), "main\n");
        git(&c.repo, &["checkout", "-q", "feature"]);
        git(
            &c.repo,
            &[
                "-c",
                "user.name=cm",
                "-c",
                "user.email=cm@example.com",
                "merge",
                "-q",
                "--no-edit",
                &base,
            ],
        );
    }
    let merged = merge_with(&host, &c, &base);
    assert!(merged.ok(), "{:?}", merged.violations);
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.contains(&format!(
            "- reviewed at {h1}; every commit since is a clean update from the base branch"
        )),
        "{journal}"
    );
}

#[test]
fn a_merge_that_resolved_conflicts_needs_its_own_review() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let (_, base) = reviewed_feature(&host, &c);
    git(&c.repo, &["checkout", "-q", &base]);
    commit(&c.repo, "shared.txt", "main\n");
    git(&c.repo, &["checkout", "-q", "feature"]);
    let conflicted = Command::new("git")
        .arg("-C")
        .arg(&c.repo)
        .args([
            "-c",
            "user.name=cm",
            "-c",
            "user.email=cm@example.com",
            "merge",
            "-q",
            "--no-edit",
            &base,
        ])
        .output()
        .unwrap();
    assert!(!conflicted.status.success(), "the merge conflicts");
    commit(&c.repo, "shared.txt", "feature and main\n");
    let refused = merge_with(&host, &c, &base);
    assert!(
        rules(&refused).iter().all(|rule| *rule == "merge-gate"),
        "{:?}",
        refused.violations
    );
    let merge = c.head();
    assert_eq!(
        walk_stop(&c, &base),
        Some(CleanUpdateError::Conflicts {
            commit: merge.clone()
        })
    );
    assert!(rules(&refused).contains(&"merge-gate"));
    let merge = c.head();
    let report = c.report("astra-review-7-merge", &merge, &[], "ACCEPT");
    c.receipt("astra-review-7-merge", &merge, "gpt-6-astra", "xhigh");
    assert!(record(&host, &c, &report, "astra").ok());
    file_review_question(&host, &c, STEP);
    claude_accept(&host, &c, &merge);
    let read = review_fixture::owner_read(&c.root);
    assert!(read.status.success(), "{read:?}");
    let merged = merge_with(&host, &c, &base);
    assert!(merged.ok(), "{:?}", merged.violations);
}

#[test]
fn a_new_commit_after_the_reviewed_head_needs_a_review() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let (_, base) = reviewed_feature(&host, &c);
    commit(&c.repo, "more.txt", "a fix\n");
    let refused = merge_with(&host, &c, &base);
    assert_eq!(
        walk_stop(&c, &base),
        Some(CleanUpdateError::NotMerge { commit: c.head() })
    );
    assert!(rules(&refused).contains(&"merge-gate"));
    // A merge from a branch other than the base is no clean update either.
    let c = campaign(&host, true);
    let (_, base) = reviewed_feature(&host, &c);
    git(&c.repo, &["checkout", "-q", "-b", "side", &base]);
    commit(&c.repo, "side.txt", "side\n");
    git(&c.repo, &["checkout", "-q", "feature"]);
    git(
        &c.repo,
        &[
            "-c",
            "user.name=cm",
            "-c",
            "user.email=cm@example.com",
            "merge",
            "-q",
            "--no-edit",
            "side",
        ],
    );
    let refused = merge_with(&host, &c, &base);
    let side = git(&c.repo, &["rev-parse", "side"]);
    let tip = git(&c.repo, &["rev-parse", &base]);
    assert_eq!(
        walk_stop(&c, &base),
        Some(CleanUpdateError::OffBase {
            commit: c.head(),
            parent: side,
            base: tip,
        })
    );
    assert!(rules(&refused).contains(&"merge-gate"));
}

/// Merges a new base-branch commit into `feature` without conflicts; returns the merge.
fn clean_merge(c: &Campaign, base: &str, file: &str) -> String {
    git(&c.repo, &["checkout", "-q", base]);
    commit(&c.repo, file, "main\n");
    git(&c.repo, &["checkout", "-q", "feature"]);
    git(
        &c.repo,
        &[
            "-c",
            "user.name=cm",
            "-c",
            "user.email=cm@example.com",
            "merge",
            "-q",
            "--no-edit",
            base,
        ],
    );
    c.head()
}

#[test]
fn a_clean_update_never_outweighs_a_review_at_the_head_or_a_walked_commit() {
    let blocking = ["F1 | contract | introduced | src/lib.rs:1 | broken"];
    let host = at("2026-10-25T06:00:00Z");

    // A FIX REQUIRED review recorded at the head binds there.
    let c = campaign(&host, true);
    let (_, base) = reviewed_feature(&host, &c);
    let head = clean_merge(&c, &base, "main-1.txt");
    let fix = c.report("head", &head, &blocking, "FIX REQUIRED");
    assert!(record(&host, &c, &fix, "claude").ok());
    let refused = merge_with(&host, &c, &base);
    assert_eq!(
        rules(&refused),
        vec!["merge-gate", "merge-gate"],
        "{:?}",
        refused.violations
    );
    assert!(
        refused
            .violations
            .iter()
            .any(|v| v.message.contains("R3.F1 unresolved"))
    );

    // So does a finished Astra receipt at the head whose review is not recorded.
    let c = campaign(&host, true);
    let (_, base) = reviewed_feature(&host, &c);
    let head = clean_merge(&c, &base, "main-1.txt");
    c.receipt_with(
        "astra-review-7-head",
        &head,
        "gpt-6-astra",
        "xhigh",
        |receipt| {
            receipt["verdict"] = "FIX REQUIRED".into();
        },
    );
    let refused = merge_with(&host, &c, &base);
    assert!(
        refused
            .violations
            .iter()
            .any(|v| v.message.contains("it is not recorded")),
        "{:?}",
        refused.violations
    );

    // And a FIX REQUIRED review at a walked commit stops the walk before the ACCEPT under it.
    let c = campaign(&host, true);
    let (_, base) = reviewed_feature(&host, &c);
    let walked = clean_merge(&c, &base, "main-1.txt");
    let fix = c.report("walked", &walked, &blocking, "FIX REQUIRED");
    assert!(record(&host, &c, &fix, "claude").ok());
    clean_merge(&c, &base, "main-2.txt");
    let refused = merge_with(&host, &c, &base);
    assert!(
        refused.violations.iter().any(|v| v.message.contains(&format!(
            "the nearest reviewed commit before {}, {walked}, joined to it by clean updates, does not clear",
            c.head()
        )) && v.message.contains("R3.F1 unresolved")),
        "{:?}",
        refused.violations
    );
    assert_eq!(c.state(), Phase::PrOpen);
}

#[test]
fn the_recorded_astra_review_must_be_the_receipted_report() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let green = FakeForge::open(&head, &[("fmt, clippy, test", "success")]);
    let gate = MergeGate {
        forge: Some(&green),
        ..MergeGate::default()
    };
    let receipted = c.report(
        "astra-review-7",
        &head,
        &["F1 | contract | introduced | src/lib.rs:1 | broken"],
        "FIX REQUIRED",
    );
    c.receipt_with("astra-review-7", &head, "gpt-6-astra", "xhigh", |receipt| {
        receipt["verdict"] = "FIX REQUIRED".into();
    });
    let other = c.report("other", &head, &[], "ACCEPT");
    assert!(record(&host, &c, &other, "astra").ok());
    claude_accept(&host, &c, &head);
    let refused = c.merge(&host, &gate);
    assert_eq!(
        rules(&refused),
        vec!["merge-gate"],
        "{:?}",
        refused.violations
    );
    assert!(
        refused.violations[0]
            .message
            .contains("but no Astra review recorded at")
            && refused.violations[0]
                .message
                .contains("(R1) is that report"),
        "{:?}",
        refused.violations
    );
    let unhashed = campaign(&host, true);
    unhashed.receipt_with(
        "astra-review-7",
        &unhashed.head(),
        "gpt-6-astra",
        "xhigh",
        |receipt| {
            receipt.as_object_mut().unwrap().remove("report_sha256");
        },
    );
    let accept = unhashed.report("astra-review-7", &unhashed.head(), &[], "ACCEPT");
    assert!(record(&host, &unhashed, &accept, "astra").ok());
    let green_too = FakeForge::open(&unhashed.head(), &[("fmt, clippy, test", "success")]);
    let refused = unhashed.merge(
        &host,
        &MergeGate {
            forge: Some(&green_too),
            ..MergeGate::default()
        },
    );
    assert!(
        refused.violations[0]
            .message
            .contains("names no report_sha256")
    );

    assert!(record(&host, &c, &receipted, "astra").ok());
    let blocked = c.merge(&host, &gate);
    assert_eq!(rules(&blocked), vec!["merge-gate"]);
    assert!(blocked.violations[0].message.contains("R3.F1 unresolved"));
}

#[test]
fn every_finished_astra_receipt_at_the_head_binds() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let green = FakeForge::open(&head, &[("fmt, clippy, test", "success")]);
    let gate = MergeGate {
        forge: Some(&green),
        ..MergeGate::default()
    };
    let accept = c.report("astra-review-7-a", &head, &[], "ACCEPT");
    c.receipt("astra-review-7-a", &head, "gpt-6-astra", "xhigh");
    assert!(record(&host, &c, &accept, "astra").ok());
    claude_accept(&host, &c, &head);
    let rerun = c.report(
        "astra-review-7-b",
        &head,
        &["F1 | contract | introduced | src/lib.rs:1 | broken"],
        "FIX REQUIRED",
    );
    c.receipt_with(
        "astra-review-7-b",
        &head,
        "gpt-6-astra",
        "xhigh",
        |receipt| {
            receipt["verdict"] = "FIX REQUIRED".into();
        },
    );
    let refused = c.merge(&host, &gate);
    assert_eq!(
        rules(&refused),
        vec!["merge-gate"],
        "{:?}",
        refused.violations
    );
    assert!(
        refused.violations[0]
            .message
            .starts_with("01-a/u/S1/evidence/astra-review-7-b/receipt.json receipts a report"),
        "{:?}",
        refused.violations
    );
    assert!(record(&host, &c, &rerun, "astra").ok());
    let blocked = c.merge(&host, &gate);
    assert_eq!(rules(&blocked), vec!["merge-gate"]);
    assert!(blocked.violations[0].message.contains("R3.F1 unresolved"));
    let ruling = c.write("ruling.md", "Coordinator: F1 is out of scope.\n");
    assert!(
        verdict::resolve(&host, &c.root, &target(), "R3.F1", "ruling.md", &ruling)
            .unwrap()
            .ok()
    );
    assert!(c.merge(&host, &gate).ok());
}

#[test]
fn a_base_that_already_contains_the_head_takes_no_clean_update() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let (_, base) = reviewed_feature(&host, &c);
    git(&c.repo, &["checkout", "-q", "-b", "side", &base]);
    commit(&c.repo, "side.txt", "unreviewed\n");
    git(&c.repo, &["checkout", "-q", "feature"]);
    let merge = [
        "-c",
        "user.name=cm",
        "-c",
        "user.email=cm@example.com",
        "merge",
        "-q",
        "--no-ff",
        "--no-edit",
    ];
    git(&c.repo, &[&merge[..], &["side"]].concat());
    let head = c.head();
    assert!(matches!(
        walk_stop(&c, &base),
        Some(CleanUpdateError::OffBase { .. })
    ));
    git(&c.repo, &["checkout", "-q", &base]);
    git(&c.repo, &[&merge[..], &["feature"]].concat());
    git(&c.repo, &["checkout", "-q", "feature"]);
    let tip = git(&c.repo, &["rev-parse", &base]);
    assert_eq!(
        walk_stop(&c, &base),
        Some(CleanUpdateError::BaseContainsHead {
            head: head.clone(),
            base: tip,
        })
    );
    let refused = merge_with(&host, &c, &base);
    assert!(
        rules(&refused).contains(&"merge-gate"),
        "{:?}",
        refused.violations
    );
    assert_eq!(c.state(), Phase::PrOpen);
}

fn red_at_head(head: &str, lab: &'static str, base_lab: &'static str) -> FakeForge {
    FakeForge {
        base: Some("b".repeat(40)),
        base_checks: vec![("quality", "success"), ("lab", base_lab)],
        ..FakeForge::open(head, &[("quality", "success"), ("lab", lab)])
    }
}

fn known_red(
    host: &Fake,
    c: &Campaign,
    forge: &dyn Forge,
    commit: &str,
    reason: &str,
    until: &str,
) -> Outcome {
    cm::holds::known_red(
        host,
        forge,
        &c.root,
        &target(),
        &cm::holds::KnownRedArgs {
            commit,
            standing: commit.is_empty(),
            campaign: false,
            check: "lab",
            reason,
            owner: "coordinator",
            until,
        },
    )
    .unwrap()
}

/// A Claude reviewer's ACCEPT at `head`: the family that did not write a Codex-built PR.
/// A second Astra report at `head`, an explicit ACCEPT after a FIX REQUIRED was resolved.
fn astra_accept(host: &Fake, c: &Campaign, head: &str) {
    let astra = c.write(
        &format!("drafts/astra-accept-{head}.md"),
        &format!("# Astra re-review\n\nFixed.\n\n```cm-review\nhead: {head}\n```\n\nACCEPT\n"),
    );
    let recorded = record(host, c, &astra, "astra");
    assert!(recorded.ok(), "{:?}", recorded.violations);
}

fn claude_accept(host: &Fake, c: &Campaign, head: &str) {
    let claude = c.write(
        &format!("drafts/claude-{head}.md"),
        &format!("# Claude review\n\nRead in full.\n\n```cm-review\nhead: {head}\n```\n\nACCEPT\n"),
    );
    let recorded = record(host, c, &claude, "claude");
    assert!(recorded.ok(), "{:?}", recorded.violations);
}

/// The stamp's gate at the head of a Codex-built PR: Astra's receipted ACCEPT and a Claude
/// reviewer's, the family that did not write it.
fn accepted(host: &Fake, c: &Campaign) {
    accepted_after_fixes(host, c, &[]);
}

fn accepted_after_fixes(host: &Fake, c: &Campaign, fixed: &[(usize, usize)]) {
    let head = c.head();
    let accept = c.report_after_fixes("astra-review-7", &head, &[], "ACCEPT", fixed);
    c.receipt("astra-review-7", &head, "gpt-6-astra", "xhigh");
    assert!(record(host, c, &accept, "astra").ok());
    if fixed.is_empty() {
        claude_accept(host, c, &head);
    } else {
        let claude = c.report_after_fixes("new-claude", &head, &[], "ACCEPT", fixed);
        let text = fs::read_to_string(&claude).unwrap();
        fs::write(&claude, text.replacen("Prose.", "Claude read in full.", 1)).unwrap();
        assert!(record(host, c, &claude, "claude").ok());
    }
    let fix = Declaration {
        lane: Some(Lane::Coordinator),
        work: cm::state::Work::Study,
        ..Declaration::default()
    };
    assert!(
        commands::declare(host, &c.root.join("01-a/u/build"), &fix)
            .unwrap()
            .ok()
    );
}

#[test]
fn a_known_red_exception_covers_only_its_failing_check_at_its_head_until_it_closes() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    accepted(&host, &c);
    let head = c.head();
    let red = red_at_head(&head, "failure", "failure");
    let why = "red by design until build lands";
    assert_eq!(
        rules(&known_red(&host, &c, &red, &head, why, "pin:build@abcdef0")),
        vec!["after-parse"]
    );
    assert_eq!(
        rules(&known_red(&host, &c, &red, &head, "", "build")),
        vec!["ledger-field"]
    );
    assert_eq!(
        rules(&known_red(&host, &c, &red, &head[..12], why, "build")),
        vec!["known-red-commit"]
    );
    assert_eq!(
        rules(&known_red(&host, &c, &red, &"e".repeat(40), why, "build")),
        vec!["known-red-commit"]
    );
    assert_eq!(
        rules(&known_red(&host, &c, &red, &head, why, "nowhere")),
        vec!["after-unknown"]
    );
    let cancelled = red_at_head(&head, "cancelled", "failure");
    assert_eq!(
        rules(&known_red(&host, &c, &cancelled, &head, why, "build")),
        vec!["known-red-refused"]
    );
    let regression = red_at_head(&head, "failure", "success");
    let refused = known_red(&host, &c, &regression, &head, why, "build");
    assert_eq!(rules(&refused), vec!["known-red-refused"]);
    assert!(
        refused.violations[0].message.contains("regression"),
        "{:?}",
        refused.violations
    );
    let unseen = FakeForge {
        base_checks: vec![("quality", "success")],
        ..red_at_head(&head, "failure", "failure")
    };
    assert_eq!(
        rules(&known_red(&host, &c, &unseen, &head, why, "build")),
        vec!["known-red-refused"]
    );
    let namesakes = FakeForge {
        base_checks: vec![("lab", "failure"), ("lab", "success")],
        ..red_at_head(&head, "failure", "failure")
    };
    assert_eq!(
        rules(&known_red(&host, &c, &namesakes, &head, why, "build")),
        vec!["known-red-refused"]
    );
    let pending = red_at_head(&head, "failure", "in_progress");
    assert_eq!(
        rules(&known_red(&host, &c, &pending, &head, why, "build")),
        vec!["known-red-refused"]
    );
    let added = known_red(&host, &c, &red, &head, why, "build");
    assert!(added.ok(), "{:?}", added.violations);

    let gate = |forge: &FakeForge| {
        c.merge(
            &host,
            &MergeGate {
                forge: Some(forge),
                ..MergeGate::default()
            },
        )
    };
    let other = FakeForge {
        base: Some("b".repeat(40)),
        base_checks: vec![("lab", "failure")],
        ..FakeForge::open(&head, &[("quality", "failure"), ("lab", "failure")])
    };
    let refused = gate(&other);
    assert_eq!(rules(&refused), vec!["merge-gate"]);
    assert!(
        refused.violations[0].message.contains("quality failure"),
        "{:?}",
        refused.violations
    );
    assert!(
        !refused.violations[0].message.contains("lab"),
        "{:?}",
        refused.violations
    );
    let timed_out = gate(&red_at_head(&head, "timed_out", "failure"));
    assert_eq!(rules(&timed_out), vec!["merge-gate"]);
    assert!(
        timed_out.violations[0].message.contains("lab timed_out"),
        "{:?}",
        timed_out.violations
    );
    assert_eq!(
        rules(&gate(&red_at_head(&head, "failure", "success"))),
        vec!["merge-gate"]
    );
    let unseen = FakeForge {
        base_checks: vec![("quality", "success")],
        ..red_at_head(&head, "failure", "failure")
    };
    assert_eq!(rules(&gate(&unseen)), vec!["merge-gate"]);

    let merged = gate(&red);
    assert!(merged.ok(), "{:?}", merged.violations);
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.contains(&format!("- known-red: lab failed at {head}")),
        "{journal}"
    );
    assert!(lint(&c.root).unwrap().ok());

    let synced = campaign(&host, true);
    accepted(&host, &synced);
    let head = synced.head();
    let red = FakeForge {
        state: PullState::Merged,
        ..red_at_head(&head, "failure", "failure")
    };
    assert!(known_red(&host, &synced, &red, &head, why, "build").ok());
    let moved = sync(&host, &red, &synced.root).unwrap();
    assert!(moved.ok(), "{:?}", moved.violations);
    assert_eq!(synced.state(), Phase::Merged);
    let journal = fs::read_to_string(synced.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.contains(&format!("- known-red: lab failed at {head}")),
        "{journal}"
    );

    let closing = campaign(&host, true);
    accepted(&host, &closing);
    let head = closing.head();
    let red = red_at_head(&head, "failure", "failure");
    assert!(known_red(&host, &closing, &red, &head, why, "build").ok());
    let built = closing.write("01-a/u/build/evidence/built.md", "Build merged.\n");
    let done = commands::advance(
        &host,
        &closing.root,
        &parse_target("01-a/u/build", true).unwrap(),
        &Phase::Done,
        &Evidence::default(),
        Some(&built),
        None,
    )
    .unwrap();
    assert!(done.ok(), "{:?}", done.violations);
    let closed = closing.merge(
        &host,
        &MergeGate {
            forge: Some(&red),
            ..MergeGate::default()
        },
    );
    assert_eq!(rules(&closed), vec!["merge-gate"]);
    assert!(
        closed.violations[0].message.contains("exception closed"),
        "{:?}",
        closed.violations
    );
    sync(&host, &red, &closing.root).unwrap();
    sync(&host, &red, &closing.root).unwrap();
    let journal = fs::read_to_string(closing.root.join("JOURNAL.md")).unwrap();
    assert_eq!(
        journal.matches("- known-red 01-a/u/S1: `lab` at").count(),
        1,
        "{journal}"
    );
    assert!(journal.contains("closed, 01-a/u/build holds"), "{journal}");

    let waiver = closing.write("waiver.md", "Owner: merge anyway.\n");
    let waived = closing.merge(
        &host,
        &MergeGate {
            forge: Some(&red_at_head(&head, "failure", "success")),
            waiver: Some(waiver),
            ..MergeGate::default()
        },
    );
    assert!(waived.ok(), "{:?}", waived.violations);
    let linted = lint(&closing.root).unwrap();
    assert!(linted.ok(), "{:?}", linted.violations);
    assert_eq!(
        linted.fields["warnings"].as_array().unwrap().len(),
        0,
        "an exception names lab at this head"
    );
}

#[test]
fn lint_warns_on_an_override_of_a_red_check_no_exception_names() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    accepted(&host, &c);
    let head = c.head();
    let waiver = c.write("waiver.md", "Owner: merge anyway.\n");
    let waived = c.merge(
        &host,
        &MergeGate {
            forge: Some(&red_at_head(&head, "failure", "failure")),
            waiver: Some(waiver),
            ..MergeGate::default()
        },
    );
    assert!(waived.ok(), "{:?}", waived.violations);
    let linted = lint(&c.root).unwrap();
    assert!(linted.ok(), "{:?}", linted.violations);
    let warnings = linted.fields["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("waived red check `lab`"),
        "{warnings:?}"
    );
}

#[test]
fn standing_known_red_accepts_a_new_head_only_while_the_base_check_fails() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    accepted(&host, &c);
    let head = c.head();
    let red = red_at_head(&head, "failure", "failure");
    assert!(known_red(&host, &c, &red, "", "red by design", "build").ok());
    let units = cm::plan::load_units(&c.root).unwrap();
    let exceptions = &units["01-a/u"].steps["S1"].known_red;
    let changed = "e".repeat(40);
    let check = cm::forge::CheckState {
        name: "lab".into(),
        state: cm::forge::Conclusion::Failure,
    };
    assert!(
        cm::holds::cover(
            exceptions,
            &units,
            &changed,
            &check,
            Some(std::slice::from_ref(&check)),
            Some(std::slice::from_ref(&check))
        )
        .is_ok()
    );
    let green = cm::forge::CheckState {
        name: "lab".into(),
        state: cm::forge::Conclusion::Success,
    };
    assert_eq!(
        cm::holds::cover(exceptions, &units, &changed, &check, None, Some(&[green])),
        Err(cm::holds::Uncovered::GreenAtBase)
    );
    let refused = c.merge(
        &host,
        &MergeGate {
            forge: Some(&red_at_head(&head, "failure", "success")),
            ..MergeGate::default()
        },
    );
    assert_eq!(rules(&refused), vec!["merge-gate"]);
    assert!(
        c.merge(
            &host,
            &MergeGate {
                forge: Some(&red),
                ..MergeGate::default()
            }
        )
        .ok()
    );
}

#[test]
fn campaign_standing_exception_covers_another_step_in_advance_sync_and_lint() {
    let host = at("2026-10-26T08:00:00Z");
    for syncing in [false, true] {
        let c = campaign(&host, true);
        accepted(&host, &c);
        let head = c.head();
        let red = red_at_head(&head, "failure", "failure");
        assert!(known_red(&host, &c, &red, "", "red by design", "build").ok());
        let dir = c.root.join("01-a/u");
        let mut unit = store::load_unit(&dir).unwrap();
        let exception = unit.steps.get_mut("S1").unwrap().known_red.remove(0);
        unit.steps
            .get_mut("build")
            .unwrap()
            .known_red
            .push(exception);
        commands::write_unit(&dir, &unit).unwrap();
        assert_eq!(
            rules(&c.merge(
                &host,
                &MergeGate {
                    forge: Some(&red),
                    ..MergeGate::default()
                }
            )),
            vec!["merge-gate"]
        );
        unit.steps.get_mut("build").unwrap().known_red[0].campaign = true;
        commands::write_unit(&dir, &unit).unwrap();
        let waiver = c.write("waiver.md", "Owner: red by design.\n");
        unit.steps
            .get_mut("S1")
            .unwrap()
            .waived
            .push(cm::state::Waived {
                commit: "e".repeat(40),
                check: "lab".into(),
                file: cm::evidence::CampaignFile::resolve(&c.root, &waiver).unwrap(),
                at: "2026-10-26T08:00:00Z".into(),
            });
        commands::write_unit(&dir, &unit).unwrap();
        let linted = lint(&c.root).unwrap();
        assert_eq!(linted.fields["warnings"].as_array().unwrap().len(), 0);
        if syncing {
            let merged = FakeForge {
                state: PullState::Merged,
                ..red
            };
            let result = sync(&host, &merged, &c.root).unwrap();
            assert!(result.ok(), "{:?}", result.violations);
        } else {
            let result = c.merge(
                &host,
                &MergeGate {
                    forge: Some(&red),
                    ..MergeGate::default()
                },
            );
            assert!(result.ok(), "{:?}", result.violations);
        }
        assert_eq!(c.state(), Phase::Merged);
    }
}

#[test]
fn standing_registration_and_both_merge_gates_use_the_latest_completed_base_check() {
    let host = at("2026-10-26T08:00:00Z");
    for syncing in [false, true] {
        let c = campaign(&host, true);
        accepted(&host, &c);
        let head = c.head();
        let base = "b".repeat(40);
        let earlier = "c".repeat(40);
        let gh = support::FakeGh::new(&format!(
            r#"case "$2" in
  repos/o/r/pulls/7) cat "$FAKE_GH/pull.json" ;;
  repos/o/r/commits/{head}/check-runs\?*) cat "$FAKE_GH/head.json" ;;
  repos/o/r/commits/{base}/check-runs\?status=*) echo '{{"total_count":0,"check_runs":[]}}' ;;
  repos/o/r/commits/{base}/check-runs\?*) echo '{{"total_count":1,"check_runs":[{{"name":"lab","status":"in_progress","conclusion":null}}]}}' ;;
  repos/o/r/commits/{base}) echo '{{"parents":[{{"sha":"{earlier}"}},{{"sha":"side"}}]}}' ;;
  repos/o/r/commits/{earlier}/check-runs\?status=*) cat "$FAKE_GH/earlier.json" ;;
  */statuses\?*) echo '[]' ;;
  */status\?*) echo '{{"total_count":0,"statuses":[]}}' ;;
  *) exit 1 ;;
esac
"#
        ));
        let pull = serde_json::json!({ "state": "open", "merged": false, "head": {"sha": head}, "base": {"sha": base} });
        fs::write(gh.fixture().join("pull.json"), pull.to_string()).unwrap();
        fs::write(gh.fixture().join("head.json"), r#"{"total_count":1,"check_runs":[{"name":"lab","status":"completed","conclusion":"failure"}]}"#).unwrap();
        let completed = |state| {
            serde_json::json!({"total_count": 2, "check_runs": [
                {"id": 1, "name": "lab", "status": "completed", "conclusion": "failure"},
                {"id": 2, "name": "lab", "status": "completed", "conclusion": state}
            ]})
            .to_string()
        };
        let forge = Gh {
            program: gh.program(),
            timeout: Duration::from_secs(10),
        };
        let previous = gh.fixture().join("earlier.json");
        fs::write(&previous, completed("success")).unwrap();
        assert_eq!(
            rules(&known_red(&host, &c, &forge, "", "red by design", "build")),
            vec!["known-red-refused"]
        );
        fs::write(&previous, completed("failure")).unwrap();
        assert_eq!(
            rules(&known_red(
                &host,
                &c,
                &forge,
                &head,
                "red by design",
                "build"
            )),
            vec!["known-red-refused"]
        );
        let registered = known_red(&host, &c, &forge, "", "red by design", "build");
        assert!(registered.ok(), "{:?}", registered.violations);
        if syncing {
            let mut merged = pull.clone();
            merged["merged"] = true.into();
            merged["merge_commit_sha"] = head.clone().into();
            fs::write(gh.fixture().join("pull.json"), merged.to_string()).unwrap();
        }
        let gate = || {
            if syncing {
                sync(&host, &forge, &c.root).unwrap()
            } else {
                c.merge(
                    &host,
                    &MergeGate {
                        forge: Some(&forge),
                        ..MergeGate::default()
                    },
                )
            }
        };
        for state in ["success", "cancelled", "timed_out"] {
            fs::write(&previous, completed(state)).unwrap();
            assert_eq!(rules(&gate()), vec!["merge-gate"], "{state}");
            assert_eq!(c.state(), Phase::PrOpen);
        }
        fs::write(&previous, "unavailable").unwrap();
        assert_eq!(rules(&gate()), vec!["merge-gate"]);
        fs::write(&previous, completed("failure")).unwrap();
        let merged = gate();
        assert!(merged.ok(), "{:?}", merged.violations);
        assert_eq!(c.state(), Phase::Merged);
    }
}

#[test]
fn standing_registration_tries_each_parts_pr_without_changing_commit_selection() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    accepted(&host, &c);
    let amendment = commands::Amendment {
        parts: vec!["one".into(), "two".into()],
        ..Default::default()
    };
    assert!(
        commands::amend(&host, &c.root, &target(), &amendment)
            .unwrap()
            .ok()
    );
    let second_pr = "https://github.com/o/r/pull/8";
    let head = c.head();
    let second_head = commit(&c.repo, "second.txt", "second part\n");
    let opened = commands::advance_gated(
        &host,
        &c.root,
        &target(),
        commands::Advance {
            to: &Phase::PrOpen,
            given: &Evidence {
                pr: Some(second_pr.into()),
                sha: Some(second_head.clone()),
                ..Default::default()
            },
            file: None,
            repo: Some(&c.repo),
            part: Some("two"),
            by: &[],
        },
        &MergeGate::default(),
    )
    .unwrap();
    assert!(opened.ok(), "{:?}", opened.violations);
    let mut forge = red_at_head(&head, "success", "failure");
    forge.parts.insert(
        second_pr.into(),
        red_at_head(&second_head, "failure", "failure"),
    );
    assert_eq!(
        rules(&known_red(
            &host,
            &c,
            &forge,
            &head,
            "red by design",
            "build"
        )),
        vec!["known-red-refused"]
    );
    assert!(known_red(&host, &c, &forge, &second_head, "red by design", "build").ok());
    let registered = known_red(&host, &c, &forge, "", "red by design", "build");
    assert!(registered.ok(), "{:?}", registered.violations);
    assert_eq!(registered.fields["exception"]["standing"], true);
    let mut green = red_at_head(&head, "success", "failure");
    green.parts.insert(
        second_pr.into(),
        red_at_head(&second_head, "success", "failure"),
    );
    assert!(!known_red(&host, &c, &green, "", "red by design", "build").ok());
}

#[test]
fn cli_step_review_wait_on_multipart_work_has_no_part_identity() {
    let host = at("2026-10-25T00:00Z");
    let c = review_fixture::multipart_campaign(&host);
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    let step = &unit.steps["S1"];
    assert_eq!(step.parts.len(), 2);
    assert!(step.track.evidence.pr.is_some());
    assert!(step.track.evidence.sha.is_some());
    assert_eq!(step.track.evidence.pr, step.parts["two"].evidence.pr);
    let blocked = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(&c.root)
        .args(["--json", "advance", STEP, "blocked:REVIEW_BLOCKED"])
        .output()
        .unwrap();
    assert!(blocked.status.success(), "{blocked:?}");
    let output = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(&c.root)
        .args(["--json", "next"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let waits = json["review_waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["target"], STEP);
    assert_eq!(waits[0]["reason"], "REVIEW_BLOCKED");
    assert!(waits[0]["part"].is_null());
    assert!(waits[0]["pr"].is_null());
    assert!(waits[0]["head"].is_null());
}

#[allow(dead_code)]
#[path = "support/publication.rs"]
mod publication_fixture;

#[path = "support/campaign.rs"]
mod campaign_fixture;
#[allow(dead_code)]
#[path = "support/forge.rs"]
mod forge_fixture;

#[test]
fn hand_release_checks_publication_for_merged_tag_only_and_resumed_steps() {
    use cm::forge::Read;
    use publication_fixture as p;
    let host = at("2026-10-25T06:00:00Z");
    for phase in [
        Phase::Merged,
        Phase::Drafted,
        Phase::Launched,
        Phase::Blocked("retry".into()),
    ] {
        let tag_only = matches!(phase, Phase::Drafted | Phase::Launched);
        let resuming = matches!(phase, Phase::Blocked(_));
        let c = p::campaign(
            &host,
            if resuming { Phase::Released } else { phase },
            &p::ARTIFACTS,
        );
        if resuming {
            let mut unit = p::unit(&c);
            let track = &mut unit.steps.get_mut("1.4.0").unwrap().track;
            track.evidence.tag = Some(p::TAG.into());
            track.apply(
                Phase::Blocked("retry".into()),
                "2026-10-25T06:00Z",
                &Evidence::default(),
            );
            commands::write_unit(&c.root.join("00-release/widget"), &unit).unwrap();
        }
        let before = c.files();
        for read in [Read::Missing, Read::Yanked, Read::Stale("1.3.0".into())] {
            let mut forge = p::present();
            forge
                .crates
                .insert(("acme-sdk".into(), "1.4.0".into()), read);
            let out = p::advance(&host, &c, &forge, tag_only, resuming);
            assert_eq!(rules(&out), ["release-unpublished"]);
            assert_eq!(c.files(), before);
        }
        let mut forge = p::present();
        forge.root = Some(c.root.clone());
        forge.broken.insert("image:ghcr.io/acme/widget".into());
        let out = p::advance(&host, &c, &forge, tag_only, resuming);
        assert_eq!(rules(&out), ["publication-unread"]);
        assert_eq!(c.files(), before);
        let out = p::advance(&host, &c, &p::present(), tag_only, resuming);
        assert!(out.ok(), "{:?}", out.violations);
        assert_eq!(p::step(&c).track.state, Phase::Released);
        assert_eq!(p::step(&c).track.evidence.published.len(), 3);
    }
}

#[test]
fn a_forge_without_publication_support_refuses_the_hand_release_as_unread() {
    use publication_fixture as p;
    let host = at("2026-10-25T06:00:00Z");
    let c = p::campaign(&host, Phase::Merged, &p::ARTIFACTS);
    let before = c.files();
    let mut forge = FakeForge::open(p::SHA, &[]);
    forge
        .tags
        .insert(("o/widget".into(), p::TAG.into()), [p::SHA.into()].into());
    let out = p::advance(&host, &c, &forge, false, false);
    assert_eq!(rules(&out), ["publication-unread"]);
    assert_eq!(c.files(), before);
}

#[test]
fn unsupported_tap_content_has_a_formula_error() {
    use publication_fixture as p;
    for body in [
        p::formula(p::TAG).replace(r#"version "1.4.0""#, r#"version("1.4.0".sub("4", "3"))"#),
        p::formula(p::TAG).replace(p::TAG, "v#{version}"),
    ] {
        let response = p::formula_response(&body);
        let gh = Gh {
            program: response.program(),
            timeout: Duration::from_secs(10),
        };
        let result = gh.tap_formula(
            &"o/homebrew-tap".parse().unwrap(),
            "widget",
            &"o/widget".parse().unwrap(),
            &p::TAG.parse().unwrap(),
            &"1.4.0".parse().unwrap(),
        );
        assert!(
            matches!(result, Err(ForgeError::UnsupportedFormula)),
            "{result:?}"
        );
    }
}

#[test]
fn review_wait_observes_a_concurrent_record_and_distinguishes_deadline_and_unreadable() {
    let host = at("2026-10-25T00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let report = c.report("wait", &head, &[], "ACCEPT");
    let spawn = |reviewer: &str, deadline: &str| {
        Command::new(env!("CARGO_BIN_EXE_cm"))
            .arg("-C")
            .arg(&c.root)
            .args([
                "--json",
                "review",
                "wait",
                STEP,
                "--head",
                &head,
                "--reviewer",
                reviewer,
                "--deadline",
                deadline,
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let deadline = (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10)).to_string();
    let mut child = spawn("astra", &deadline);
    std::thread::sleep(Duration::from_millis(100));
    assert!(child.try_wait().unwrap().is_none());
    assert!(
        verdict::record(&host, &c.root, &target(), &report, Some("astra"), None)
            .unwrap()
            .ok()
    );
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["wait_status"], "recorded");
    assert_eq!(json["review"]["reviewer"], "astra");
    let output = spawn("other", &jiff::Timestamp::now().to_string())
        .wait_with_output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["wait_status"], "deadline");
    c.write(".cm/verdicts.json", "broken JSON");
    let output = spawn("astra", &deadline).wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(4));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["wait_status"], "unreadable");
}

#[test]
fn review_wait_validation_exits_two_and_state_decode_failures_exit_four() {
    let host = at("2026-10-25T00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let deadline = jiff::Timestamp::now().to_string();
    let run = |step: &str, head: &str, reviewer: &str, part: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cm"));
        command.arg("-C").arg(&c.root).args([
            "--json",
            "review",
            "wait",
            step,
            "--head",
            head,
            "--reviewer",
            reviewer,
            "--deadline",
            &deadline,
        ]);
        if let Some(part) = part {
            command.args(["--part", part]);
        }
        command.output().unwrap()
    };
    assert_eq!(
        run(STEP, review_fixture::INVALID_WAIT_HEAD, "astra", None)
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run(STEP, &head, review_fixture::INVALID_WAIT_REVIEWER, None)
            .status
            .code(),
        Some(2)
    );
    for step in review_fixture::UNKNOWN_WAIT_STEPS {
        let output = run(step, &head, "astra", None);
        assert_eq!(output.status.code(), Some(2));
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["wait_status"], "refused");
        assert_eq!(json["violations"][0]["rule"], "step-unknown");
    }
    let output = run(STEP, &head, "astra", Some("missing"));
    assert_eq!(output.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["wait_status"], "refused");
    assert_eq!(json["violations"][0]["rule"], "part-unknown");
    c.write("01-a/u/.cm/state.json", "not JSON");
    let output = run(STEP, &head, "astra", None);
    assert_eq!(output.status.code(), Some(4));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["wait_status"], "unreadable");
}

#[test]
fn sync_surfaces_a_moved_base_since_ci_and_refreshes_only_at_a_tested_new_head() {
    let host = at("2026-10-25T00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let mut forge = FakeForge::open(&head, &[("test", "success")]);
    forge.campaign = Some(c.root.clone());
    forge.base = Some("b".repeat(40));
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(
        plan::next_at(&c.root, None, None, host.now())
            .unwrap()
            .fields["stale_base"],
        serde_json::json!([])
    );
    forge.base = Some("c".repeat(40));
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    let next = plan::next_at(&c.root, None, None, host.now()).unwrap();
    assert!(next.ok());
    assert_eq!(next.fields["stale_base"][0]["ci_head"], head);
    assert_eq!(next.fields["stale_base"][0]["ci_base"], "b".repeat(40));
    assert_eq!(next.fields["stale_base"][0]["base"], "c".repeat(40));
    let linted = cm::lint::lint_at(&c.root, host.now()).unwrap();
    assert!(linted.ok(), "{:?}", linted.violations);
    assert!(
        linted.fields["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().starts_with("stale-base "))
    );
    let mut before: serde_json::Value = store::read_json(&plan::pulls_path(&c.root)).unwrap();
    forge.down = true;
    assert!(!sync(&host, &forge, &c.root).unwrap().ok());
    let after: serde_json::Value = store::read_json(&plan::pulls_path(&c.root)).unwrap();
    // An unread PR keeps its observation, but its CI is unknown now, never the last green.
    assert_eq!(before[PR]["ci_green"], true);
    before[PR].as_object_mut().unwrap().remove("ci_green");
    assert_eq!(before, after);
    forge.down = false;
    forge.head = "d".repeat(40);
    forge.checks = vec![("test", "in_progress")];
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(
        plan::next_at(&c.root, None, None, host.now())
            .unwrap()
            .fields["stale_base"][0]["ci_head"],
        head
    );
    forge.checks = vec![("test", "success")];
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(
        plan::next_at(&c.root, None, None, host.now())
            .unwrap()
            .fields["stale_base"],
        serde_json::json!([])
    );
}

#[test]
fn owner_queue_banner_persists_until_explicit_journaled_read_and_reappears_for_new_items() {
    let host = at("2026-10-25T00:00Z");
    let c = campaign(&host, true);
    let forge = FakeForge::open(&c.head(), &[("test", "success")]);
    review_fixture::new_owner_item(&host, &c.root, "Choose a setting");
    let next = plan::next_at(&c.root, None, None, host.now()).unwrap();
    assert_eq!(
        next.lines[0],
        "NEW OWNER-QUEUE since last read: 1. Choose a setting"
    );
    let synced = sync(&host, &forge, &c.root).unwrap();
    assert_eq!(
        synced.fields["owner_queue_unread"],
        serde_json::json!(["1. Choose a setting"])
    );
    assert!(
        commands::journal(&host, &c.root, "inspect queue", None)
            .unwrap()
            .ok()
    );
    let state: serde_json::Value = store::read_json(&store::state_path(&c.root)).unwrap();
    assert!(state["owner_queue_read"].is_null());
    let output = review_fixture::owner_read(&c.root);
    assert!(output.status.success(), "{output:?}");
    let read: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        read["acknowledged"],
        serde_json::json!(["1. Choose a setting"])
    );
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    let headings = cm::markdown::headings(&journal);
    assert_eq!(
        format!("## {}", headings.last().unwrap().text),
        read["journal"]
    );
    assert_eq!(
        plan::next_at(&c.root, None, None, host.now())
            .unwrap()
            .fields["owner_queue_unread"],
        serde_json::json!([])
    );
    assert_eq!(
        sync(&host, &forge, &c.root).unwrap().fields["owner_queue_unread"],
        serde_json::json!([])
    );
    review_fixture::new_owner_item(&host, &c.root, "Second decision");
    assert_eq!(
        plan::next_at(&c.root, None, None, host.now())
            .unwrap()
            .fields["owner_queue_unread"],
        serde_json::json!(["2. Second decision"])
    );
}

#[test]
fn unread_owner_queue_refuses_merge_even_with_override_then_allows_it_after_read() {
    let host = at("2026-10-25T00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let report = c.report("astra-review-owner", &head, &[], "ACCEPT");
    c.receipt("astra-review-owner", &head, "gpt-6-astra", "xhigh");
    assert!(
        verdict::record(&host, &c.root, &target(), &report, Some("astra"), None)
            .unwrap()
            .ok()
    );
    claude_accept(&host, &c, &head);
    let forge = FakeForge::open(&head, &[("test", "success")]);
    let waiver = c.write("override.md", "Independent gate evidence.\n");
    let advance = || {
        commands::advance_gated(
            &host,
            &c.root,
            &target(),
            commands::Advance {
                to: &Phase::Merged,
                given: &Evidence {
                    sha: Some(head.clone()),
                    ..Default::default()
                },
                file: None,
                repo: Some(&c.repo),
                part: None,
                by: &[],
            },
            &MergeGate {
                forge: Some(&forge),
                waiver: Some(waiver.clone()),
                ..Default::default()
            },
        )
        .unwrap()
    };
    review_fixture::new_owner_item(&host, &c.root, "Choose a setting");
    assert_eq!(rules(&advance()), vec!["owner-queue-unread"]);
    assert_eq!(c.state(), Phase::PrOpen);
    assert!(review_fixture::owner_read(&c.root).status.success());
    assert!(advance().ok());
    assert_eq!(c.state(), Phase::Merged);
}

#[test]
fn sync_refuses_an_unread_owner_merge_then_moves_it_after_read() {
    let host = at("2026-10-25T00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let report = c.report("astra-review-owner", &head, &[], "ACCEPT");
    c.receipt("astra-review-owner", &head, "gpt-6-astra", "xhigh");
    assert!(
        verdict::record(&host, &c.root, &target(), &report, Some("astra"), None)
            .unwrap()
            .ok()
    );
    claude_accept(&host, &c, &head);
    let mut forge = FakeForge::open(&head, &[("test", "success")]);
    forge.state = PullState::Merged;
    review_fixture::new_owner_item(&host, &c.root, "Choose a setting");
    let refused = sync(&host, &forge, &c.root).unwrap();
    assert_eq!(rules(&refused), vec!["owner-queue-unread"]);
    assert_eq!(refused.fields["moves"], serde_json::json!([]));
    assert_eq!(c.state(), Phase::PrOpen);
    assert!(review_fixture::owner_read(&c.root).status.success());
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(c.state(), Phase::Merged);
}

#[test]
fn owner_queue_read_failure_does_not_acknowledge_and_legacy_headings_are_readable() {
    let host = at("2026-10-25T00:00Z");
    let c = campaign(&host, true);
    c.write("OWNER-QUEUE.md", review_fixture::LEGACY_QUEUE);
    let next = plan::next_at(&c.root, None, None, host.now()).unwrap();
    assert_eq!(
        next.fields["owner_queue_unread"],
        serde_json::json!(["Choose a setting"])
    );
    fs::create_dir(c.root.join(".JOURNAL.md.cm-tmp")).unwrap();
    assert_eq!(review_fixture::owner_read(&c.root).status.code(), Some(1));
    let state: serde_json::Value = store::read_json(&store::state_path(&c.root)).unwrap();
    assert!(state["owner_queue_read"].is_null());
    fs::remove_dir(c.root.join(".JOURNAL.md.cm-tmp")).unwrap();
    assert!(review_fixture::owner_read(&c.root).status.success());
    c.write(
        "OWNER-QUEUE.md",
        &review_fixture::LEGACY_QUEUE.replace("Context: A decision.", "Context: Revised decision."),
    );
    assert_eq!(
        plan::next_at(&c.root, None, None, host.now())
            .unwrap()
            .fields["owner_queue_unread"],
        serde_json::json!([])
    );
}

#[test]
fn invalid_missing_and_unreadable_queues_do_not_invent_new_merge_refusals() {
    for kind in ["missing", "invalid", "unreadable"] {
        let host = at("2026-10-25T00:00Z");
        let c = campaign(&host, true);
        let dir = c.root.join("01-a/u");
        let mut unit = store::load_unit(&dir).unwrap();
        unit.steps.get_mut("S1").unwrap().lane = Some(Lane::Pi);
        commands::write_unit(&dir, &unit).unwrap();
        let path = c.root.join("OWNER-QUEUE.md");
        match kind {
            "missing" => fs::remove_file(path).unwrap(),
            "invalid" => {
                c.write("OWNER-QUEUE.md", review_fixture::INVALID_QUEUE);
            }
            _ => {
                fs::remove_file(&path).unwrap();
                fs::create_dir(path).unwrap();
            }
        }
        assert_eq!(
            plan::next_at(&c.root, None, None, host.now())
                .unwrap()
                .fields["owner_queue_unread"],
            serde_json::json!([])
        );
        let moved = commands::advance(
            &host,
            &c.root,
            &target(),
            &Phase::Merged,
            &Evidence {
                sha: Some(c.head()),
                ..Default::default()
            },
            None,
            Some(&c.repo),
        )
        .unwrap();
        assert!(moved.ok(), "{kind}: {:?}", moved.violations);
    }
}

#[test]
fn unread_owner_items_refuse_release_launch_hand_release_and_sync_until_read() {
    use publication_fixture as p;
    let host = at("2026-10-25T00:00Z");
    for phase in [Phase::Drafted, Phase::Merged] {
        let c = p::campaign(&host, phase.clone(), &[]);
        let forge = p::present();
        review_fixture::new_owner_item(&host, &c.root, "Choose a setting");
        assert_eq!(
            rules(&p::advance(
                &host,
                &c,
                &forge,
                phase == Phase::Drafted,
                false
            )),
            vec!["owner-queue-unread"]
        );
        if phase == Phase::Drafted {
            let launch = commands::launch_remote(
                &host,
                &c.root,
                &parse_target(p::STEP, true).unwrap(),
                None,
                &Remote::default(),
            )
            .unwrap();
            assert_eq!(rules(&launch), vec!["owner-queue-unread"]);
        } else {
            assert_eq!(
                rules(&sync(&host, &forge, &c.root).unwrap()),
                vec!["owner-queue-unread"]
            );
        }
        assert!(review_fixture::owner_read(&c.root).status.success());
        if phase == Phase::Merged {
            assert!(sync(&host, &forge, &c.root).unwrap().ok());
        } else {
            let launch = commands::launch_remote(
                &host,
                &c.root,
                &parse_target(p::STEP, true).unwrap(),
                None,
                &Remote::default(),
            )
            .unwrap();
            assert!(launch.ok(), "{:?}", launch.violations);
            assert!(p::advance(&host, &c, &forge, true, false).ok());
        }
        assert_eq!(p::step(&c).track.state, Phase::Released);
    }
}

#[test]
fn unread_owner_items_hold_parts_and_automatic_parent_merge_rollups() {
    let host = at("2026-10-25T00:00Z");
    let c = review_fixture::multipart_campaign(&host);
    review_fixture::new_owner_item(&host, &c.root, "Choose a setting");
    let moved = commands::advance_gated(
        &host,
        &c.root,
        &target(),
        commands::Advance {
            to: &Phase::Merged,
            given: &Evidence {
                sha: Some(c.head()),
                ..Default::default()
            },
            file: None,
            repo: Some(&c.repo),
            part: Some("one"),
            by: &[],
        },
        &MergeGate::default(),
    )
    .unwrap();
    assert_eq!(rules(&moved), vec!["owner-queue-unread"]);
    let dir = c.root.join("01-a/u");
    let mut unit = store::load_unit(&dir).unwrap();
    let step = unit.steps.get_mut("S1").unwrap();
    for part in step.parts.values_mut() {
        part.state = Phase::Merged;
    }
    assert!(
        step.roll_up_all(false, "2026-10-25T00:00Z", &Evidence::default(), &c.root)
            .is_empty()
    );
    commands::write_unit(&dir, &unit).unwrap();
    let forge = FakeForge::open(&c.head(), &[]);
    assert_eq!(
        rules(&sync(&host, &forge, &c.root).unwrap()),
        vec!["owner-queue-unread"]
    );
    assert_eq!(c.state(), Phase::PrOpen);
    assert!(review_fixture::owner_read(&c.root).status.success());
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(c.state(), Phase::Merged);
}

#[test]
fn review_wait_follows_a_pr_opened_while_waiting() {
    let host = at("2026-10-25T00:00Z");
    let c = campaign(&host, false);
    let head = c.head();
    let report = c.report("wait-for-pr", &head, &[], "ACCEPT");
    let deadline = (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10)).to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(&c.root)
        .args([
            "--json",
            "review",
            "wait",
            STEP,
            "--head",
            &head,
            "--reviewer",
            "astra",
            "--deadline",
            &deadline,
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    assert!(child.try_wait().unwrap().is_none());
    let opened = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(&c.root)
        .args([
            "--json", "advance", STEP, "pr-open", "--pr", PR, "--sha", &head, "--repo",
        ])
        .arg(&c.repo)
        .output()
        .unwrap();
    assert!(opened.status.success(), "{opened:?}");
    let recorded = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(&c.root)
        .args(["--json", "review", "record", STEP])
        .arg(&report)
        .args(["--reviewer", "astra"])
        .output()
        .unwrap();
    assert!(recorded.status.success(), "{recorded:?}");
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["wait_status"], "recorded");
    assert_eq!(json["review"]["pr"], PR);
    assert_eq!(json["review"]["head"], head);
}

#[test]
fn review_wait_distinguishes_bad_campaign_state_from_a_missing_campaign() {
    let host = at("2026-10-25T00:00Z");
    for kind in 0..4 {
        let c = campaign(&host, true);
        let head = c.head();
        let path = store::state_path(&c.root);
        match kind {
            0 | 1 => fs::write(&path, review_fixture::MALFORMED_CAMPAIGN_STATES[kind]).unwrap(),
            2 => {
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
            }
            _ => fs::remove_file(&path).unwrap(),
        }
        for start in [&c.root, &c.root.join("01-a/u")] {
            let output = Command::new(env!("CARGO_BIN_EXE_cm"))
                .arg("-C")
                .arg(start)
                .args([
                    "--json",
                    "review",
                    "wait",
                    STEP,
                    "--head",
                    &head,
                    "--reviewer",
                    "astra",
                    "--deadline",
                    &jiff::Timestamp::now().to_string(),
                ])
                .output()
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            if kind == 3 {
                assert_eq!(output.status.code(), Some(2), "{output:?}");
                assert_eq!(json["wait_status"], "refused");
                assert_eq!(json["violations"][0]["rule"], "no-campaign");
            } else {
                assert_eq!(output.status.code(), Some(4), "{output:?}");
                assert_eq!(json["wait_status"], "unreadable");
                assert_eq!(json["violations"][0]["rule"], "review-wait-unreadable");
            }
        }
    }
}

#[test]
fn review_wait_does_not_match_an_outer_round_through_a_malformed_inner_campaign() {
    let host = at("2026-10-25T00:00Z");
    let outer = campaign(&host, true);
    let head = outer.head();
    let report = outer.report("outer-round", &head, &[], "ACCEPT");
    assert!(
        verdict::record(&host, &outer.root, &target(), &report, Some("astra"), None)
            .unwrap()
            .ok()
    );
    let run = |start: &Path| {
        Command::new(env!("CARGO_BIN_EXE_cm"))
            .arg("-C")
            .arg(start)
            .args([
                "--json",
                "review",
                "wait",
                STEP,
                "--head",
                &head,
                "--reviewer",
                "astra",
                "--deadline",
                &jiff::Timestamp::now().to_string(),
            ])
            .output()
            .unwrap()
    };
    assert_eq!(run(&outer.root).status.code(), Some(0));
    for kind in 0..3 {
        let inner = campaign(&host, true);
        let nested = outer.root.join(format!("inner-{kind}"));
        fs::rename(&inner.root, &nested).unwrap();
        let path = store::state_path(&nested);
        match kind {
            0 | 1 => fs::write(&path, review_fixture::MALFORMED_CAMPAIGN_STATES[kind]).unwrap(),
            _ => {
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
            }
        }
        for start in [&nested, &nested.join("01-a/u")] {
            let output = run(start);
            assert_eq!(output.status.code(), Some(4), "{output:?}");
            let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(json["wait_status"], "unreadable");
            assert_eq!(json["violations"][0]["rule"], "review-wait-unreadable");
        }
    }
}

#[test]
fn review_owed_and_merge_ready_follow_the_observed_head_and_its_verdicts() {
    let host = at("2026-10-25T00:00Z");
    let c = campaign(&host, true);
    let owed = |c: &Campaign, forge: Option<&dyn Forge>| -> Vec<(String, String)> {
        plan::next_with(&c.root, None, None, host.now(), forge)
            .unwrap()
            .fields["actionable"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|action| {
                ["review-owed", "merge-ready"].contains(&action["kind"].as_str().unwrap())
            })
            .map(|action| {
                (
                    action["kind"].as_str().unwrap().to_owned(),
                    action["command"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let brief = ("review-owed".to_owned(), format!("cm brief {STEP}"));
    assert_eq!(owed(&c, None), std::slice::from_ref(&brief));
    let fix = c.report(
        "r1",
        &c.head(),
        &["F1 | contract | introduced | src/lib.rs:40 | the refusal drops its reason"],
        "FIX REQUIRED",
    );
    assert!(record(&host, &c, &fix, "astra").ok());
    assert_eq!(
        owed(&c, None),
        [(
            "review-owed".to_owned(),
            format!(
                "cm attention --pr {PR} --worker '<worker-session>' --coordinator '<coordinator-session>'"
            )
        )]
    );
    // The worker's new head, observed green by sync, is owed its own review.
    git(&c.repo, &["commit", "-q", "--allow-empty", "-m", "fix"]);
    let mut forge = FakeForge::open(&c.head(), &[("test", "success")]);
    forge.campaign = Some(c.root.clone());
    forge.base = Some("b".repeat(40));
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    let seen: serde_json::Value = store::read_json(&plan::pulls_path(&c.root)).unwrap();
    assert_eq!(seen[PR]["ci_green"], true);
    assert_eq!(owed(&c, Some(&forge)), std::slice::from_ref(&brief));
    accepted_after_fixes(&host, &c, &[(1, 1)]);
    let next = plan::next_with(&c.root, None, None, host.now(), Some(&forge)).unwrap();
    let ready = next.fields["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "merge-ready")
        .unwrap()
        .clone();
    assert_eq!(ready["lane"], "codex");
    assert_eq!(ready["weight"], "complex");
    assert_eq!(ready["pr"], PR);
    assert_eq!(ready["head"], c.head());
    assert_eq!(ready["base"], "b".repeat(40));
    assert_eq!(ready["ci_green"], true);
    assert_eq!(
        owed(&c, Some(&forge)),
        [(
            "merge-ready".to_owned(),
            format!("cm advance {STEP} merged --pr {PR} --sha '<merge-sha>'")
        )]
    );
    // A red head is owed its review and is not merge-ready.
    git(&c.repo, &["commit", "-q", "--allow-empty", "-m", "again"]);
    forge.head = c.head();
    forge.checks = vec![("test", "failure")];
    sync(&host, &forge, &c.root).unwrap();
    let seen: serde_json::Value = store::read_json(&plan::pulls_path(&c.root)).unwrap();
    assert_eq!(seen[PR]["ci_green"], false);
    assert_eq!(owed(&c, Some(&forge)), [brief]);
}

/// The `merge-ready` commands `cm next` gives with `forge` as GitHub for its fresh read.
fn merge_ready(c: &Campaign, now: Timestamp, forge: &dyn Forge) -> Vec<String> {
    plan::next_with(&c.root, None, None, now, Some(forge))
        .unwrap()
        .fields["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["kind"] == "merge-ready")
        .map(|action| action["command"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn merge_ready_reads_ci_on_every_sync_and_needs_a_clean_mergeable_head() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    accepted(&host, &c);
    let head = c.head();
    let ready = format!("cm advance {STEP} merged --pr {PR} --sha '<merge-sha>'");
    let mut forge = FakeForge::open(&head, &[("test", "success")]);
    forge.campaign = Some(c.root.clone());
    forge.base = Some("b".repeat(40));
    let synced = |forge: &FakeForge| {
        sync(&host, forge, &c.root).unwrap();
        store::read_json::<serde_json::Value>(&plan::pulls_path(&c.root)).unwrap()[PR]["ci_green"]
            .clone()
    };
    assert_eq!(synced(&forge), true);
    assert_eq!(
        merge_ready(&c, host.now(), &forge),
        std::slice::from_ref(&ready)
    );
    // A check registered later at the same head makes the green stale.
    forge.checks = vec![("test", "success"), ("late", "in_progress")];
    assert_eq!(synced(&forge), serde_json::Value::Null);
    assert!(merge_ready(&c, host.now(), &forge).is_empty());
    // Its rerun finishing green at the same head is merge-ready again.
    forge.checks = vec![("test", "success"), ("late", "success")];
    assert_eq!(synced(&forge), true);
    assert_eq!(
        merge_ready(&c, host.now(), &forge),
        std::slice::from_ref(&ready)
    );
    // A pause is the owner's stop and quiets it; the Codex quota hold holds dispatch only.
    let limits = c.root.join("LIMITS.toml");
    let text = fs::read_to_string(&limits).unwrap();
    fs::write(&limits, text.replace("paused = false", "paused = true")).unwrap();
    assert!(merge_ready(&c, host.now(), &forge).is_empty());
    fs::write(&limits, &text).unwrap();
    assert_eq!(
        merge_ready(&c, host.now(), &forge),
        std::slice::from_ref(&ready)
    );
    // The CLI confirms with a fresh read of GitHub, here a `gh` that answers for this PR.
    let gh = support::FakeGh::new(&format!(
        r#"case "$*" in
    'api repos/o/r/pulls/7')
        echo '{{"state":"open","merged":false,"merge_commit_sha":null,"mergeable_state":"clean","head":{{"sha":"{head}"}},"base":{{"sha":"{base}"}}}}' ;;
    'api repos/o/r/commits/{head}/check-runs?per_page=100&page=1')
        printf '{{"total_count":1,"check_runs":[{{"id":1,"name":"test","status":"completed","conclusion":"%s"}}]}}' "$(cat "$FAKE_GH/conclusion")" ;;
    'api repos/o/r/commits/{head}/status?per_page=100&page=1')
        echo '{{"total_count":0,"statuses":[]}}' ;;
    *) echo "$*" >&2; exit 1 ;;
esac"#,
        base = "b".repeat(40),
    ));
    let act = |quota: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_cm"))
            .arg("-C")
            .arg(&c.root)
            .args(["--json", "next", "--act"])
            .env("CM_CODEX_WEEKLY_PCT", quota)
            .env("PATH", gh.path())
            .output()
            .unwrap();
        let act: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        act["actionable"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["kind"] == "merge-ready")
    };
    fs::write(gh.fixture().join("conclusion"), "success").unwrap();
    assert!(act("90"), "the Codex quota hold does not hold a merge");
    // The cached observation is green, but the head is red now: the fresh read fails closed.
    fs::write(gh.fixture().join("conclusion"), "failure").unwrap();
    assert!(!act("0"));
    let mut rerun = forge.clone();
    rerun.checks = vec![("test", "in_progress")];
    assert!(merge_ready(&c, host.now(), &rerun).is_empty());
    let down = FakeForge {
        down: true,
        ..forge.clone()
    };
    assert!(merge_ready(&c, host.now(), &down).is_empty());
    assert!(
        plan::next_at(&c.root, None, None, host.now())
            .unwrap()
            .fields["actionable"]
            .as_array()
            .unwrap()
            .iter()
            .all(|action| action["kind"] != "merge-ready"),
        "no GitHub, no merge-ready"
    );
    // A conflicted PR is not merge-ready.
    forge.mergeable = "dirty";
    synced(&forge);
    assert!(merge_ready(&c, host.now(), &forge).is_empty());
    // A red check is never merge-ready, even one a known-red exception covers: that merge
    // stays with `cm advance … merged`.
    let mut red = red_at_head(&head, "failure", "failure");
    red.campaign = Some(c.root.clone());
    let why = "red by design until build lands";
    assert!(known_red(&host, &c, &red, &head, why, "build").ok());
    assert_eq!(synced(&red), false);
    assert!(merge_ready(&c, host.now(), &forge).is_empty());
    forge.mergeable = "clean";
    assert_eq!(synced(&forge), true);
    assert_eq!(merge_ready(&c, host.now(), &forge), [ready]);
}

#[test]
fn each_part_of_a_multipart_step_is_merge_ready_on_its_own_pr() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    let amendment = commands::Amendment {
        parts: vec!["one".into(), "two".into()],
        ..Default::default()
    };
    assert!(
        commands::amend(&host, &c.root, &target(), &amendment)
            .unwrap()
            .ok()
    );
    let head = c.head();
    let second_pr = "https://github.com/o/r/pull/8";
    let second_head = commit(&c.repo, "second.txt", "second part\n");
    let opened = commands::advance_gated(
        &host,
        &c.root,
        &target(),
        commands::Advance {
            to: &Phase::PrOpen,
            given: &Evidence {
                pr: Some(second_pr.into()),
                sha: Some(second_head.clone()),
                ..Default::default()
            },
            file: None,
            repo: Some(&c.repo),
            part: Some("two"),
            by: &[],
        },
        &MergeGate::default(),
    )
    .unwrap();
    assert!(opened.ok(), "{:?}", opened.violations);
    let mut forge = FakeForge::open(&head, &[("test", "success")]);
    forge.campaign = Some(c.root.clone());
    forge.base = Some("b".repeat(40));
    let mut second = FakeForge::open(&second_head, &[("test", "success")]);
    second.base = Some("b".repeat(40));
    forge.parts.insert(second_pr.into(), second);
    sync(&host, &forge, &c.root).unwrap();
    let one = format!("cm advance {STEP} merged --pr {PR} --sha '<merge-sha>' --part one");
    assert!(merge_ready(&c, host.now(), &forge).is_empty());
    // Part one's own reviews: Astra's receipted report and a Claude reviewer's, each recorded
    // for that part. A review recorded for another part, or for none, would clear neither.
    for (reviewer, name) in [("astra", "astra-review-7-one"), ("claude", "claude-one")] {
        let report = if reviewer == "astra" {
            let report = c.report(name, &head, &[], "ACCEPT");
            c.receipt(name, &head, "gpt-6-astra", "xhigh");
            report
        } else {
            c.write(
                &format!("drafts/{name}.md"),
                &format!(
                    "# {name}\n\nRead in full.\n\n```cm-review\nhead: {head}\n```\n\nACCEPT\n"
                ),
            )
        };
        let recorded = verdict::record(
            &host,
            &c.root,
            &target(),
            &report,
            Some(reviewer),
            Some("one"),
        )
        .unwrap();
        assert!(recorded.ok(), "{:?}", recorded.violations);
    }
    assert_eq!(
        merge_ready(&c, host.now(), &forge),
        std::slice::from_ref(&one)
    );
    let report = c.report("astra-review-8", &second_head, &[], "ACCEPT");
    c.receipt_with(
        "astra-review-8",
        &second_head,
        "gpt-6-astra",
        "xhigh",
        |receipt| {
            receipt["pr"] = 8.into();
        },
    );
    let recorded = verdict::record(
        &host,
        &c.root,
        &target(),
        &report,
        Some("astra"),
        Some("two"),
    )
    .unwrap();
    assert!(recorded.ok(), "{:?}", recorded.violations);
    file_review_question(&host, &c, STEP);
    let read = review_fixture::owner_read(&c.root);
    assert!(read.status.success(), "{read:?}");
    let claude = c.write(
        "drafts/claude-two.md",
        &format!(
            "# Claude review\n\nRead in full.\n\n```cm-review\nhead: {second_head}\n```\n\nACCEPT\n"
        ),
    );
    let recorded = verdict::record(
        &host,
        &c.root,
        &target(),
        &claude,
        Some("claude"),
        Some("two"),
    )
    .unwrap();
    assert!(recorded.ok(), "{:?}", recorded.violations);
    assert_eq!(
        merge_ready(&c, host.now(), &forge),
        [
            one,
            format!("cm advance {STEP} merged --pr {second_pr} --sha '<merge-sha>' --part two")
        ]
    );
    // Each action carries its own part, so the JSON names that part's PR, head and CI.
    let next = plan::next_with(&c.root, None, None, host.now(), Some(&forge)).unwrap();
    let two = next.fields["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "merge-ready" && action["part"] == "two")
        .unwrap()
        .clone();
    assert_eq!(two["pr"], second_pr);
    assert_eq!(two["head"], second_head);
    assert_eq!(two["ci_green"], true);
    // A blocked step merges none of its parts.
    let blocked = commands::advance(
        &host,
        &c.root,
        &target(),
        &Phase::Blocked("waiting-on-the-owner".into()),
        &Evidence::default(),
        None,
        None,
    )
    .unwrap();
    assert!(blocked.ok(), "{:?}", blocked.violations);
    assert!(merge_ready(&c, host.now(), &forge).is_empty());
}

#[test]
fn every_model_lane_needs_astra_and_a_claude_verdict_at_the_head() {
    for lane in [
        Lane::Codex,
        Lane::ClaudeCloud,
        Lane::Fable,
        Lane::Coordinator,
    ] {
        let host = at("2026-10-26T08:00:00Z");
        let c = campaign(&host, true);
        let head = c.head();
        let dir = c.root.join(target().unit);
        let mut unit = store::load_unit(&dir).unwrap();
        unit.steps.get_mut("S1").unwrap().lane = Some(lane);
        commands::write_unit(&dir, &unit).unwrap();
        let gaps = || {
            verdict::merge_gaps(&c.root, &target(), None, Some(PR), &head, None)
                .unwrap()
                .gaps
        };
        let missing = || {
            verdict::missing_reviews(
                &verdict::load(&c.root).unwrap(),
                STEP,
                &head,
                Some(PR),
                None,
                verdict::model_lane(Some(lane)),
            )
        };
        assert_eq!(missing(), ["astra", "claude"], "{lane:?}");
        let accept = c.report("astra-review-7", &head, &[], "ACCEPT");
        c.receipt("astra-review-7", &head, "gpt-6-astra", "xhigh");
        assert!(record(&host, &c, &accept, "astra").ok());
        assert_eq!(missing(), ["claude"], "{lane:?}");
        let gaps_now = gaps();
        assert_eq!(gaps_now.len(), 1, "{lane:?} {gaps_now:?}");
        assert!(gaps_now[0].contains("no claude ACCEPT"), "{gaps_now:?}");
        claude_accept(&host, &c, &head);
        assert!(missing().is_empty(), "{lane:?}");
        assert!(gaps().is_empty(), "{lane:?} {:?}", gaps());
    }
    // A lane no model builds in needs any one verdict.
    assert!(!verdict::model_lane(Some(Lane::Owner)));
    assert!(!verdict::model_lane(Some(Lane::Pi)));
}

#[test]
fn every_model_lane_refuses_a_merge_without_astra_and_claude_at_the_head() {
    for lane in [
        Lane::Codex,
        Lane::ClaudeCloud,
        Lane::Fable,
        Lane::Coordinator,
    ] {
        let host = at("2026-10-26T08:00:00Z");
        let c = campaign(&host, true);
        let head = c.head();
        let dir = c.root.join(target().unit);
        let mut unit = store::load_unit(&dir).unwrap();
        unit.steps.get_mut("S1").unwrap().lane = Some(lane);
        commands::write_unit(&dir, &unit).unwrap();
        let green = FakeForge::open(&head, &[("test", "success")]);
        let gate = MergeGate {
            forge: Some(&green),
            ..MergeGate::default()
        };
        let accept = c.report("astra-review-7", &head, &[], "ACCEPT");
        c.receipt("astra-review-7", &head, "gpt-6-astra", "xhigh");
        assert!(record(&host, &c, &accept, "astra").ok());
        let refused = c.merge(&host, &gate);
        assert_eq!(rules(&refused), ["merge-gate"], "{lane:?}");
        assert!(
            refused.violations[0].message.contains("no claude ACCEPT"),
            "{lane:?}: {:?}",
            refused.violations
        );
        assert_eq!(c.state(), Phase::PrOpen);
        claude_accept(&host, &c, &head);
        let merged = c.merge(&host, &gate);
        assert!(merged.ok(), "{lane:?}: {:?}", merged.violations);
        assert_eq!(c.state(), Phase::Merged);
    }
}

#[test]
fn next_act_json_carries_the_unread_owner_queue_for_the_merge_hold() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    let act = || {
        let output = Command::new(env!("CARGO_BIN_EXE_cm"))
            .arg("-C")
            .arg(&c.root)
            .args(["--json", "next", "--act"])
            .env_remove("CM_CODEX_WEEKLY_PCT")
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    assert_eq!(act()["owner_queue_unread"], serde_json::json!([]));
    review_fixture::new_owner_item(&host, &c.root, "Choose a setting");
    let unread = act()["owner_queue_unread"].clone();
    assert_eq!(unread.as_array().unwrap().len(), 1, "{unread}");
    assert!(
        unread[0].as_str().unwrap().contains("Choose a setting"),
        "{unread}"
    );
}

#[test]
fn a_known_red_note_is_journaled_only_with_the_merge_it_explains() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    accepted(&host, &c);
    let head = c.head();
    let red = FakeForge {
        state: PullState::Merged,
        ..red_at_head(&head, "failure", "failure")
    };
    assert!(known_red(&host, &c, &red, &head, "red by design", "build").ok());
    let item = cm::ledger::QueueItem {
        title: "Hold the merges",
        context: "A release is in review.",
        question: "May merged steps move?",
        recommendation: "Wait for the review.",
    };
    let queued = cm::ledger::owner_queue_add(&host, &c.root, &item).unwrap();
    assert!(queued.ok(), "{:?}", queued.violations);
    let journal = || fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    let before = journal();
    for now in [
        "2026-10-26T08:05:00Z",
        "2026-10-26T08:10:00Z",
        "2026-10-26T08:15:00Z",
        "2026-10-26T08:20:00Z",
    ] {
        let held = sync(&at(now), &red, &c.root).unwrap();
        assert_eq!(rules(&held), ["owner-queue-unread"], "{now}");
        assert_eq!(c.state(), Phase::PrOpen);
    }
    let after = journal();
    let added = after.strip_prefix(before.as_str()).unwrap();
    assert!(!added.contains("cm sync:"), "{added}");
    assert!(!added.contains("known-red"), "{added}");
}

#[test]
fn an_explicit_accept_is_stated_as_well_as_computed() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    let head = c.head();
    let accept = c.report("astra-review-7", &head, &[], "ACCEPT");
    c.receipt("astra-review-7", &head, "gpt-6-astra", "xhigh");
    assert!(record(&host, &c, &accept, "astra").ok());
    let gaps = || {
        verdict::merge_gaps(&c.root, &target(), None, Some(PR), &head, None)
            .unwrap()
            .gaps
    };
    // A Claude report with no findings and no verdict line computes ACCEPT but states none.
    let unstated = c.write(
        "drafts/claude-unstated.md",
        &format!("# Claude review\n\nRead.\n\n```cm-review\nhead: {head}\n```\n"),
    );
    let recorded = record(&host, &c, &unstated, "claude");
    assert!(recorded.ok(), "{:?}", recorded.violations);
    let open = gaps();
    assert_eq!(open.len(), 1, "{open:?}");
    assert!(open[0].contains("no claude ACCEPT"), "{open:?}");
    claude_accept(&host, &c, &head);
    assert!(gaps().is_empty(), "{:?}", gaps());
}

#[test]
fn reviews_recorded_before_parts_can_be_recorded_again_for_a_part() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, true);
    accepted(&host, &c);
    let head = c.head();
    let amendment = commands::Amendment {
        parts: vec!["one".into(), "two".into()],
        ..Default::default()
    };
    assert!(
        commands::amend(&host, &c.root, &target(), &amendment)
            .unwrap()
            .ok()
    );
    let gaps = || {
        verdict::merge_gaps(&c.root, &target(), Some("one"), Some(PR), &head, None)
            .unwrap()
            .gaps
    };
    // The step's reviews from before it had parts bind no part, so its receipt stays unbound.
    assert!(!gaps().is_empty());
    let astra = c.root.join(STEP).join("evidence/astra-review-7/report.md");
    let claude = c.root.join(format!("drafts/claude-{head}.md"));
    {
        let part = "one";
        for (report, reviewer) in [(&astra, "astra"), (&claude, "claude")] {
            let again = verdict::record(
                &host,
                &c.root,
                &target(),
                report,
                Some(reviewer),
                Some(part),
            )
            .unwrap();
            assert!(again.ok(), "{part} {reviewer}: {:?}", again.violations);
        }
    }
    assert!(gaps().is_empty(), "{:?}", gaps());
    // Within one PR and part a report is still recorded once.
    let twice = verdict::record(
        &host,
        &c.root,
        &target(),
        &astra,
        Some("astra"),
        Some("one"),
    )
    .unwrap();
    assert_eq!(rules(&twice), ["review-duplicate"]);
}

#[test]
fn a_report_recorded_before_pr_open_is_not_recorded_again_as_another_family() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host, false);
    let head = c.head();
    let astra = c.report("astra-review-7", &head, &[], "ACCEPT");
    assert!(record(&host, &c, &astra, "astra").ok());
    let opened = commands::advance(
        &host,
        &c.root,
        &target(),
        &Phase::PrOpen,
        &Evidence {
            pr: Some(PR.into()),
            sha: Some(head.clone()),
            ..Evidence::default()
        },
        None,
        Some(&c.repo),
    )
    .unwrap();
    assert!(opened.ok(), "{:?}", opened.violations);
    // The review recorded with no PR stands for this one: the same report is no Claude verdict.
    assert_eq!(
        rules(&record(&host, &c, &astra, "claude")),
        ["review-duplicate"]
    );
}

fn file_review_question(host: &Fake, c: &Campaign, step: &str) -> u32 {
    let filed = cm::ledger::owner_queue_add(
        host,
        &c.root,
        &cm::ledger::QueueItem {
            title: "More review rounds",
            context: &format!("Another review for `{step}`"),
            question: "Continue reviewing?",
            recommendation: "Continue.",
        },
    )
    .unwrap();
    assert!(filed.ok(), "{:?}", filed.violations);
    filed.fields["item"].as_u64().unwrap().try_into().unwrap()
}

#[test]
fn the_fourth_claude_or_astra_review_needs_a_queue_item_naming_the_step() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    for (index, reviewer) in ["astra", "claude-opus-5-5-xhigh", "opus-r12"]
        .into_iter()
        .enumerate()
    {
        let report = c.report(
            &format!("round-{index}"),
            &format!("{index:08x}"),
            &[],
            "ACCEPT",
        );
        let recorded = record(&host, &c, &report, reviewer);
        assert!(recorded.ok(), "{:?}", recorded.violations);
    }
    let mut unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    unit.steps.get_mut("S1").unwrap().track.evidence.pr =
        Some("https://github.com/o/r/pull/8".into());
    commands::write_unit(&c.root.join("01-a/u"), &unit).unwrap();
    file_review_question(&host, &c, &format!("{STEP}-other"));
    let report = c.report("fourth", "abcdef04", &[], "ACCEPT");
    let verdicts = c.root.join(".cm/verdicts.json");
    let before = fs::read(&verdicts).unwrap();
    let journal_before = journal(&c);

    let refused = record(&host, &c, &report, "astra");
    assert_eq!(rules(&refused), ["review-round-cap"]);
    let refusal = &refused.violations[0];
    assert_eq!(refusal.path, STEP);
    assert_eq!(
        refusal.message,
        format!(
            "cannot record review round 4 for {STEP}: OWNER-QUEUE.md has no item that names the step. File an item with `cm owner-queue add`"
        )
    );
    assert_eq!(
        refusal.next_json()[0]["argv"],
        serde_json::json!([
            "cm",
            "owner-queue",
            "add",
            format!("Review round 4 for {STEP}"),
            "--context",
            "<context>",
            "--question",
            "<question>",
            "--recommendation",
            "<recommendation>"
        ])
    );
    assert_eq!(fs::read(&verdicts).unwrap(), before);
    assert_eq!(journal(&c), journal_before);
    assert!(
        !c.root
            .join(STEP)
            .join("evidence/reviews/R4-astra.md")
            .exists()
    );

    let item = file_review_question(&host, &c, STEP);
    let fourth = record(&host, &c, &report, "astra");
    assert!(fourth.ok(), "{:?}", fourth.violations);
    assert_eq!(fourth.fields["id"], "R4");

    let answered_body = format!(
        "Context: Another review for `{STEP}`\n\nContinue reviewing?\n\nRecommendation: Continue.\n\nAnswer: Yes.\n"
    );
    assert!(
        cm::ledger::owner_queue_edit(&host, &c.root, item, &answered_body)
            .unwrap()
            .ok()
    );
    let report = c.report("fifth", "abcdef05", &[], "ACCEPT");
    let fifth = record(&host, &c, &report, "claude");
    assert!(fifth.ok(), "{:?}", fifth.violations);
}

#[test]
fn reviewer_classification_is_required_for_history_and_incoming_records() {
    let host = at("2026-10-25T06:00:00Z");
    for (reviewer, capped) in [
        (Some("astra"), Some(true)),
        (Some("ASTRA"), Some(true)),
        (Some("gpt-6-astra"), Some(true)),
        (Some("gpt-6.2-astra"), Some(true)),
        (Some("GPT-6.2-ASTRA"), Some(true)),
        (Some("reviewer-astra"), Some(true)),
        (Some("gpt-6.2-astra-xhigh"), Some(true)),
        (Some("astra-xhigh"), Some(true)),
        (Some("gpt-6-astra-high"), Some(true)),
        (Some("gpt-6.2-astra_xhigh"), Some(true)),
        (Some("gpt-6.2-astra.1"), Some(true)),
        (Some("claude"), Some(true)),
        (Some("claude-opus-5-5-xhigh"), Some(true)),
        (Some("opus"), Some(true)),
        (Some("opus-r12"), Some(true)),
        (Some("fresh-opus"), Some(true)),
        (Some("fable"), Some(true)),
        (Some("sonnet"), Some(true)),
        (Some("haiku"), Some(true)),
        (Some("sol"), Some(false)),
        (Some("terra"), Some(false)),
        (Some("gpt-6-sol"), Some(false)),
        (None, None),
        (Some(""), None),
        (Some("other"), None),
        (Some("astral"), None),
        (Some("claudette"), None),
    ] {
        for history in [false, true] {
            let c = campaign(&host, true);
            for (index, identity) in ["astra", "gpt-6-astra", "gpt-6.2-astra"]
                .into_iter()
                .enumerate()
            {
                let report = c.report(
                    &format!("round-{index}"),
                    &format!("{index:08x}"),
                    &[],
                    "ACCEPT",
                );
                assert!(record(&host, &c, &report, identity).ok());
            }
            let path = c.root.join(".cm/verdicts.json");
            if history {
                let mut verdicts = verdict::load(&c.root).unwrap();
                verdicts.reviews[2].reviewer = reviewer.map(str::to_owned);
                let mut legacy = serde_json::to_value(&verdicts).unwrap();
                legacy.as_object_mut().unwrap().remove("cards");
                store::write_json(&path, &legacy).unwrap();
                fs::remove_file(c.root.join(STEP).join("evidence/reviews/card-o~r-7.md")).unwrap();
            }
            if capped.is_none() {
                file_review_question(&host, &c, STEP);
            }
            let report = c.report("fourth", "abcdef04", &[], "ACCEPT");
            let before = fs::read(&path).unwrap();
            let journal_before = journal(&c);
            let incoming = if history { Some("astra") } else { reviewer };
            let outcome =
                verdict::record(&host, &c.root, &target(), &report, incoming, None).unwrap();
            let expected = match capped {
                Some(true) => vec!["review-round-cap"],
                Some(false) => Vec::new(),
                None if history => vec!["review-history-unreadable"],
                None => vec!["review-reviewer"],
            };
            assert_eq!(
                rules(&outcome),
                expected,
                "reviewer={reviewer:?}, history={history}: {:?}",
                outcome.violations
            );
            if outcome.ok() {
                assert_eq!(outcome.fields["id"], "R4");
            } else {
                assert_eq!(fs::read(&path).unwrap(), before);
                assert_eq!(journal(&c), journal_before);
                assert_eq!(
                    fs::read_dir(c.root.join(STEP).join("evidence/reviews"))
                        .unwrap()
                        .count(),
                    if history { 3 } else { 4 }
                );
                if capped == Some(true) {
                    file_review_question(&host, &c, STEP);
                    let recorded =
                        verdict::record(&host, &c.root, &target(), &report, incoming, None)
                            .unwrap();
                    assert!(recorded.ok(), "{:?}", recorded.violations);
                    assert_eq!(recorded.fields["id"], "R4");
                }
                if capped.is_none() {
                    let cause = match reviewer {
                        None => "reviewer identity is missing".to_owned(),
                        Some("") => "not a".to_owned(),
                        Some(name) => format!("reviewer `{name}`"),
                    };
                    assert!(outcome.violations[0].message.contains(&cause));
                    if !history {
                        let next = format!("{:?}", outcome.violations[0].next);
                        assert!(next.contains("--reviewer"), "{next}");
                    }
                    if history {
                        let remedy = format!("{:?}", outcome.violations[0].next);
                        assert!(remedy.contains("R3"), "{remedy}");
                        if let Some(name) = reviewer.filter(|name| !name.is_empty()) {
                            assert!(remedy.contains(name), "{remedy}");
                        }
                        let outcome =
                            verdict::record(&host, &c.root, &target(), &report, Some("sol"), None)
                                .unwrap();
                        assert_eq!(rules(&outcome), ["review-history-unreadable"]);
                        assert_eq!(fs::read(&path).unwrap(), before);
                        assert_eq!(journal(&c), journal_before);
                    }
                }
            }
        }
    }
}

#[test]
fn a_damaged_ledger_is_refused_by_every_reader() {
    let host = at("2026-10-25T06:00:00Z");
    for damage in ["empty", "duplicate-reviews", "duplicate-reviewer"] {
        let c = campaign(&host, true);
        for index in 0..3 {
            let report = c.report(
                &format!("round-{index}"),
                &format!("{index:08x}"),
                &[],
                "ACCEPT",
            );
            assert!(record(&host, &c, &report, "astra").ok());
        }
        let path = c.root.join(".cm/verdicts.json");
        let text = fs::read_to_string(&path).unwrap();
        let damaged = match damage {
            "empty" => "{}".to_owned(),
            "duplicate-reviews" => format!(
                "{},\"reviews\": []}}",
                text.trim_end().trim_end_matches('}').trim_end()
            ),
            _ => text.replacen(
                "\"reviewer\": \"astra\"",
                "\"reviewer\": \"astra\", \"reviewer\": \"sol\"",
                1,
            ),
        };
        assert_ne!(damaged, text, "{damage}");
        fs::write(&path, &damaged).unwrap();
        assert!(verdict::load(&c.root).is_err(), "{damage}");
        let report = c.report("fourth", "abcdef04", &[], "ACCEPT");
        assert_eq!(
            rules(&record(&host, &c, &report, "astra")),
            ["review-history-unreadable"],
            "{damage}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged, "{damage}");
    }
}

#[test]
fn every_ledger_writer_refuses_history_it_cannot_read() {
    let host = at("2026-10-25T06:00:00Z");
    for damage in ["absent", "unreadable"] {
        for writer in ["record", "cap-raise", "resolve", "close-followup"] {
            let c = campaign(&host, true);
            for index in 0..3 {
                let report = c.report(
                    &format!("round-{index}"),
                    &format!("{index:08x}"),
                    &[],
                    "ACCEPT",
                );
                assert!(record(&host, &c, &report, "astra").ok());
            }
            let ruling = commit_ruling(&c, "rulings/more.md");
            let next = c.report("fourth", "abcdef04", &[], "ACCEPT");
            let path = c.root.join(".cm/verdicts.json");
            let damaged = match damage {
                "absent" => {
                    fs::remove_file(&path).unwrap();
                    None
                }
                _ => {
                    fs::write(&path, "not json").unwrap();
                    Some("not json".to_owned())
                }
            };
            let journal_before = journal(&c);
            let outcome = match writer {
                "record" => verdict::record(&host, &c.root, &target(), &next, Some("claude"), None),
                "cap-raise" => verdict::cap_raise(&host, &c.root, &target(), 1, &ruling),
                "resolve" => verdict::resolve(
                    &host,
                    &c.root,
                    &target(),
                    "F1",
                    &ruling.to_string_lossy(),
                    &ruling,
                ),
                _ => verdict::close_followup(&host, &c.root, "R1.F1", "abc1234"),
            }
            .unwrap();
            assert_eq!(
                rules(&outcome),
                ["review-history-unreadable"],
                "{writer} {damage}: {:?}",
                outcome.violations
            );
            assert_eq!(fs::read_to_string(&path).ok(), damaged, "{writer} {damage}");
            assert_eq!(journal(&c), journal_before, "{writer} {damage}");
        }
    }
}

#[test]
fn the_built_cm_refuses_cap_raise_and_a_fourth_review_after_the_ledger_is_deleted() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    for index in 0..3 {
        let report = c.report(
            &format!("round-{index}"),
            &format!("{index:08x}"),
            &[],
            "ACCEPT",
        );
        assert!(record(&host, &c, &report, "astra").ok());
    }
    let ruling = commit_ruling(&c, "rulings/more.md");
    let next = c.report("fourth", "abcdef04", &[], "ACCEPT");
    let path = c.root.join(".cm/verdicts.json");
    fs::remove_file(&path).unwrap();
    let cm = |args: &[&str], file: &Path, tail: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cm"))
            .arg("-C")
            .arg(&c.root)
            .args(args)
            .arg(file)
            .args(tail)
            .output()
            .unwrap()
    };
    let raised = cm(
        &["review", "cap-raise", STEP, "--by", "1", "--ruling"],
        &ruling,
        &[],
    );
    assert!(!raised.status.success(), "{raised:?}");
    assert!(!path.exists());
    let recorded = cm(
        &["review", "record", STEP],
        &next,
        &["--reviewer", "claude"],
    );
    assert!(!recorded.status.success(), "{recorded:?}");
    assert!(!path.exists());
}

#[test]
fn the_card_count_survives_a_missing_report_copy() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let sol = c.report("sol", "00000000", &[], "ACCEPT");
    assert!(record(&host, &c, &sol, "sol").ok());
    fs::remove_file(c.root.join(STEP).join("evidence/reviews/R1-sol.md")).unwrap();
    let amendment = commands::Amendment {
        parts: vec!["one".into()],
        ..Default::default()
    };
    assert!(
        commands::amend(&host, &c.root, &target(), &amendment)
            .unwrap()
            .ok()
    );
    let report = c.report("first", "00000001", &[], "ACCEPT");
    let outcome = verdict::record(
        &host,
        &c.root,
        &target(),
        &report,
        Some("astra"),
        Some("one"),
    )
    .unwrap();
    assert!(outcome.ok(), "{:?}", outcome.violations);

    let c = campaign(&host, true);
    for index in 0..3 {
        let report = c.report(
            &format!("round-{index}"),
            &format!("{index:08x}"),
            &[],
            "ACCEPT",
        );
        assert!(record(&host, &c, &report, "astra").ok());
    }
    fs::remove_file(c.root.join(STEP).join("evidence/reviews/R1-astra.md")).unwrap();
    assert!(
        commands::amend(&host, &c.root, &target(), &amendment)
            .unwrap()
            .ok()
    );
    let report = c.report("fourth", "abcdef04", &[], "ACCEPT");
    let outcome = verdict::record(
        &host,
        &c.root,
        &target(),
        &report,
        Some("astra"),
        Some("one"),
    )
    .unwrap();
    assert_eq!(rules(&outcome), ["review-round-cap"]);
}

#[test]
fn review_record_refuses_uncountable_verdict_history() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let initial = c.report("initial", "abcdef01", &[], "ACCEPT");
    let saved = record(&host, &c, &initial, "astra");
    assert!(saved.ok(), "{:?}", saved.violations);
    let report = c.report("next", "abcdef02", &[], "ACCEPT");
    let path = c.root.join(".cm/verdicts.json");
    let before = journal(&c);

    fs::remove_file(&path).unwrap();
    let absent = record(&host, &c, &report, "claude");
    assert_eq!(rules(&absent), ["review-history-unreadable"]);
    assert!(!path.exists());

    fs::create_dir(&path).unwrap();
    let unreadable = record(&host, &c, &report, "claude");
    assert_eq!(rules(&unreadable), ["review-history-unreadable"]);
    fs::remove_dir(&path).unwrap();

    for invalid in ["broken JSON", "{}"] {
        fs::write(&path, invalid).unwrap();
        let malformed = record(&host, &c, &report, "claude");
        assert_eq!(rules(&malformed), ["review-history-unreadable"]);
        assert_eq!(malformed.violations[0].path, ".cm/verdicts.json");
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
    assert_eq!(journal(&c), before);
    assert!(
        !c.root
            .join(STEP)
            .join("evidence/reviews/R2-claude.md")
            .exists()
    );
}

fn ten_passes(host: &Fake, c: &Campaign, step: &store::Target) {
    let full = format!("{}/{}", step.unit, step.step.as_deref().unwrap());
    file_review_question(host, c, &full);
    for round in 1..=10 {
        let report = c.report_after_fixes(
            &format!("{}-p{round}", step.step.as_deref().unwrap()),
            &format!("{round:040x}"),
            &review_fixture::BLOCKING[..1],
            "FIX REQUIRED",
            &[(round - 1, usize::from(round > 1))],
        );
        let recorded = verdict::record(host, &c.root, step, &report, Some("astra"), None).unwrap();
        assert!(recorded.ok(), "{:?}", recorded.violations);
    }
}

fn fix_pass(host: &Fake, c: &Campaign, name: &str, head: &str, previous: usize) -> Outcome {
    let report = c.report_after_fixes(
        name,
        head,
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
        &[(previous, usize::from(previous > 0))],
    );
    record(host, c, &report, "astra")
}

// A command without the runner's GIT_DIR, GIT_WORK_TREE and GIT_INDEX_FILE, and with HOME,
// GIT_CONFIG_GLOBAL and TMPDIR of its own inside the campaign's temporary folder.
fn fixture_command(c: &Campaign, program: &str) -> Command {
    let base = c._temp.path();
    for dir in ["home", "tmp"] {
        fs::create_dir_all(base.join(dir)).unwrap();
    }
    fs::write(
        base.join("gitconfig"),
        "[user]\n\tname = cm\n\temail = cm@example.com\n[commit]\n\tgpgsign = false\n",
    )
    .unwrap();
    let mut command = Command::new(program);
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("HOME", base.join("home"))
        .env("GIT_CONFIG_GLOBAL", base.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("TMPDIR", base.join("tmp"));
    command
}

fn commit_all(c: &Campaign, name: &str) {
    for args in [
        &["add", "--", name][..],
        &["commit", "-q", "-m", "ruling"][..],
    ] {
        let output = fixture_command(c, "git")
            .arg("-C")
            .arg(&c.root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }
}

fn commit_ruling(c: &Campaign, name: &str) -> PathBuf {
    let path = c.write(name, "The owner allows more passes.\n");
    commit_all(c, name);
    path
}

fn journal(c: &Campaign) -> String {
    fs::read_to_string(c.root.join("JOURNAL.md")).unwrap()
}

#[test]
fn the_cap_of_ten_refuses_the_eleventh_fix_pass_without_a_raise() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    ten_passes(&host, &c, &target());
    let refused = fix_pass(&host, &c, "eleventh", "bbbbbbb1", 10);
    assert_eq!(rules(&refused), vec!["review-cap"]);
    assert!(
        refused.violations[0]
            .message
            .contains("cm review cap-raise")
    );
}

#[test]
fn a_raise_of_one_lets_the_eleventh_pass_record_and_refuses_the_twelfth() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    ten_passes(&host, &c, &target());
    let ruling = commit_ruling(&c, "rulings/more.md");
    let raised = verdict::cap_raise(&host, &c.root, &target(), 1, &ruling).unwrap();
    assert!(raised.ok(), "{:?}", raised.violations);
    assert_eq!(raised.fields["cap"], 11);
    let eleventh = fix_pass(&host, &c, "eleventh", "bbbbbbb1", 10);
    assert!(eleventh.ok(), "{:?}", eleventh.violations);
    assert_eq!(eleventh.fields["passes"], 11);
    let twelfth = fix_pass(&host, &c, "twelfth", "bbbbbbb2", 11);
    assert_eq!(rules(&twelfth), vec!["review-cap"]);
    assert!(twelfth.violations[0].message.contains("session cap of 11"));
}

#[test]
fn a_missing_or_uncommitted_ruling_raises_nothing() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    ten_passes(&host, &c, &target());
    let missing =
        verdict::cap_raise(&host, &c.root, &target(), 1, &c.root.join("none.md")).unwrap();
    assert_eq!(rules(&missing), vec!["cap-ruling"]);
    let loose = c.write("rulings/loose.md", "Not committed.\n");
    let uncommitted = verdict::cap_raise(&host, &c.root, &target(), 1, &loose).unwrap();
    assert_eq!(rules(&uncommitted), vec!["cap-ruling"]);
    git(&c.root, &["add", "rulings/loose.md"]);
    git(&c.root, &["commit", "-q", "-m", "loose"]);
    c.write("rulings/loose.md", "Edited after the commit.\n");
    let edited = verdict::cap_raise(&host, &c.root, &target(), 1, &loose).unwrap();
    assert_eq!(rules(&edited), vec!["cap-ruling"]);
    assert!(verdict::load(&c.root).unwrap().cap_raises.is_empty());
    assert_eq!(
        rules(&fix_pass(&host, &c, "eleventh", "bbbbbbb1", 10)),
        vec!["review-cap"]
    );
}

#[test]
fn a_second_raise_from_the_same_ruling_is_refused_naming_the_first() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let ruling = commit_ruling(&c, "rulings/once.md");
    let first = verdict::cap_raise(&host, &c.root, &target(), 2, &ruling).unwrap();
    assert!(first.ok(), "{:?}", first.violations);
    let again = verdict::cap_raise(&host, &c.root, &target(), 1, &ruling).unwrap();
    assert_eq!(rules(&again), vec!["cap-raise-done"]);
    assert!(again.violations[0].message.contains("by 2"));
    let other = commit_ruling(&c, "rulings/twice.md");
    assert!(
        verdict::cap_raise(&host, &c.root, &target(), 1, &other)
            .unwrap()
            .ok()
    );
    assert_eq!(verdict::load(&c.root).unwrap().cap_raises.len(), 2);
}

#[test]
fn a_raise_leaves_another_steps_cap_at_ten() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let declaration = Declaration {
        lane: Some(Lane::Codex),
        ..Declaration::default()
    };
    let second = parse_target("01-a/u/S2", true).unwrap();
    assert!(
        commands::declare(&host, &c.root.join("01-a/u/S2"), &declaration)
            .unwrap()
            .ok()
    );
    fs::write(
        c.root.join("01-a/u/S2/kickoff.md"),
        "Build the other thing.\n",
    )
    .unwrap();
    let remote = Remote {
        no_parts: None,
        coordinator: Some("session_a".into()),
        cap_min: None,
    };
    let launched = commands::launch_remote(&host, &c.root, &second, None, &remote).unwrap();
    assert!(launched.ok(), "{:?}", launched.violations);
    let opened = commands::advance(
        &host,
        &c.root,
        &second,
        &Phase::PrOpen,
        &Evidence {
            pr: Some("https://github.com/o/r/pull/9".into()),
            sha: Some(c.head()),
            ..Evidence::default()
        },
        None,
        Some(&c.repo),
    )
    .unwrap();
    assert!(opened.ok(), "{:?}", opened.violations);
    let ruling = commit_ruling(&c, "rulings/s1.md");
    assert!(
        verdict::cap_raise(&host, &c.root, &target(), 3, &ruling)
            .unwrap()
            .ok()
    );
    ten_passes(&host, &c, &second);
    let report = c.report_after_fixes(
        "s2-eleventh",
        "bbbbbbb1",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
        &[(10, 1)],
    );
    let refused = verdict::record(&host, &c.root, &second, &report, Some("astra"), None).unwrap();
    assert_eq!(rules(&refused), vec!["review-cap"]);
}

#[test]
fn raises_add_up_and_each_is_saved_and_journaled() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    ten_passes(&host, &c, &target());
    let two = commit_ruling(&c, "rulings/two.md");
    let first = verdict::cap_raise(&host, &c.root, &target(), 2, &two).unwrap();
    assert!(first.ok(), "{:?}", first.violations);
    let one = commit_ruling(&c, "rulings/one.md");
    let second = verdict::cap_raise(&host, &c.root, &target(), 1, &one).unwrap();
    assert!(second.ok(), "{:?}", second.violations);
    assert_eq!(
        (first.fields["cap"].clone(), second.fields["cap"].clone()),
        (12.into(), 13.into())
    );
    let saved: Vec<_> = verdict::load(&c.root)
        .unwrap()
        .cap_raises
        .into_iter()
        .map(|raise| (raise.step, raise.by, raise.ruling.to_string()))
        .collect();
    assert_eq!(
        saved,
        [
            (STEP.to_owned(), 2, "rulings/two.md".to_owned()),
            (STEP.to_owned(), 1, "rulings/one.md".to_owned()),
        ]
    );
    let text = journal(&c);
    for (raised, by, body) in [
        (&first, 2, "- ruling: rulings/two.md\n- cap: 12 passes\n"),
        (&second, 1, "- ruling: rulings/one.md\n- cap: 13 passes\n"),
    ] {
        let heading = raised.fields["journal"].as_str().unwrap();
        assert_eq!(
            heading,
            format!("## 2026-10-25T06:00Z — review cap-raise 01-a/u/S1 +{by}")
        );
        assert_eq!(
            text.matches(&format!("{heading}\n\n{body}")).count(),
            1,
            "{text}"
        );
    }
    for (round, head) in [(11, "bbbbbbb1"), (12, "bbbbbbb2"), (13, "bbbbbbb3")] {
        let recorded = fix_pass(&host, &c, &format!("pass-{round}"), head, round - 1);
        assert!(recorded.ok(), "{:?}", recorded.violations);
        assert_eq!(recorded.fields["passes"], round);
    }
    let refused = fix_pass(&host, &c, "pass-14", "bbbbbbb4", 13);
    assert_eq!(rules(&refused), vec!["review-cap"]);
    assert!(
        refused.violations[0].message.starts_with(
            "session cap of 13 passes (10 plus 3 raised by owner ruling); fix pass 14"
        )
    );
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn cap_raise_takes_by_one_to_three() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    commit_ruling(&c, "rulings/cli.md");
    let run = |by: &str| {
        fixture_command(&c, env!("CARGO_BIN_EXE_cm"))
            .arg("-C")
            .arg(&c.root)
            .args(["review", "cap-raise", STEP, "--by", by])
            .args(["--ruling", "rulings/cli.md"])
            .output()
            .unwrap()
    };
    for by in ["0", "4"] {
        let output = run(by);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("--by"));
    }
    assert!(verdict::load(&c.root).unwrap().cap_raises.is_empty());
    let output = run("3");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("01-a/u/S1: review cap raised by 3 to 13 passes by rulings/cli.md")
    );
    assert_eq!(verdict::load(&c.root).unwrap().cap_raises[0].by, 3);
}

#[test]
fn a_ruling_raises_one_step_once_and_an_undeclared_step_not_at_all() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let declaration = Declaration {
        lane: Some(Lane::Codex),
        ..Declaration::default()
    };
    assert!(
        commands::declare(&host, &c.root.join("01-a/u/S2"), &declaration)
            .unwrap()
            .ok()
    );
    let ruling = commit_ruling(&c, "rulings/s1.md");
    let raised = verdict::cap_raise(&host, &c.root, &target(), 1, &ruling).unwrap();
    assert!(raised.ok(), "{:?}", raised.violations);
    let second = parse_target("01-a/u/S2", true).unwrap();
    let again = verdict::cap_raise(&host, &c.root, &second, 1, &ruling).unwrap();
    assert_eq!(rules(&again), vec!["cap-raise-done"]);
    assert!(
        again.violations[0]
            .message
            .contains("the cap of 01-a/u/S1 by 1")
    );
    let fresh = commit_ruling(&c, "rulings/s9.md");
    let unknown = parse_target("01-a/u/S9", true).unwrap();
    let before = journal(&c);
    let refused = verdict::cap_raise(&host, &c.root, &unknown, 1, &fresh).unwrap();
    assert_eq!(rules(&refused), vec!["step-unknown"]);
    assert_eq!(verdict::load(&c.root).unwrap().cap_raises.len(), 1);
    assert_eq!(journal(&c), before);
}

#[test]
fn a_ruling_is_committed_as_it_stands_only_byte_for_byte() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let path = c.root.join("rulings/bytes.md");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let committed = b"The owner allows \xff more passes.\n";
    fs::write(&path, committed).unwrap();
    commit_all(&c, "rulings/bytes.md");
    fs::write(&path, "The owner allows \u{fffd} more passes.\n").unwrap();
    let decoded_alike = verdict::cap_raise(&host, &c.root, &target(), 1, &path).unwrap();
    assert_eq!(rules(&decoded_alike), vec!["cap-ruling"]);
    assert!(verdict::load(&c.root).unwrap().cap_raises.is_empty());
    fs::write(&path, committed).unwrap();
    let raised = verdict::cap_raise(&host, &c.root, &target(), 1, &path).unwrap();
    assert!(raised.ok(), "{:?}", raised.violations);
}

#[test]
fn a_regular_file_in_place_of_a_committed_symlink_is_not_committed() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    let link = c.root.join("rulings/link.md");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("elsewhere.md", &link).unwrap();
    commit_all(&c, "rulings/link.md");
    fs::remove_file(&link).unwrap();
    fs::write(&link, "elsewhere.md").unwrap();
    let replaced = verdict::cap_raise(&host, &c.root, &target(), 1, &link).unwrap();
    assert_eq!(rules(&replaced), vec!["cap-ruling"]);
    assert!(verdict::load(&c.root).unwrap().cap_raises.is_empty());
    commit_all(&c, "rulings/link.md");
    let raised = verdict::cap_raise(&host, &c.root, &target(), 1, &link).unwrap();
    assert!(raised.ok(), "{:?}", raised.violations);
}

#[test]
fn a_ruling_named_with_a_line_break_raises_nothing() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    for name in [
        "rulings/ruling\n## forged-heading.md",
        "rulings/ruling\r## forged-heading.md",
    ] {
        let ruling = commit_ruling(&c, name);
        let before = journal(&c);
        let refused = verdict::cap_raise(&host, &c.root, &target(), 1, &ruling).unwrap();
        assert_eq!(rules(&refused), vec!["cap-ruling"]);
        assert!(refused.violations[0].message.contains("line break"));
        assert!(verdict::load(&c.root).unwrap().cap_raises.is_empty());
        assert_eq!(journal(&c), before);
    }
    let after = fix_pass(&host, &c, "after", "bbbbbbb1", 0);
    assert!(after.ok(), "{:?}", after.violations);
}

#[test]
fn a_raise_whose_journal_write_failed_is_journaled_before_it_counts() {
    let host = at("2026-10-25T06:00:00Z");
    let c = campaign(&host, true);
    ten_passes(&host, &c, &target());
    let blocker = c.root.join(".JOURNAL.md.cm-tmp");
    let first = commit_ruling(&c, "rulings/first.md");
    fs::create_dir(&blocker).unwrap();
    assert!(verdict::cap_raise(&host, &c.root, &target(), 1, &first).is_err());
    assert_eq!(verdict::load(&c.root).unwrap().cap_raises.len(), 1);
    assert!(!journal(&c).contains("review cap-raise"));
    assert!(verdict::cap_raise(&host, &c.root, &target(), 1, &first).is_err());
    let eleventh = c.report_after_fixes(
        "eleventh",
        "bbbbbbb1",
        &review_fixture::BLOCKING[..1],
        "FIX REQUIRED",
        &[(10, 1)],
    );
    assert!(verdict::record(&host, &c.root, &target(), &eleventh, Some("astra"), None).is_err());
    assert_eq!(verdict::load(&c.root).unwrap().reviews.len(), 10);
    assert!(!journal(&c).contains("review cap-raise"));
    fs::remove_dir(&blocker).unwrap();
    let recorded = record(&host, &c, &eleventh, "astra");
    assert!(recorded.ok(), "{:?}", recorded.violations);
    let text = journal(&c);
    let raise = text
        .find(" — review cap-raise 01-a/u/S1 +1\n\n- ruling: rulings/first.md\n- cap: 11 passes\n")
        .unwrap();
    assert!(raise < text.find(" — review record 01-a/u/S1 R11").unwrap());

    let second = commit_ruling(&c, "rulings/second.md");
    fs::create_dir(&blocker).unwrap();
    assert!(verdict::cap_raise(&host, &c.root, &target(), 1, &second).is_err());
    fs::remove_dir(&blocker).unwrap();
    let again = verdict::cap_raise(&host, &c.root, &target(), 1, &second).unwrap();
    assert_eq!(rules(&again), vec!["cap-raise-done"]);
    assert_eq!(
        again.lines,
        ["journaled an earlier raise: ## 2026-10-25T06:00Z — review cap-raise 01-a/u/S1 +1"]
    );
    let text = journal(&c);
    assert_eq!(text.matches("review cap-raise").count(), 2, "{text}");
    assert!(text.contains("- ruling: rulings/second.md\n- cap: 12 passes\n"));
    assert!(
        verdict::cap_raise(&host, &c.root, &target(), 1, &second)
            .unwrap()
            .lines
            .is_empty()
    );
    assert_eq!(journal(&c), text);
    assert!(lint(&c.root).unwrap().ok());
}
