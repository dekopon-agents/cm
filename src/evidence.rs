use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::CM_DIR;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CampaignFile(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileError {
    Missing(PathBuf),
    Outside { path: PathBuf, root: PathBuf },
    Runtime(PathBuf),
    NotFile(PathBuf),
    Empty(PathBuf),
    NotUtf8(PathBuf),
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileError::Missing(path) => write!(f, "`{}` does not exist", path.display()),
            FileError::Outside { path, root } => write!(
                f,
                "`{}` is not inside the campaign folder {}",
                path.display(),
                root.display()
            ),
            FileError::Runtime(path) => write!(
                f,
                "`{}` is in a `{CM_DIR}/` folder, which holds cm's own state, never evidence",
                path.display()
            ),
            FileError::NotFile(path) => {
                write!(f, "`{}` is not a regular file", path.display())
            }
            FileError::Empty(path) => write!(f, "`{}` is empty", path.display()),
            FileError::NotUtf8(path) => {
                write!(f, "`{}` is not a UTF-8 path", path.display())
            }
        }
    }
}

impl std::error::Error for FileError {}

impl CampaignFile {
    pub fn resolve(root: &Path, path: &Path) -> Result<CampaignFile, FileError> {
        let (Ok(found), Ok(campaign)) = (path.canonicalize(), root.canonicalize()) else {
            return Err(FileError::Missing(path.to_path_buf()));
        };
        let outside = || FileError::Outside {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        };
        let rel = found.strip_prefix(&campaign).map_err(|_| outside())?;
        if rel.as_os_str().is_empty() {
            return Err(outside());
        }
        if rel
            .components()
            .any(|part| part == Component::Normal(CM_DIR.as_ref()))
        {
            return Err(FileError::Runtime(path.to_path_buf()));
        }
        let metadata = fs::metadata(&found).map_err(|_| FileError::Missing(path.to_path_buf()))?;
        if !metadata.is_file() {
            return Err(FileError::NotFile(path.to_path_buf()));
        }
        if metadata.len() == 0 {
            return Err(FileError::Empty(path.to_path_buf()));
        }
        rel.to_str()
            .map(|rel| CampaignFile(rel.to_owned()))
            .ok_or_else(|| FileError::NotUtf8(path.to_path_buf()))
    }

    pub fn check(&self, root: &Path) -> Result<(), FileError> {
        CampaignFile::resolve(root, &root.join(&self.0)).map(|_| ())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CampaignFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) fn exact_sha(sha: &str) -> bool {
    sha.len() == 40 && crate::state::is_commit(sha)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerPr {
    pub step: String,
    pub attempt: String,
    pub generation: u32,
    pub request: String,
    pub thread: String,
    pub turn: String,
    pub pr: String,
    pub head: String,
    pub head_ref: String,
}

// The claim generation fences delivery. It is not part of an admitted receipt's identity.
#[derive(PartialEq, Eq)]
pub(crate) struct WorkerPrIdentity<'a> {
    pub step: &'a str,
    pub attempt: &'a str,
    pub request: &'a str,
    pub thread: &'a str,
    pub turn: &'a str,
    pub pr: &'a str,
    pub head: &'a str,
    pub head_ref: &'a str,
}

impl WorkerPrIdentity<'_> {
    fn name(&self) -> String {
        let fields = [
            self.step,
            self.attempt,
            self.request,
            self.thread,
            self.turn,
            &self.pr.to_ascii_lowercase(),
            &self.head.to_ascii_lowercase(),
            self.head_ref,
        ];
        let mut hash = Sha256::new();
        for field in fields {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        format!("{:x}.json", hash.finalize())
    }
}

pub(crate) enum WorkerPrSlot {
    Empty,
    Duplicate,
    Conflict,
}

pub(crate) fn worker_pr_dir(root: &Path, step: &str) -> PathBuf {
    root.join(step).join("evidence/worker-pr")
}

pub(crate) fn worker_pr_paths(root: &Path, step: &str) -> std::io::Result<Vec<PathBuf>> {
    let dir = worker_pr_dir(root, step);
    let entries = match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => fs::read_dir(dir)?,
        Ok(_) => return Err(std::io::Error::other("receipt path is not a directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

impl WorkerPr {
    pub(crate) fn identity(&self) -> WorkerPrIdentity<'_> {
        WorkerPrIdentity {
            step: &self.step,
            attempt: &self.attempt,
            request: &self.request,
            thread: &self.thread,
            turn: &self.turn,
            pr: &self.pr,
            head: &self.head,
            head_ref: &self.head_ref,
        }
    }

    pub(crate) fn read(root: &Path, path: &Path) -> anyhow::Result<Self> {
        let file = CampaignFile::resolve(root, path)?;
        anyhow::ensure!(
            Path::new(file.as_str()) == path.strip_prefix(root)?,
            "receipt path traverses a symlink"
        );
        let receipt: Self = crate::store::read_json(path)?;
        anyhow::ensure!(
            path == receipt.path(root),
            "receipt key does not match its path"
        );
        Ok(receipt)
    }

    pub(crate) fn path(&self, root: &Path) -> PathBuf {
        let identity = self.identity();
        worker_pr_dir(root, identity.step).join(identity.name())
    }

    pub(crate) fn recorded(&self, root: &Path) -> anyhow::Result<WorkerPrSlot> {
        let path = self.path(root);
        match fs::symlink_metadata(&path) {
            Ok(_)
                if Self::read(root, &path)
                    .is_ok_and(|stored| stored.identity() == self.identity()) =>
            {
                Ok(WorkerPrSlot::Duplicate)
            }
            Ok(_) => Ok(WorkerPrSlot::Conflict),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(WorkerPrSlot::Empty),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn persist(&self, root: &Path) -> anyhow::Result<bool> {
        let dir = worker_pr_dir(root, &self.step);
        // Each ancestor below the campaign root must be a real directory before making entries.
        for relative in dir
            .strip_prefix(root)?
            .ancestors()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .skip(1)
        {
            let path = root.join(relative);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir(path)?,
                Ok(_) => anyhow::bail!("{} is not a directory", path.display()),
                Err(error) => return Err(error.into()),
            }
        }
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(crate::store::create_new(&self.path(root), &bytes)?)
    }
}

pub(crate) struct ReviewRange<'a> {
    pub pr: &'a str,
    pub base: &'a str,
    pub head: &'a str,
}

macro_rules! comparison_refusals {
    ($($reason:ident),+ $(,)?) => {
        #[derive(Serialize)]
        #[cfg_attr(test, derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord))]
        #[serde(rename_all = "kebab-case")]
        pub(crate) enum ComparisonRefusal {
            $($reason),+
        }

        #[cfg(test)]
        impl ComparisonRefusal {
            const ALL: &[Self] = &[$(Self::$reason),+];
        }
    };
}

comparison_refusals!(
    ComparisonSchema,
    ComparisonPr,
    HeadTestPassed,
    ComparisonRange,
    ComparisonConditions,
    ComparisonRerunArgv,
    IncompleteTestResults,
    HeadOnlyFailures,
    ComparisonEvidenceUnavailable,
    ComparisonEvidenceUnreadable,
);

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub(crate) enum RustComparison {
    PreExisting {
        evidence: CampaignFile,
        sha256: String,
        tests: BTreeSet<FailedTest>,
    },
    Refused {
        evidence: String,
        reason: ComparisonRefusal,
        #[serde(skip_serializing_if = "BTreeSet::is_empty")]
        tests: BTreeSet<FailedTest>,
    },
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub(crate) struct FailedTest {
    harness: String,
    name: String,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Conditions {
    rustc_commit: String,
    cargo_commit: String,
    target: String,
    environment_sha256: String,
}

impl Conditions {
    fn pinned(&self) -> bool {
        exact_sha(&self.rustc_commit)
            && exact_sha(&self.cargo_commit)
            && !self.target.trim().is_empty()
            && self.environment_sha256.len() == 64
            && self
                .environment_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TestRun {
    revision: String,
    conditions: Conditions,
    argv: Vec<String>,
    exit: Option<i32>,
    completed: bool,
    failed_tests: BTreeSet<FailedTest>,
}

impl TestRun {
    fn locked_test(&self) -> bool {
        let [cargo, test, args @ ..] = self.argv.as_slice() else {
            return false;
        };
        cargo == "cargo"
            && test == "test"
            && args
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == "--locked")
    }

    fn extends_test_selection(&self, primary: &Self) -> bool {
        let Some(filters) = self.argv.strip_prefix(primary.argv.as_slice()) else {
            return false;
        };
        // Cargo takes one positional filter. Libtest takes more after an existing `--`.
        (filters.len() <= 1 || primary.argv.iter().any(|arg| arg == "--"))
            && filters.iter().all(|filter| {
                filter.split("::").all(|segment| {
                    !segment.is_empty()
                        && segment.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
                })
            })
    }

    fn named_failures(&self) -> bool {
        self.completed
            && match self.exit {
                Some(0) => self.failed_tests.is_empty(),
                Some(101) => {
                    !self.failed_tests.is_empty()
                        && self.failed_tests.iter().all(|test| {
                            !test.harness.trim().is_empty() && !test.name.trim().is_empty()
                        })
                }
                _ => false,
            }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ComparisonRuns {
    base: TestRun,
    head: TestRun,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ComparisonEvidence {
    schema: u32,
    pr: String,
    primary: ComparisonRuns,
    #[serde(default)]
    reruns: Vec<ComparisonRuns>,
}

impl ComparisonEvidence {
    fn disposition(
        &self,
        range: ReviewRange<'_>,
    ) -> Result<BTreeSet<FailedTest>, (ComparisonRefusal, BTreeSet<FailedTest>)> {
        use ComparisonRefusal::*;

        let refuse = |reason| Err((reason, BTreeSet::new()));
        if self.schema != 1 {
            return refuse(ComparisonSchema);
        }
        if self.pr != range.pr {
            return refuse(ComparisonPr);
        }
        if self.primary.head.exit == Some(0) {
            return refuse(HeadTestPassed);
        }

        let mut failed = BTreeSet::new();
        let mut matched = BTreeSet::new();
        let pairs = std::iter::once(&self.primary).chain(&self.reruns);
        for ComparisonRuns { base, head } in pairs {
            if base.revision != range.base || head.revision != range.head {
                return refuse(ComparisonRange);
            }
            if base.conditions != head.conditions
                || head.conditions != self.primary.head.conditions
                || !head.conditions.pinned()
                || base.argv != head.argv
                || !head.locked_test()
            {
                return refuse(ComparisonConditions);
            }
            if !head.extends_test_selection(&self.primary.head) {
                return refuse(ComparisonRerunArgv);
            }
            if !base.named_failures() || !head.named_failures() {
                return refuse(IncompleteTestResults);
            }
            failed.extend(&head.failed_tests);
            matched.extend(base.failed_tests.intersection(&head.failed_tests));
        }

        let head_only: BTreeSet<_> = failed.difference(&matched).copied().cloned().collect();
        if !head_only.is_empty() {
            return Err((HeadOnlyFailures, head_only));
        }
        Ok(failed.into_iter().cloned().collect())
    }
}

impl RustComparison {
    pub(crate) fn read(
        root: &Path,
        target: &str,
        part: Option<&str>,
        range: ReviewRange<'_>,
    ) -> Self {
        let head = range.head;
        let name = match part {
            Some(part) => format!("rust-comparison-{head}-{part}.json"),
            None => format!("rust-comparison-{head}.json"),
        };
        let path = Path::new(target).join("evidence").join(name);
        let refuse = |reason, tests| Self::Refused {
            evidence: path.display().to_string(),
            reason,
            tests,
        };
        let Ok(evidence) = CampaignFile::resolve(root, &root.join(&path)) else {
            return refuse(
                ComparisonRefusal::ComparisonEvidenceUnavailable,
                BTreeSet::new(),
            );
        };
        let Ok(bytes) = fs::read(root.join(evidence.as_str())) else {
            return refuse(
                ComparisonRefusal::ComparisonEvidenceUnavailable,
                BTreeSet::new(),
            );
        };
        let Ok(comparison) = serde_json::from_slice::<ComparisonEvidence>(&bytes) else {
            return refuse(
                ComparisonRefusal::ComparisonEvidenceUnreadable,
                BTreeSet::new(),
            );
        };
        match comparison.disposition(range) {
            Ok(tests) => Self::PreExisting {
                evidence,
                sha256: format!("{:x}", Sha256::digest(&bytes)),
                tests,
            },
            Err((reason, tests)) => refuse(reason, tests),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_refusals_have_passing_controls() {
        use ComparisonRefusal::*;
        use serde_json::{Value, json};

        type Case<'a> = (&'a str, ComparisonRefusal, &'a [(&'a str, Value)]);
        fn changed(control: &Value, fields: &[(&str, Value)]) -> Vec<u8> {
            let mut receipt = control.clone();
            for (path, value) in fields {
                if let Some(field) = receipt.pointer_mut(path) {
                    *field = value.clone();
                } else {
                    let (parent, key) = path.rsplit_once('/').unwrap();
                    receipt
                        .pointer_mut(parent)
                        .unwrap()
                        .as_object_mut()
                        .unwrap()
                        .insert(key.to_owned(), value.clone());
                }
            }
            serde_json::to_vec(&receipt).unwrap()
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let target = "01-a/u/test";
        let pr = "https://github.com/o/r/pull/1";
        let base = "a".repeat(40);
        let head = "b".repeat(40);
        let path = root
            .join(target)
            .join("evidence")
            .join(format!("rust-comparison-{head}.json"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conditions = json!({
            "rustc_commit": "c".repeat(40),
            "cargo_commit": "d".repeat(40),
            "target": "x86_64-unknown-linux-gnu",
            "environment_sha256": "e".repeat(64),
        });
        let argv = ["cargo", "test", "--locked", "--workspace", "--all-features"];
        let failure = json!({"harness": "crate/lib", "name": "suite::case_a"});
        let run = |revision: &str| {
            json!({
                "revision": revision,
                "conditions": conditions,
                "argv": argv,
                "exit": 101,
                "completed": true,
                "failed_tests": [failure],
            })
        };
        let primary = json!({"base": run(&base), "head": run(&head)});
        let control = json!({"schema": 1, "pr": pr, "primary": primary});
        let mut reruns = control.clone();
        reruns["reruns"] = json!([primary]);
        let mut passing_base = reruns.clone();
        passing_base["primary"]["base"]["exit"] = json!(0);
        passing_base["primary"]["base"]["failed_tests"] = json!([]);

        let read = || {
            RustComparison::read(
                root,
                target,
                None,
                ReviewRange {
                    pr,
                    base: &base,
                    head: &head,
                },
            )
        };
        let mut reached = BTreeSet::new();
        let mut check =
            |name: &str, control: &Value, receipt: Option<&[u8]>, expected, unresolved: &[&str]| {
                fs::write(&path, serde_json::to_vec(control).unwrap()).unwrap();
                assert!(
                    matches!(read(), RustComparison::PreExisting { tests, .. } if tests.len() == 1),
                    "{name}: passing control"
                );
                match receipt {
                    Some(bytes) => fs::write(&path, bytes).unwrap(),
                    None => fs::remove_file(&path).unwrap(),
                }
                let RustComparison::Refused { reason, tests, .. } = read() else {
                    panic!("{name}: comparison was accepted");
                };
                assert_eq!(reason, expected, "{name}");
                assert_eq!(
                    tests
                        .iter()
                        .map(|test| test.name.as_str())
                        .collect::<Vec<_>>(),
                    unresolved,
                    "{name}"
                );
                reached.insert(reason);
            };

        let primary_cases: &[Case<'_>] = &[
            ("schema", ComparisonSchema, &[("/schema", json!(2))]),
            (
                "PR",
                ComparisonPr,
                &[("/pr", json!("https://github.com/o/r/pull/2"))],
            ),
            (
                "primary base revision",
                ComparisonRange,
                &[("/primary/base/revision", json!(&head))],
            ),
            (
                "primary head revision",
                ComparisonRange,
                &[("/primary/head/revision", json!(&base))],
            ),
            (
                "paired conditions",
                ComparisonConditions,
                &[(
                    "/primary/base/conditions/target",
                    json!("aarch64-apple-darwin"),
                )],
            ),
            (
                "paired argv",
                ComparisonConditions,
                &[("/primary/base/argv", json!(["cargo", "test", "--locked"]))],
            ),
            (
                "base completion",
                IncompleteTestResults,
                &[("/primary/base/completed", json!(false))],
            ),
            (
                "head completion",
                IncompleteTestResults,
                &[("/primary/head/completed", json!(false))],
            ),
            (
                "base other exit",
                IncompleteTestResults,
                &[("/primary/base/exit", json!(1))],
            ),
            (
                "head signal",
                IncompleteTestResults,
                &[("/primary/head/exit", Value::Null)],
            ),
            (
                "base exit 101 without failures",
                IncompleteTestResults,
                &[("/primary/base/failed_tests", json!([]))],
            ),
            (
                "head exit 101 without failures",
                IncompleteTestResults,
                &[("/primary/head/failed_tests", json!([]))],
            ),
            (
                "blank harness",
                IncompleteTestResults,
                &[("/primary/head/failed_tests/0/harness", json!(" "))],
            ),
            (
                "blank name",
                IncompleteTestResults,
                &[("/primary/head/failed_tests/0/name", json!(" "))],
            ),
            (
                "matching name in another harness",
                HeadOnlyFailures,
                &[("/primary/base/failed_tests/0/harness", json!("other/lib"))],
            ),
            (
                "passing primary head",
                HeadTestPassed,
                &[
                    ("/primary/head/exit", json!(0)),
                    ("/primary/head/failed_tests", json!([])),
                ],
            ),
        ];
        for &(name, reason, fields) in primary_cases {
            let unresolved = if reason == HeadOnlyFailures {
                &["suite::case_a"][..]
            } else {
                &[]
            };
            check(
                name,
                &control,
                Some(&changed(&control, fields)),
                reason,
                unresolved,
            );
        }

        for (pin, value) in [
            ("rustc_commit", json!("c".repeat(39))),
            ("cargo_commit", json!("z".repeat(40))),
            ("target", json!(" ")),
            ("environment_sha256", json!("e".repeat(63))),
            ("environment_sha256", json!("z".repeat(64))),
        ] {
            let fields = [
                format!("/primary/base/conditions/{pin}"),
                format!("/primary/head/conditions/{pin}"),
            ];
            let bytes = changed(
                &control,
                &[
                    (fields[0].as_str(), value.clone()),
                    (fields[1].as_str(), value),
                ],
            );
            check(pin, &control, Some(&bytes), ComparisonConditions, &[]);
        }

        for (name, invocation) in [
            ("missing --locked", json!(["cargo", "test", "--workspace"])),
            (
                "libtest --locked",
                json!(["cargo", "test", "--", "--locked"]),
            ),
            ("wrong executable", json!(["other", "test", "--locked"])),
            ("wrong subcommand", json!(["cargo", "check", "--locked"])),
            ("incomplete argv", json!(["cargo"])),
        ] {
            let bytes = changed(
                &control,
                &[
                    ("/primary/base/argv", invocation.clone()),
                    ("/primary/head/argv", invocation),
                ],
            );
            check(name, &control, Some(&bytes), ComparisonConditions, &[]);
        }

        let rerun_cases: &[Case<'_>] = &[
            (
                "rerun revision",
                ComparisonRange,
                &[("/reruns/0/head/revision", json!(&base))],
            ),
            (
                "rerun vs primary conditions",
                ComparisonConditions,
                &[
                    (
                        "/reruns/0/base/conditions/target",
                        json!("aarch64-apple-darwin"),
                    ),
                    (
                        "/reruns/0/head/conditions/target",
                        json!("aarch64-apple-darwin"),
                    ),
                ],
            ),
            (
                "rerun-only failure",
                HeadOnlyFailures,
                &[("/reruns/0/head/failed_tests/0/name", json!("suite::case_b"))],
            ),
            (
                "passing base with a failure list",
                IncompleteTestResults,
                &[("/primary/base/failed_tests", json!([failure]))],
            ),
        ];
        for &(name, reason, fields) in rerun_cases {
            let (control, unresolved) = match reason {
                HeadOnlyFailures => (&reruns, &["suite::case_b"][..]),
                IncompleteTestResults => (&passing_base, &[][..]),
                _ => (&reruns, &[][..]),
            };
            check(
                name,
                control,
                Some(&changed(control, fields)),
                reason,
                unresolved,
            );
        }

        for (name, invocation) in [
            (
                "changed features",
                json!([
                    "cargo",
                    "test",
                    "--locked",
                    "--workspace",
                    "--features",
                    "different",
                    "suite::case_a"
                ]),
            ),
            (
                "reordered flags",
                json!([
                    "cargo",
                    "test",
                    "--workspace",
                    "--locked",
                    "--all-features",
                    "suite::case_a"
                ]),
            ),
            (
                "appended flag",
                json!([argv.as_slice(), &["--no-default-features"]].concat()),
            ),
            (
                "appended separator",
                json!([argv.as_slice(), &["--", "suite::case_a"]].concat()),
            ),
            (
                "two Cargo filters",
                json!([argv.as_slice(), &["suite::case_a", "suite::case_b"]].concat()),
            ),
            ("empty filter", json!([argv.as_slice(), &[""]].concat())),
        ] {
            let bytes = changed(
                &passing_base,
                &[
                    ("/reruns/0/base/argv", invocation.clone()),
                    ("/reruns/0/head/argv", invocation),
                ],
            );
            check(name, &passing_base, Some(&bytes), ComparisonRerunArgv, &[]);
        }

        let libtest = [argv.as_slice(), &["--", "--nocapture"]].concat();
        let filters = [libtest.as_slice(), &["suite::case_a", "suite::case_b"]].concat();
        let libtest_control: Value = serde_json::from_slice(&changed(
            &passing_base,
            &[
                ("/primary/base/argv", json!(libtest)),
                ("/primary/head/argv", json!(libtest)),
                ("/reruns/0/base/argv", json!(filters)),
                ("/reruns/0/head/argv", json!(filters)),
            ],
        ))
        .unwrap();
        let libtest_flag = [filters.as_slice(), &["--ignored"]].concat();
        let changed_libtest = changed(
            &libtest_control,
            &[
                ("/reruns/0/base/argv", json!(libtest_flag)),
                ("/reruns/0/head/argv", json!(libtest_flag)),
            ],
        );
        check(
            "appended libtest flag",
            &libtest_control,
            Some(&changed_libtest),
            ComparisonRerunArgv,
            &[],
        );

        for field in [
            "/unexpected",
            "/primary/unexpected",
            "/primary/head/unexpected",
            "/primary/head/conditions/unexpected",
            "/primary/head/failed_tests/0/unexpected",
        ] {
            check(
                field,
                &control,
                Some(&changed(&control, &[(field, json!(true))])),
                ComparisonEvidenceUnreadable,
                &[],
            );
        }
        check(
            "invalid JSON",
            &control,
            Some(b"{"),
            ComparisonEvidenceUnreadable,
            &[],
        );
        check(
            "absent file",
            &control,
            None,
            ComparisonEvidenceUnavailable,
            &[],
        );
        assert_eq!(reached, ComparisonRefusal::ALL.iter().copied().collect());
    }

    #[test]
    fn evidence_is_a_nonempty_regular_file_in_the_campaign() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("campaign");
        fs::create_dir_all(root.join(".cm")).unwrap();
        fs::create_dir_all(root.join("01-a/u/notes")).unwrap();
        fs::write(root.join(".cm/state.json"), "{}").unwrap();
        fs::write(root.join("01-a/u/empty.md"), "").unwrap();
        fs::write(root.join("01-a/u/notes/found.md"), "Found.\n").unwrap();
        fs::write(temp.path().join("outside.md"), "x").unwrap();
        let resolve = |rel: &str| CampaignFile::resolve(&root, &root.join(rel));
        assert_eq!(
            resolve("01-a/u/notes/found.md").unwrap().as_str(),
            "01-a/u/notes/found.md"
        );
        assert!(matches!(
            resolve("01-a/u/notes"),
            Err(FileError::NotFile(_))
        ));
        assert!(matches!(
            resolve("01-a/u/empty.md"),
            Err(FileError::Empty(_))
        ));
        assert!(matches!(
            resolve(".cm/state.json"),
            Err(FileError::Runtime(_))
        ));
        assert!(matches!(resolve("nope.md"), Err(FileError::Missing(_))));
        assert!(matches!(resolve("."), Err(FileError::Outside { .. })));
        assert!(matches!(
            resolve("../outside.md"),
            Err(FileError::Outside { .. })
        ));
    }
}
