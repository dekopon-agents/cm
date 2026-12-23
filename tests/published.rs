//! One table: whether a commit is published, at every place `cm` decides it. Each row is
//! a cell: a place, the state of the clone, the commit given, and the required answer.
//! Every row runs in throwaway repositories against a stand-in API.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    /// `card create --at`, as every registration reads its file.
    Register,
    /// `epoch apply`: the table is read at `HEAD`.
    Apply,
    /// `submit --worktree --commit`.
    SubmitCommit,
    /// `bug-result --worktree`, with `--commit` or at `HEAD`.
    BugResult,
    /// `claim --worktree`: main's tip is the claim's base.
    ClaimBase,
    /// `submit --worktree` on a card branch: the patch id from the merge base with main.
    PullPatch,
    /// `submit --worktree --direct`: rebased onto main and pushed to it.
    DirectPush,
    /// `submit --lane --claim --commit` and `bug-result --lane --claim --commit`.
    Bare,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Shape {
    /// The fetch of main succeeds; no ref shadows anything.
    Fresh,
    /// The clone's refspec does not fetch main, and its `origin/main` is behind.
    StaleBehind,
    /// The clone's refspec does not fetch main, and it has no `origin/main`.
    StaleMissing,
    /// `origin` cannot be fetched.
    FetchFails,
    /// A local branch named `origin/main` at a commit only this clone has.
    BranchShadow,
    /// A local tag named `origin/main` there.
    TagShadow,
    /// A tag named `origin/main` that only the remote holds, on a pushed side branch.
    RemoteTagShadow,
    /// A tag named `main`: local, or on the remote for the direct push.
    MainTag,
    /// `HEAD` detached at the same commit.
    Detached,
    /// A `--depth 1` clone, made after main moved past the commit the scene started at.
    Shallow,
    /// The same, and that first commit fetched alone by its id.
    ShallowCut,
    /// A local replacement ref for the blob the place reads.
    ReplacedBlob,
    /// A local replacement ref for the commit the place reads, whose file differs.
    ReplacedCommit,
    /// `git replace --graft <main's new tip> <the commit only this clone has>`.
    ReplaceGraft,
    /// The same parent given by a line in `.git/info/grafts`.
    GraftsFile,
    /// Main moved to a new commit before the claim, then was forced back behind it.
    Rewound,
    /// `origin`'s push URL is another repository; the fetch reads the real one.
    SplitPush,
    /// The caller exported `GIT_DIR`, naming a second repository whose main holds the
    /// commit given, and `GIT_WORK_TREE`, naming the checkout, as a hook would.
    CallerGitDir,
    /// A `textconv` driver for the files the card changes.
    Textconv,
    /// `color.ui=always` in the clone's configuration (case table 5, Cf1).
    ColorAlways,
    /// `GIT_PAGER_IN_USE` exported, with a terminal named (En3).
    PagerInUse,
    /// `push.followTags` set, and a local annotated tag on main's commit (Cf10).
    FollowTags,
    /// The first submit's push fails once (a `pre-push` hook); main took two appends to
    /// one file, one before each submit (Wi2).
    PushFailsTwoAppends,
    /// The same, with a commit before the first submit and its revert before the second.
    PushFailsRevertPair,
    /// Main took two appends after the claim, and the worker rebased onto it by hand (Wi3).
    WorkerRebased,
    /// Origin is itself a `--depth 2` clone, cut above the recipe's last change (Re1).
    ShallowOrigin,
    /// Origin is swapped for a `--depth 2` clone of a rewritten main; this clone is
    /// complete, and its fetch may not take the shallow root (case table 6, Fe4).
    ShallowOriginComplete,
    /// `ShallowOriginComplete`, and a local branch named `FETCH_HEAD` at main's old tip
    /// (case table 7, Ft5).
    FetchHeadBranch,
    /// The same with a tag of that name (Ft6).
    FetchHeadTag,
    /// The worker's own `rebase -i` of the card's commits is paused at an `edit` (Rb3, Rb11).
    WorkerRebasePaused,
    /// The adopted file's first registration is answered 503 (Su9).
    RegisterFailsOnce,
    /// The first registration is refused for its token, so the first submit stops after its
    /// push and prints the command that reports it (Su3; case table 7, S2; case table 23, P3).
    RegisterRefusedOnce,
    /// The same, and main moves on before that command runs (Su4).
    RegisterRefusedThenMoved,
    /// The same, and main is forced back off the pushed commit before it runs (Su15).
    RegisterRefusedThenRewound,
    /// The same, and the worker commits more work and submits plainly (J3, Ck9).
    RegisterRefusedThenMoreWork,
    /// The same, and the worker amends the pushed commit's message and submits plainly
    /// (Ck13).
    RegisterRefusedThenAmended,
    /// Git pushes, then exits 128, as when the reply is lost (Su5).
    PushReplyLost,
    /// Main moves on before the submit; the push's reply is lost and the fetch that asks
    /// whether it landed fails once (Su5 with Su10): the worktree is left on the pushed
    /// commit, a plain submit prints the command, and that command reports it.
    PushReplyLostThenFetchFails,
    /// The same, and main moves on before the plain submit, which must name the pushed
    /// commit and not main's tip (S2's entry rule).
    LostReplyThenMoved,
    /// The same; then main takes a commit removing the card's file, and the worker commits
    /// more and submits plainly (Ck11, R6-5).
    LostReplyThenRemoved,
    /// The push's reply is lost and it lands a moment later, after the printed command's
    /// first fetch (Ck14): that command, run again, reports it.
    PushLandsAfterTheCheck,
    /// Main moves on before the submit; the push's reply is lost and it lands late; the
    /// fetch after the next one fails once.
    /// Then main takes a commit removing the card's file, and the worker commits more and
    /// submits plainly: main keeps the removal (R7-2).
    LateLandingThenRemoved,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Given {
    /// A commit main holds.
    OnMain,
    /// A commit only on a branch: local, or the shadow's.
    BranchOnly,
    /// An id this clone does not know and main does not hold.
    UnknownNotOnMain,
    /// A commit someone else just pushed to main, given abbreviated, never fetched here.
    JustPushed,
    /// No commit given: the place reads `HEAD`, which main holds.
    HeadOnMain,
    /// No commit given: `HEAD` is a commit only this clone has.
    HeadLocal,
    /// `HEAD` is on main and main has moved past it.
    HeadBehind,
    /// The place takes no commit.
    None,
    /// The commit main held before it was rewound (`Rewound`).
    Dropped,
    /// The commit at the head of the second repository (`CallerGitDir`).
    Second,
    /// The claim's own base: nothing of the card's (case table 7, Hd11).
    ClaimsBase,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Want {
    Accept,
    Refuse,
}

use Given as G;
use Place as P;
use Shape as S;
use Want::{Accept, Refuse};

const ROWS: &[(Place, Shape, Given, Want)] = &[
    // P1: every registration.
    (P::Register, S::Fresh, G::OnMain, Accept),
    (P::Register, S::Fresh, G::BranchOnly, Refuse),
    (P::Register, S::Fresh, G::UnknownNotOnMain, Refuse),
    (P::Register, S::Fresh, G::JustPushed, Accept),
    (P::Register, S::StaleBehind, G::OnMain, Accept),
    (P::Register, S::StaleMissing, G::OnMain, Accept),
    (P::Register, S::FetchFails, G::OnMain, Refuse),
    (P::Register, S::BranchShadow, G::BranchOnly, Refuse),
    (P::Register, S::TagShadow, G::BranchOnly, Refuse),
    (P::Register, S::RemoteTagShadow, G::BranchOnly, Refuse),
    (P::Register, S::MainTag, G::BranchOnly, Refuse),
    (P::Register, S::MainTag, G::OnMain, Accept),
    // P2: `epoch apply` reads `HEAD`.
    (P::Apply, S::Fresh, G::HeadOnMain, Accept),
    (P::Apply, S::Fresh, G::HeadLocal, Refuse),
    (P::Apply, S::Fresh, G::HeadBehind, Accept),
    (P::Apply, S::StaleBehind, G::HeadOnMain, Accept),
    (P::Apply, S::StaleMissing, G::HeadOnMain, Accept),
    (P::Apply, S::FetchFails, G::HeadOnMain, Refuse),
    (P::Apply, S::BranchShadow, G::HeadLocal, Refuse),
    (P::Apply, S::TagShadow, G::HeadLocal, Refuse),
    (P::Apply, S::RemoteTagShadow, G::HeadLocal, Refuse),
    (P::Apply, S::Detached, G::HeadOnMain, Accept),
    (P::Apply, S::Detached, G::HeadLocal, Refuse),
    // P3: `submit --worktree --commit`.
    (P::SubmitCommit, S::Fresh, G::OnMain, Accept),
    (P::SubmitCommit, S::Fresh, G::BranchOnly, Refuse),
    (P::SubmitCommit, S::Fresh, G::UnknownNotOnMain, Refuse),
    (P::SubmitCommit, S::Fresh, G::JustPushed, Accept),
    (P::SubmitCommit, S::StaleBehind, G::OnMain, Accept),
    (P::SubmitCommit, S::StaleMissing, G::OnMain, Accept),
    (P::SubmitCommit, S::FetchFails, G::OnMain, Refuse),
    (P::SubmitCommit, S::BranchShadow, G::BranchOnly, Refuse),
    (P::SubmitCommit, S::TagShadow, G::BranchOnly, Refuse),
    (P::SubmitCommit, S::RemoteTagShadow, G::BranchOnly, Refuse),
    (P::SubmitCommit, S::Fresh, G::ClaimsBase, Refuse),
    // P4: `bug-result --worktree`.
    (P::BugResult, S::Fresh, G::OnMain, Accept),
    (P::BugResult, S::Fresh, G::BranchOnly, Refuse),
    (P::BugResult, S::Fresh, G::UnknownNotOnMain, Refuse),
    (P::BugResult, S::Fresh, G::JustPushed, Accept),
    (P::BugResult, S::Fresh, G::HeadOnMain, Accept),
    (P::BugResult, S::Fresh, G::HeadLocal, Refuse),
    (P::BugResult, S::StaleMissing, G::HeadOnMain, Accept),
    (P::BugResult, S::FetchFails, G::HeadOnMain, Refuse),
    (P::BugResult, S::BranchShadow, G::HeadLocal, Refuse),
    // P5: the claim's base is the remote tip.
    (P::ClaimBase, S::Fresh, G::None, Accept),
    (P::ClaimBase, S::StaleBehind, G::None, Accept),
    (P::ClaimBase, S::StaleMissing, G::None, Accept),
    (P::ClaimBase, S::FetchFails, G::None, Refuse),
    (P::ClaimBase, S::BranchShadow, G::None, Accept),
    (P::ClaimBase, S::TagShadow, G::None, Accept),
    (P::ClaimBase, S::RemoteTagShadow, G::None, Accept),
    (P::ClaimBase, S::MainTag, G::None, Accept),
    // P6: the patch id is taken from the merge base with the remote tip.
    (P::PullPatch, S::Fresh, G::None, Accept),
    (P::PullPatch, S::StaleMissing, G::None, Accept),
    (P::PullPatch, S::FetchFails, G::None, Refuse),
    (P::PullPatch, S::BranchShadow, G::None, Accept),
    (P::PullPatch, S::TagShadow, G::None, Accept),
    // P7: only the card's commit reaches main.
    (P::DirectPush, S::Fresh, G::None, Accept),
    (P::DirectPush, S::StaleBehind, G::None, Accept),
    (P::DirectPush, S::FetchFails, G::None, Refuse),
    (P::DirectPush, S::BranchShadow, G::None, Accept),
    (P::DirectPush, S::TagShadow, G::None, Accept),
    (P::DirectPush, S::MainTag, G::None, Accept),
    // P8: no checkout, so the caller's word is sent as given.
    (P::Bare, S::Fresh, G::UnknownNotOnMain, Accept),
    // Case table 4, class 1: shallow clones (1.1 to 1.5).
    (P::Register, S::Shallow, G::OnMain, Accept),
    (P::SubmitCommit, S::Shallow, G::OnMain, Accept),
    (P::BugResult, S::Shallow, G::OnMain, Accept),
    (P::Register, S::ShallowCut, G::OnMain, Accept),
    (P::Apply, S::Shallow, G::HeadOnMain, Accept),
    (P::PullPatch, S::Shallow, G::None, Accept),
    (P::ClaimBase, S::Shallow, G::None, Accept),
    (P::DirectPush, S::Shallow, G::None, Accept),
    // Replacement objects and grafts (1.6 to 1.11).
    (P::Register, S::ReplacedBlob, G::OnMain, Accept),
    (P::Register, S::ReplacedCommit, G::OnMain, Accept),
    (P::Register, S::ReplaceGraft, G::BranchOnly, Refuse),
    (P::Apply, S::ReplaceGraft, G::HeadLocal, Refuse),
    (P::SubmitCommit, S::ReplaceGraft, G::BranchOnly, Refuse),
    (P::BugResult, S::ReplaceGraft, G::HeadLocal, Refuse),
    (P::Register, S::GraftsFile, G::BranchOnly, Refuse),
    (P::Apply, S::GraftsFile, G::HeadLocal, Refuse),
    (P::SubmitCommit, S::GraftsFile, G::BranchOnly, Refuse),
    (P::BugResult, S::GraftsFile, G::HeadLocal, Refuse),
    (P::Apply, S::ReplacedCommit, G::HeadOnMain, Accept),
    (P::ClaimBase, S::ReplacedCommit, G::None, Accept),
    (P::PullPatch, S::ReplacedBlob, G::None, Accept),
    // Main rewound or rewritten (1.12, 1.13, 1.15).
    (P::Register, S::Rewound, G::Dropped, Refuse),
    // A split push URL (1.17), a caller's GIT_DIR (1.18), a textconv driver (the patch id).
    (P::DirectPush, S::SplitPush, G::None, Refuse),
    (P::Register, S::CallerGitDir, G::Second, Refuse),
    (P::PullPatch, S::Textconv, G::None, Accept),
    // Case table 5.
    (P::PullPatch, S::ColorAlways, G::None, Accept),
    (P::PullPatch, S::PagerInUse, G::None, Accept),
    (P::DirectPush, S::FollowTags, G::None, Accept),
    (P::DirectPush, S::PushFailsTwoAppends, G::None, Accept),
    (P::DirectPush, S::PushFailsRevertPair, G::None, Accept),
    (P::DirectPush, S::WorkerRebased, G::None, Accept),
    (P::Apply, S::ShallowOrigin, G::HeadOnMain, Refuse),
    // Case table 6.
    (P::Register, S::ShallowOriginComplete, G::OnMain, Refuse),
    // Case table 7.
    (P::Register, S::FetchHeadBranch, G::OnMain, Refuse),
    (P::Register, S::FetchHeadTag, G::OnMain, Refuse),
    (P::DirectPush, S::WorkerRebasePaused, G::None, Refuse),
    (P::PullPatch, S::WorkerRebasePaused, G::None, Refuse),
    (P::DirectPush, S::RegisterFailsOnce, G::None, Accept),
    (P::DirectPush, S::RegisterRefusedOnce, G::None, Accept),
    (P::DirectPush, S::RegisterRefusedThenMoved, G::None, Accept),
    (
        P::DirectPush,
        S::RegisterRefusedThenRewound,
        G::None,
        Refuse,
    ),
    (
        P::DirectPush,
        S::RegisterRefusedThenMoreWork,
        G::None,
        Accept,
    ),
    (
        P::DirectPush,
        S::RegisterRefusedThenAmended,
        G::None,
        Accept,
    ),
    (P::DirectPush, S::PushReplyLost, G::None, Accept),
    (P::DirectPush, S::LostReplyThenMoved, G::None, Accept),
    (P::DirectPush, S::LostReplyThenRemoved, G::None, Accept),
    (P::DirectPush, S::PushLandsAfterTheCheck, G::None, Accept),
    (
        P::DirectPush,
        S::PushReplyLostThenFetchFails,
        G::None,
        Accept,
    ),
    (P::DirectPush, S::LateLandingThenRemoved, G::None, Accept),
];

const UNKNOWN: &str = "0123456789abcdef0123456789abcdef01234567";

const LANES: &str = r#"
[files]
"template/frame" = "recipes/frame.md"

[[lanes]]
worker = "model"
kit = { harness = "codex", model = "model-a", effort = "high", recipe = { template = "frame", rules = [], skills = [] } }
limits = { capacity = 1, lease = 3600, attempts = 3 }
lane = { name = "lane-a", asks = 2, preflight = false, after = [], adopts = false }
"#;

struct Scene {
    _dir: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
    tokens: PathBuf,
    /// The commit pushed to main when the scene was made.
    start: String,
    /// The commit `Rewound` takes off main.
    dropped: std::cell::RefCell<String>,
    /// The second repository's head, and its `.git`, for `CallerGitDir`.
    second: std::cell::RefCell<(String, String)>,
}

impl Scene {
    fn new(direct: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut files = vec![
            (".gitignore", "/target/\n"),
            ("cards/card-1.md", "one\n"),
            ("epochs/demo.toml", LANES),
            ("recipes/frame.md", "{{card}}\n"),
        ];
        if direct {
            files.push(DIRECT_GRANT);
        }
        let work = repository(&root, &files);
        let start = sh(&work, &["rev-parse", "HEAD"]);
        let tokens = root.join("tokens");
        for scope in ["plan", "read", "admin", "run"] {
            token(&tokens, "demo", scope, None);
        }
        token(&tokens, "demo", "work", Some("lane-a"));
        Self {
            _dir: dir,
            root,
            work,
            tokens,
            start,
            dropped: Default::default(),
            second: Default::default(),
        }
    }

    /// The second clone of `origin`, made on first use.
    fn other(&self) -> PathBuf {
        let other = self.root.join("other");
        if !other.exists() {
            sh(
                &self.root,
                &["clone", "-q", self.origin().to_str().unwrap(), "other"],
            );
            sh(&other, &["config", "user.email", "o@example.invalid"]);
            sh(&other, &["config", "user.name", "o"]);
        }
        other
    }

    /// What must exist before the row's place starts: a shallow clone in place of the
    /// checkout, main moved on before the claim, a second repository.
    fn prepare(&self, place: Place, shape: Shape) {
        match shape {
            S::Shallow | S::ShallowCut => {
                if place == P::PullPatch {
                    let other = self.other();
                    sh(&other, &["checkout", "-q", "-b", "card-elsewhere"]);
                    std::fs::write(other.join("cards/elsewhere.md"), "card\n").unwrap();
                    sh(&other, &["add", "--all"]);
                    sh(&other, &["commit", "-q", "-m", "the card, begun elsewhere"]);
                    sh(
                        &other,
                        &["push", "-q", "origin", "HEAD:refs/heads/card/demo/card-1"],
                    );
                    sh(&other, &["checkout", "-q", "main"]);
                }
                self.pushed_elsewhere();
                std::fs::remove_dir_all(&self.work).unwrap();
                let url = format!("file://{}", self.origin().display());
                sh(
                    &self.root,
                    &[
                        "clone",
                        "-q",
                        "--depth",
                        "1",
                        &url,
                        self.work.to_str().unwrap(),
                    ],
                );
                sh(&self.work, &["config", "user.email", "t@example.invalid"]);
                sh(&self.work, &["config", "user.name", "t"]);
                assert_eq!(
                    sh(&self.work, &["rev-parse", "--is-shallow-repository"]),
                    "true"
                );
                if shape == S::ShallowCut {
                    sh(&self.work, &["fetch", "-q", "origin", &self.start]);
                }
            }
            S::ShallowOrigin => {
                self.pushed_elsewhere();
                self.pushed_elsewhere();
                let cut = self.root.join("cut.git");
                let url = format!("file://{}", self.origin().display());
                sh(
                    &self.root,
                    &[
                        "clone",
                        "-q",
                        "--bare",
                        "--depth",
                        "2",
                        &url,
                        cut.to_str().unwrap(),
                    ],
                );
                std::fs::remove_dir_all(&self.work).unwrap();
                let url = format!("file://{}", cut.display());
                sh(
                    &self.root,
                    &["clone", "-q", &url, self.work.to_str().unwrap()],
                );
                assert_eq!(
                    sh(&self.work, &["rev-parse", "--is-shallow-repository"]),
                    "true"
                );
            }
            S::ShallowOriginComplete | S::FetchHeadBranch | S::FetchHeadTag => {
                let other = self.other();
                sh(&other, &["checkout", "-q", "--orphan", "rewritten"]);
                for n in 0..3 {
                    std::fs::write(other.join(format!("rewritten-{n}.txt")), "r\n").unwrap();
                    sh(&other, &["add", "--all"]);
                    sh(&other, &["commit", "-q", "-m", "main, rewritten"]);
                }
                sh(
                    &other,
                    &["push", "-q", "-f", "origin", "HEAD:refs/heads/main"],
                );
                let cut = self.root.join("cut.git");
                let url = format!("file://{}", self.origin().display());
                let to = cut.to_str().unwrap();
                sh(
                    &self.root,
                    &["clone", "-q", "--bare", "--depth", "2", &url, to],
                );
                sh(&self.work, &["remote", "set-url", "origin", to]);
                match shape {
                    S::FetchHeadBranch => sh(&self.work, &["branch", "FETCH_HEAD", &self.start]),
                    S::FetchHeadTag => sh(&self.work, &["tag", "FETCH_HEAD", &self.start]),
                    _ => String::new(),
                };
            }
            S::Rewound => {
                *self.dropped.borrow_mut() = self.pushed_elsewhere();
                sh(&self.work, &["fetch", "-q", "origin"]);
            }
            S::ReplacedCommit if place == P::Apply => {
                self.pushed_elsewhere();
                sh(&self.work, &["pull", "-q", "--ff-only", "origin", "main"]);
            }
            S::CallerGitDir => {
                let second = repository(
                    &self.root.join("second"),
                    &[("cards/card-1.md", "second\n")],
                );
                let head = sh(&second, &["rev-parse", "HEAD"]);
                let dir = second.join(".git").to_str().unwrap().to_owned();
                *self.second.borrow_mut() = (head, dir);
            }
            _ => {}
        }
    }

    /// A commit object whose tree is `at`'s `HEAD` with the card and the recipe changed,
    /// with `HEAD`'s parent, if any. `at` is left where it was.
    fn fake(&self, at: &Path) -> String {
        let target = sh(at, &["rev-parse", "HEAD"]);
        let parent = sh(at, &["rev-list", "--parents", "-1", "HEAD"]);
        let parent = parent.split_whitespace().nth(1).map(str::to_owned);
        std::fs::write(at.join("cards/card-1.md"), "replaced\n").unwrap();
        std::fs::write(at.join("recipes/frame.md"), "replaced\n").unwrap();
        sh(at, &["commit", "-q", "-am", "fake"]);
        let tree = sh(at, &["rev-parse", "HEAD^{tree}"]);
        let mut args = vec!["commit-tree", tree.as_str(), "-m", "fake"];
        if let Some(parent) = &parent {
            args.extend(["-p", parent.as_str()]);
        }
        let fake = sh(at, &args);
        sh(at, &["checkout", "-q", "--detach", &target]);
        fake
    }

    fn origin(&self) -> PathBuf {
        self.root.join("origin.git")
    }

    fn git_path(&self, at: &Path, name: &str) -> String {
        sh(
            at,
            &["rev-parse", "--path-format=absolute", "--git-path", name],
        )
    }

    fn remote_main(&self) -> String {
        sh(&self.origin(), &["rev-parse", "refs/heads/main"])
    }

    /// A commit in `at`'s checkout, on whatever `HEAD` is, not pushed.
    fn local_commit(&self, at: &Path, what: &str) -> String {
        std::fs::write(at.join("cards/card-1.md"), format!("{what}\n")).unwrap();
        sh(at, &["commit", "-q", "-am", what]);
        sh(at, &["rev-parse", "HEAD"])
    }

    /// A second clone pushes a commit to main. Returns its id.
    fn pushed_elsewhere(&self) -> String {
        let other = self.other();
        sh(&other, &["pull", "-q", "--ff-only", "origin", "main"]);
        let n = std::fs::read_dir(&other).unwrap().count();
        std::fs::write(other.join(format!("elsewhere-{n}.txt")), "elsewhere\n").unwrap();
        sh(&other, &["add", "--all"]);
        sh(&other, &["commit", "-q", "-m", "pushed elsewhere"]);
        let id = sh(&other, &["rev-parse", "HEAD"]);
        sh(&other, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        id
    }

    /// A second clone writes `path` (or removes it, given `None`) and pushes to main.
    fn elsewhere(&self, path: &str, text: Option<&str>) -> String {
        let other = self.other();
        sh(&other, &["checkout", "-q", "main"]);
        sh(&other, &["pull", "-q", "--ff-only", "origin", "main"]);
        match text {
            Some(text) => std::fs::write(other.join(path), text).unwrap(),
            None => std::fs::remove_file(other.join(path)).unwrap(),
        }
        sh(&other, &["add", "--all"]);
        sh(
            &other,
            &["commit", "-q", "-m", &format!("{path}, elsewhere")],
        );
        sh(&other, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        sh(&other, &["rev-parse", "HEAD"])
    }

    /// A hook in `at` that runs `body` the first time only.
    fn hook_once(&self, at: &Path, name: &str, body: &str) {
        let hooks = PathBuf::from(sh(
            at,
            &["rev-parse", "--path-format=absolute", "--git-path", "hooks"],
        ));
        std::fs::create_dir_all(&hooks).unwrap();
        let mark = self.root.join(format!("{name}.ran"));
        let script = format!(
            "#!/bin/sh\n[ -e '{}' ] && exit 0\ntouch '{}'\n{body}\n",
            mark.display(),
            mark.display()
        );
        executable(&hooks.join(name), &script);
    }

    /// Makes the shape in `at`, a checkout of this scene. `local` is the commit only
    /// this clone has, which a shadow points at; the remote tag's commit is returned in
    /// its place for that shape.
    fn shape(&self, at: &Path, shape: Shape, local: &str) -> String {
        let not_main = || {
            sh(
                at,
                &[
                    "config",
                    "remote.origin.fetch",
                    "+refs/heads/nothing:refs/remotes/origin/nothing",
                ],
            );
        };
        match shape {
            S::Fresh => {}
            S::StaleBehind => not_main(),
            S::StaleMissing => {
                not_main();
                sh(at, &["update-ref", "-d", "refs/remotes/origin/main"]);
            }
            S::FetchFails => {
                let real = self.origin();
                sh(
                    at,
                    &[
                        "remote",
                        "set-url",
                        "origin",
                        self.root.join("missing.git").to_str().unwrap(),
                    ],
                );
                sh(
                    at,
                    &[
                        "remote",
                        "set-url",
                        "--push",
                        "origin",
                        real.to_str().unwrap(),
                    ],
                );
            }
            S::BranchShadow => {
                sh(at, &["branch", "origin/main", local]);
            }
            S::TagShadow => {
                sh(at, &["tag", "origin/main", local]);
            }
            S::RemoteTagShadow => {
                sh(
                    at,
                    &["push", "-q", "origin", &format!("{local}:refs/heads/side")],
                );
                sh(
                    at,
                    &[
                        "push",
                        "-q",
                        "origin",
                        &format!("{local}:refs/tags/origin/main"),
                    ],
                );
            }
            S::MainTag => {
                sh(at, &["tag", "main", local]);
                sh(
                    at,
                    &["push", "-q", "origin", &format!("{local}:refs/tags/main")],
                );
                sh(at, &["tag", "-d", "main"]);
                sh(at, &["tag", "main", local]);
            }
            S::Detached => {
                sh(at, &["checkout", "-q", "--detach"]);
            }
            S::Shallow | S::ShallowCut | S::CallerGitDir => {}
            S::ReplacedBlob => {
                let blob = sh(at, &["rev-parse", "HEAD:cards/card-1.md"]);
                let other = self.root.join("replacement.txt");
                std::fs::write(&other, "replaced\n").unwrap();
                let new = sh(at, &["hash-object", "-w", other.to_str().unwrap()]);
                sh(at, &["replace", &blob, &new]);
            }
            S::ReplacedCommit => {
                let target = sh(at, &["rev-parse", "HEAD"]);
                let fake = self.fake(at);
                sh(at, &["replace", &target, &fake]);
            }
            S::ReplaceGraft | S::GraftsFile => {
                let tip = self.pushed_elsewhere();
                sh(
                    at,
                    &[
                        "fetch",
                        "-q",
                        "origin",
                        "+refs/heads/main:refs/remotes/origin/main",
                    ],
                );
                match shape {
                    S::ReplaceGraft => {
                        sh(at, &["replace", "--graft", &tip, local]);
                    }
                    _ => {
                        let grafts = PathBuf::from(sh(
                            at,
                            &[
                                "rev-parse",
                                "--path-format=absolute",
                                "--git-path",
                                "info/grafts",
                            ],
                        ));
                        std::fs::create_dir_all(grafts.parent().unwrap()).unwrap();
                        std::fs::write(grafts, format!("{tip} {local}\n")).unwrap();
                    }
                }
            }
            S::Rewound => {
                sh(
                    &self.other(),
                    &[
                        "push",
                        "-q",
                        "-f",
                        "origin",
                        &format!("{}:refs/heads/main", self.start),
                    ],
                );
            }
            S::SplitPush => {
                let elsewhere = self.root.join("elsewhere.git");
                sh(
                    &self.root,
                    &[
                        "clone",
                        "-q",
                        "--bare",
                        self.origin().to_str().unwrap(),
                        elsewhere.to_str().unwrap(),
                    ],
                );
                sh(
                    at,
                    &[
                        "remote",
                        "set-url",
                        "--push",
                        "origin",
                        elsewhere.to_str().unwrap(),
                    ],
                );
            }
            S::Textconv => {
                let attributes = PathBuf::from(sh(
                    at,
                    &[
                        "rev-parse",
                        "--path-format=absolute",
                        "--git-path",
                        "info/attributes",
                    ],
                ));
                std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
                std::fs::write(attributes, "*.md diff=upper\n").unwrap();
                sh(at, &["config", "diff.upper.textconv", "sed s/a/A/g"]);
            }
            S::ColorAlways => {
                sh(at, &["config", "color.ui", "always"]);
            }
            S::PagerInUse
            | S::ShallowOrigin
            | S::ShallowOriginComplete
            | S::FetchHeadBranch
            | S::FetchHeadTag => {}
            S::RegisterFailsOnce
            | S::RegisterRefusedOnce
            | S::RegisterRefusedThenMoved
            | S::RegisterRefusedThenRewound
            | S::RegisterRefusedThenMoreWork
            | S::RegisterRefusedThenAmended
            | S::PushReplyLost
            | S::PushReplyLostThenFetchFails
            | S::LostReplyThenMoved
            | S::LostReplyThenRemoved
            | S::PushLandsAfterTheCheck
            | S::LateLandingThenRemoved => {}
            S::WorkerRebasePaused => {
                for n in 0..2 {
                    std::fs::write(at.join(format!("more-{n}.txt")), "more\n").unwrap();
                    sh(at, &["add", "--all"]);
                    sh(at, &["commit", "-q", "-m", "more of the card"]);
                }
                let edit = self.root.join("edit-first");
                executable(
                    &edit,
                    "#!/bin/sh\nsed '1s/^pick/edit/' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
                );
                let paused = std::process::Command::new("git")
                    .current_dir(at)
                    .env("GIT_SEQUENCE_EDITOR", &edit)
                    .args(["rebase", "-q", "-i", &self.start])
                    .output()
                    .unwrap();
                assert!(paused.status.success(), "{:?}", text(&paused));
                assert!(Path::new(&self.git_path(at, "rebase-merge")).exists());
            }
            S::FollowTags => {
                sh(at, &["config", "push.followTags", "true"]);
                sh(
                    at,
                    &["tag", "-a", "followed", "-m", "a local tag", &self.start],
                );
            }
            S::PushFailsTwoAppends => {
                self.hook_once(at, "pre-push", "exit 1");
                self.elsewhere("journal.txt", Some("p1\n"));
            }
            S::PushFailsRevertPair => {
                self.hook_once(at, "pre-push", "exit 1");
                self.elsewhere("reverted.txt", Some("x\n"));
            }
            S::WorkerRebased => {
                self.elsewhere("journal.txt", Some("p1\n"));
                self.elsewhere("journal.txt", Some("p1\np2\n"));
                sh(
                    at,
                    &[
                        "fetch",
                        "-q",
                        "origin",
                        "+refs/heads/main:refs/remotes/origin/main",
                    ],
                );
                sh(at, &["rebase", "-q", "refs/remotes/origin/main"]);
            }
        }
        local.to_owned()
    }
}

/// The stand-in: a claim answers as `claimed` gives, and every other route takes the call.
fn api(claimed: serde_json::Value) -> StandIn {
    api_failing(claimed, None, false)
}

/// As `api`, with the first registration of a revision answered `first`, and registrations
/// and reports answered as the service does. With `lose`, the first report the service takes
/// loses its reply, and the call sent again is refused for its token.
fn api_failing(claimed: serde_json::Value, first: Option<(u16, String)>, lose: bool) -> StandIn {
    let failed = std::sync::atomic::AtomicBool::new(false);
    let store = std::sync::Mutex::new(Store::default());
    let lost = std::sync::atomic::AtomicUsize::new(usize::from(!lose) * 2);
    StandIn::start(move |req, _| {
        use std::sync::atomic::Ordering::SeqCst;
        let result = req.path.ends_with("/result");
        if result && lost.compare_exchange(1, 2, SeqCst, SeqCst).is_ok() {
            return (401, problem("token_expired", "the token has expired"));
        }
        if let Some(answer) = no_history(req) {
            return answer;
        }
        let path = req.path.as_str();
        let registration = path.starts_with("/v1/revisions/") && !path.ends_with("/accept");
        if let (true, Some((status, body))) = (registration, &first)
            && !failed.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return (*status, body.clone());
        }
        if let Some((status, body)) = store.lock().unwrap().answer(req) {
            if result && status == 200 && lost.compare_exchange(0, 1, SeqCst, SeqCst).is_ok() {
                return (503, problem("store", "the reply was lost"));
            }
            return (status, body);
        }
        let answer = if path.ends_with("/starts") {
            json!({"lane": "lane-a", "launch": req.json()["launch"]})
        } else if path.ends_with("/claims") {
            claimed.clone()
        } else if path.starts_with("/v1/revisions/") {
            let name = path
                .split('?')
                .next()
                .unwrap_or_default()
                .trim_start_matches("/v1/revisions/")
                .trim_end_matches("/accept");
            let mark = match path.ends_with("/accept") {
                true => json!("0123456789abcdef0123456789abcdef"),
                false => json!(null),
            };
            json!({"reference": format!("cmrn::{name}@{}", req.json()["commit"].as_str().unwrap_or_default()), "hash": req.json()["hash"], "mark": mark})
        } else if path == "/v1/epochs/demo" {
            json!({"epoch": "demo", "lanes": ["lane-a"]})
        } else if path.contains("/cards/") {
            json!({"repeated": false, "receipt": {"kind": "created", "card": "card-1"}, "opened": []})
        } else {
            json!({"repeated": false, "receipt": {"kind": "submitted", "card": "card-1", "submission": 1}, "opened": []})
        };
        (200, answer.to_string())
    })
}

fn work_card(base: &str) -> serde_json::Value {
    json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "card-1",
        "card_kind": "work", "target": {"repository": "o/r", "branch": "card/demo/card-1",
            "base": {"from": "client", "commit": base}},
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Do the work.\n",
        "pins": [{"reference": format!("cmrn:demo:card/card-1@{base}"), "hash": "00"}]})
}

fn made_card() -> serde_json::Value {
    json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "bug-1", "card_kind": "bug",
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Find it.\n", "pins": []})
}

fn claim(scene: &Scene, api: &StandIn, more: &[&str]) -> Output {
    let mut args = vec![
        "--epoch",
        "demo",
        "claim",
        "--lane",
        "lane-a",
        "--card",
        "card-1",
        "--worktree",
        scene.work.to_str().unwrap(),
    ];
    args.extend_from_slice(more);
    cm(&api.url, &scene.tokens, &args)
}

fn given(scene: &Scene, given: Given, local: &str) -> Option<(String, String)> {
    match given {
        G::OnMain | G::ClaimsBase => Some((scene.start.clone(), scene.start.clone())),
        G::BranchOnly => Some((local.to_owned(), local.to_owned())),
        G::UnknownNotOnMain => Some((UNKNOWN.to_owned(), UNKNOWN.to_owned())),
        G::JustPushed => {
            let id = scene.pushed_elsewhere();
            Some((id[..12].to_owned(), id))
        }
        G::Dropped => {
            let id = scene.dropped.borrow().clone();
            Some((id.clone(), id))
        }
        G::Second => {
            let id = scene.second.borrow().0.clone();
            Some((id.clone(), id))
        }
        G::HeadOnMain | G::HeadLocal | G::HeadBehind | G::None => None,
    }
}

/// What the row's command sent, or that it sent nothing beyond `before` requests.
fn sent(api: &StandIn, before: usize, out: &Output) -> Option<serde_json::Value> {
    sent_of(api.requests(), before, out)
}

/// As `sent`, counting only writes: a registration reads its card line first.
fn written(api: &StandIn, out: &Output) -> Option<serde_json::Value> {
    sent_of(api.writes(), 0, out)
}

fn sent_of(seen: Vec<Request>, before: usize, out: &Output) -> Option<serde_json::Value> {
    match (out.status.success(), seen.len() > before) {
        (true, true) => Some(seen.last().unwrap().json()),
        (false, false) => None,
        (ok, more) => panic!("exit ok {ok} with a request sent {more}: {:?}", text(out)),
    }
}

/// Runs one row and says what was observed: `Accept` with the right commit, or `Refuse`.
fn observe(place: Place, shape: Shape, g: Given) -> Want {
    let scene = Scene::new(matches!(place, P::DirectPush | P::SubmitCommit));
    scene.prepare(place, shape);
    let w = scene.work.to_str().unwrap().to_owned();
    match place {
        P::Register | P::Apply => {
            let local = match g {
                G::HeadLocal | G::BranchOnly => scene.local_commit(&scene.work, "local"),
                G::HeadBehind => {
                    scene.pushed_elsewhere();
                    String::new()
                }
                _ => sh(&scene.work, &["rev-parse", "HEAD"]),
            };
            let local = match (shape, g) {
                (S::BranchShadow | S::TagShadow | S::RemoteTagShadow | S::MainTag, _)
                    if local.is_empty() || local == scene.start =>
                {
                    scene.local_commit(&scene.work, "local")
                }
                _ => local,
            };
            let mut on_main = scene.start.clone();
            if shape == S::StaleBehind {
                scene.shape(&scene.work, shape, "");
                sh(&scene.work, &["checkout", "-q", &scene.start]);
                on_main = scene.local_commit(&scene.work, "behind");
                sh(
                    &scene.work,
                    &[
                        "push",
                        "-q",
                        "origin",
                        &format!("{on_main}:refs/heads/main"),
                    ],
                );
            }
            let local = scene.shape(&scene.work, shape, &local);
            let api = api(json!({}));
            let out = match place {
                P::Register => {
                    let (at, full) = match (shape, g) {
                        (S::StaleBehind, G::OnMain) => (on_main.clone(), on_main.clone()),
                        _ => given(&scene, g, &local).unwrap(),
                    };
                    let file = format!("{w}/cards/card-1.md");
                    let args = [
                        "--epoch",
                        "demo",
                        "card",
                        "create",
                        "--lane",
                        "lane-a",
                        "--file",
                        &file,
                        "--at",
                        &at,
                        "--new-line",
                    ];
                    let out = match shape {
                        S::CallerGitDir => {
                            let dir = scene.second.borrow().1.clone();
                            let env = [("GIT_DIR", dir.as_str()), ("GIT_WORK_TREE", w.as_str())];
                            cm_env(&api.url, &scene.tokens, &env, &args)
                        }
                        _ => cm(&api.url, &scene.tokens, &args),
                    };
                    return match written(&api, &out) {
                        Some(body) => {
                            assert_eq!(body["file"]["commit"], full.as_str());
                            let stored = format!("{full}:cards/card-1.md");
                            let want = sh(&scene.origin(), &["cat-file", "blob", &stored]);
                            assert_eq!(body["file"]["text"].as_str().unwrap().trim_end(), want);
                            Accept
                        }
                        None => Refuse,
                    };
                }
                _ => cm(
                    &api.url,
                    &scene.tokens,
                    &[
                        "--epoch",
                        "demo",
                        "epoch",
                        "apply",
                        &format!("{w}/epochs/demo.toml"),
                    ],
                ),
            };
            match sent(&api, 0, &out) {
                Some(body) => {
                    assert_eq!(body["lanes"][0]["lane"]["name"], "lane-a");
                    let recipe: Vec<_> = api
                        .requests()
                        .into_iter()
                        .filter(|r| r.path.starts_with("/v1/revisions/"))
                        .collect();
                    assert_eq!(recipe.len(), 2, "a registration and an accept");
                    for r in recipe {
                        let body = r.json();
                        assert_eq!(body["commit"], scene.start.as_str(), "{}", r.path);
                        if let Some(text) = body.get("text") {
                            assert_eq!(text, "{{card}}\n");
                        }
                    }
                    Accept
                }
                None => Refuse,
            }
        }
        P::SubmitCommit | P::BugResult => {
            let reply = match place {
                P::SubmitCommit => work_card(&scene.start),
                _ => made_card(),
            };
            let api = api(reply);
            let out = claim(&scene, &api, &["--launch", "launch-1", "--direct"]);
            assert!(out.status.success(), "{:?}", text(&out));
            let local = scene.local_commit(&scene.work, "local");
            let mut on_main = scene.start.clone();
            if matches!(g, G::HeadOnMain) {
                sh(&scene.work, &["checkout", "-q", "--detach", &scene.start]);
            }
            if shape == S::StaleBehind {
                scene.shape(&scene.work, shape, "");
                sh(&scene.work, &["checkout", "-q", "--detach", &scene.start]);
                on_main = scene.local_commit(&scene.work, "behind");
                sh(
                    &scene.work,
                    &[
                        "push",
                        "-q",
                        "origin",
                        &format!("{on_main}:refs/heads/main"),
                    ],
                );
                sh(&scene.work, &["checkout", "-q", "--detach", &local]);
            }
            let local = scene.shape(&scene.work, shape, &local);
            let picked = match (shape, g) {
                (S::StaleBehind, G::OnMain) => Some((on_main.clone(), on_main.clone())),
                (_, G::OnMain) if place == P::SubmitCommit => {
                    let beyond = scene.pushed_elsewhere();
                    Some((beyond.clone(), beyond))
                }
                _ => given(&scene, g, &local),
            };
            let head = sh(&scene.work, &["rev-parse", "HEAD"]);
            let route = match place {
                P::SubmitCommit => "submit",
                _ => "bug-result",
            };
            let mut args = vec![route, "--worktree", &w, "--launch", "launch-1"];
            if let Some((at, _)) = &picked {
                args.extend(["--commit", at.as_str()]);
            }
            let out = cm(&api.url, &scene.tokens, &args);
            let want = picked.map_or(head, |(_, full)| full);
            match sent(&api, 1, &out) {
                Some(body) => {
                    assert_eq!(body["revision"]["commit"], want.as_str());
                    Accept
                }
                None => Refuse,
            }
        }
        P::ClaimBase => {
            let here = sh(&scene.work, &["rev-parse", "HEAD"]);
            let local = scene.local_commit(&scene.work, "local");
            sh(&scene.work, &["checkout", "-q", "--detach", &here]);
            if shape == S::StaleBehind {
                scene.pushed_elsewhere();
            }
            scene.shape(&scene.work, shape, &local);
            let tip = scene.remote_main();
            let api = api(work_card(&tip));
            let out = claim(&scene, &api, &[]);
            let seen = api.requests();
            match out.status.success() {
                true => {
                    let body = seen.iter().find(|r| r.path.ends_with("/claims")).unwrap();
                    assert_eq!(body.json()["base"], tip.as_str());
                    assert_eq!(sh(&scene.work, &["rev-parse", "HEAD"]), tip);
                    let stored = format!("{tip}:cards/card-1.md");
                    let want = sh(&scene.origin(), &["cat-file", "blob", &stored]);
                    let disk = std::fs::read_to_string(scene.work.join("cards/card-1.md")).unwrap();
                    assert_eq!(disk.trim_end(), want, "the disk holds another tree");
                    Accept
                }
                false => {
                    assert!(seen.is_empty(), "a start was recorded before the fetch");
                    Refuse
                }
            }
        }
        P::DirectPush
            if matches!(
                shape,
                S::RegisterFailsOnce
                    | S::RegisterRefusedOnce
                    | S::RegisterRefusedThenMoved
                    | S::RegisterRefusedThenRewound
                    | S::RegisterRefusedThenMoreWork
                    | S::RegisterRefusedThenAmended
                    | S::PushReplyLost
                    | S::PushReplyLostThenFetchFails
                    | S::LostReplyThenMoved
                    | S::LostReplyThenRemoved
                    | S::PushLandsAfterTheCheck
                    | S::LateLandingThenRemoved
            ) =>
        {
            resumed(&scene, shape)
        }
        P::PullPatch => {
            let api = api(work_card(&scene.start));
            let out = claim(&scene, &api, &["--launch", "launch-1"]);
            assert!(out.status.success(), "{:?}", text(&out));
            let first = scene.local_commit(&scene.work, "card, first");
            scene.local_commit(&scene.work, "card, second");
            scene.shape(&scene.work, shape, &first);
            let bin = scene.root.join("bin");
            tool(&bin, "gh", GH);
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
            let mut env = vec![("PATH", path.as_str())];
            if shape == S::PagerInUse {
                env.extend([("GIT_PAGER_IN_USE", "1"), ("TERM", "xterm-256color")]);
            }
            let out = cm_env(
                &api.url,
                &scene.tokens,
                &env,
                &[
                    "submit",
                    "--worktree",
                    &w,
                    "--launch",
                    "launch-1",
                    "--summary",
                    "s",
                ],
            );
            if shape == S::WorkerRebasePaused {
                let pushed = sh(&scene.origin(), &["branch", "--list", "card/*"]);
                assert!(pushed.is_empty(), "the card's branch was pushed: {pushed}");
                assert!(Path::new(&scene.git_path(&scene.work, "rebase-merge")).exists());
            }
            match sent(&api, 1, &out) {
                Some(body) => {
                    let want = expected_patch(&scene.work, &scene.start);
                    assert_eq!(body["revision"]["patch"], want.as_str());
                    Accept
                }
                None => Refuse,
            }
        }
        P::DirectPush => {
            let api = api(work_card(&scene.start));
            let out = claim(&scene, &api, &["--launch", "launch-1", "--direct"]);
            assert!(out.status.success(), "{:?}", text(&out));
            let base = sh(&scene.work, &["rev-parse", "HEAD"]);
            let card = scene.local_commit(&scene.work, "the card's work");
            sh(&scene.work, &["checkout", "-q", "--detach", &base]);
            let local = scene.local_commit(&scene.work, "only here");
            sh(&scene.work, &["checkout", "-q", "--detach", &card]);
            if shape == S::StaleBehind {
                scene.pushed_elsewhere();
            }
            scene.shape(&scene.work, shape, &local);
            let submit = [
                "submit",
                "--worktree",
                &w,
                "--launch",
                "launch-1",
                "--summary",
                "s",
            ];
            if matches!(shape, S::PushFailsTwoAppends | S::PushFailsRevertPair) {
                if cm(&api.url, &scene.tokens, &submit).status.success() {
                    return Refuse;
                }
                match shape {
                    S::PushFailsTwoAppends => {
                        scene.elsewhere("journal.txt", Some("p1\np2\n"));
                    }
                    _ => {
                        scene.elsewhere("reverted.txt", None);
                    }
                }
            }
            if shape == S::WorkerRebasePaused {
                let (head, before) = (sh(&scene.work, &["rev-parse", "HEAD"]), scene.remote_main());
                for _ in 0..2 {
                    if cm(&api.url, &scene.tokens, &submit).status.success() {
                        return Accept;
                    }
                    assert_eq!(sh(&scene.work, &["rev-parse", "HEAD"]), head);
                    assert!(Path::new(&scene.git_path(&scene.work, "rebase-merge")).exists());
                    assert_eq!(scene.remote_main(), before);
                }
                return Refuse;
            }
            let before = scene.remote_main();
            let parent = before.clone();
            let out = cm(&api.url, &scene.tokens, &submit);
            match sent(&api, 1, &out) {
                Some(body) => {
                    let after = scene.remote_main();
                    assert_eq!(body["revision"]["commit"], after.as_str());
                    if sh(&scene.origin(), &["rev-parse", &format!("{after}^")]) != parent {
                        return Refuse;
                    }
                    if shape == S::FollowTags {
                        let tags = sh(&scene.origin(), &["tag", "--list"]);
                        assert!(tags.is_empty(), "the push sent the tags {tags}");
                    }
                    Accept
                }
                None => {
                    assert_eq!(scene.remote_main(), before);
                    if shape == S::SplitPush {
                        let elsewhere = scene.root.join("elsewhere.git");
                        let main = sh(&elsewhere, &["rev-parse", "refs/heads/main"]);
                        assert_eq!(main, before, "the push URL's main took the commit");
                    }
                    Refuse
                }
            }
        }
        P::Bare => {
            let api = api(json!({}));
            let mut results = Vec::new();
            // Two claims, since a claim reports once.
            for (route, claim) in [("submit", "claim-1"), ("bug-result", "claim-2")] {
                let before = api.requests().len();
                let out = cm(
                    &api.url,
                    &scene.tokens,
                    &[
                        "--epoch", "demo", route, "--lane", "lane-a", "--claim", claim, "--commit",
                        UNKNOWN,
                    ],
                );
                results.push(sent(&api, before, &out).map(|b| b["revision"]["commit"].clone()));
            }
            match results.iter().all(|r| r.as_ref() == Some(&json!(UNKNOWN))) {
                true => Accept,
                false => Refuse,
            }
        }
    }
}

/// A `git` stand-in for `cm` alone: `script` runs first, with `$real` the real Git and
/// `$mark` a folder for its marks, then the real Git runs.
fn git_tool(scene: &Scene, script: &str) -> PathBuf {
    let bin = scene.root.join("git-bin");
    let real = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
    let mark = scene.root.join("marks");
    std::fs::create_dir_all(&mark).unwrap();
    let body = format!(
        "real='{real}'\nmark='{}'\n{script}\nexec \"$real\" \"$@\"",
        mark.display()
    );
    tool(&bin, "git", &body);
    bin
}

/// The command a refusal printed as its last line, run through a shell to show it as the
/// words a shell passes on.
fn printed(out: &Output) -> Option<Vec<String>> {
    let said = text(out).1;
    let line = said.trim_end().lines().last()?;
    let rest = line.strip_prefix("cm ")?;
    let words = std::process::Command::new("sh")
        .args(["-c", &format!("printf '%s\\0' {rest}")])
        .output()
        .unwrap();
    Some(
        String::from_utf8(words.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect(),
    )
}

/// Case tables 6 and 7: a direct submit adopting a file, which stops after its push or
/// loses the push's reply. After the first run the shape does what it names; each later
/// run is the command the last refusal printed, or, when it printed none, a plain submit
/// after the first run and the same command again after that. Accept: the report names the commit
/// main holds, with the adopted file's pin, and main gained the card's commits once.
fn resumed(scene: &Scene, shape: Shape) -> Want {
    let w = scene.work.to_str().unwrap().to_owned();
    let first = match shape {
        S::RegisterFailsOnce => Some((503, problem("store", "the store failed"))),
        S::PushReplyLost
        | S::PushReplyLostThenFetchFails
        | S::LostReplyThenMoved
        | S::LostReplyThenRemoved
        | S::PushLandsAfterTheCheck
        | S::LateLandingThenRemoved => None,
        _ => Some((401, problem("token_expired", "the token has expired"))),
    };
    let api = api_failing(work_card(&scene.start), first, false);
    let out = claim(scene, &api, &["--launch", "launch-1", "--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let lost = matches!(
        shape,
        S::PushReplyLostThenFetchFails | S::LostReplyThenMoved | S::LostReplyThenRemoved
    );
    if lost || shape == S::LateLandingThenRemoved {
        scene.pushed_elsewhere();
    }
    let before = scene.remote_main();
    std::fs::create_dir_all(scene.work.join("rules")).unwrap();
    std::fs::write(scene.work.join("rules/r.md"), "a rule\n").unwrap();
    sh(&scene.work, &["add", "--all"]);
    sh(&scene.work, &["commit", "-q", "-m", "the card's work"]);
    let bin = match shape {
        S::PushReplyLost => git_tool(
            scene,
            r#"case " $* " in *" push "*) [ -e "$mark/lost" ] || { "$real" "$@"; touch "$mark/lost"; exit 128; } ;; esac"#,
        ),
        _ if lost => git_tool(
            scene,
            r#"case " $* " in
*" push "*) [ -e "$mark/lost" ] || { "$real" "$@"; touch "$mark/lost"; exit 128; } ;;
*" fetch "*) [ -e "$mark/lost" ] && [ ! -e "$mark/failed" ] && { touch "$mark/failed"; echo 'fatal: the connection went away' >&2; exit 128; } ;;
esac"#,
        ),
        S::PushLandsAfterTheCheck => git_tool(
            scene,
            r#"case " $* " in
*" push "*) [ -e "$mark/held" ] || { printf '%s\n' "$@" > "$mark/held"; echo 'fatal: the remote end hung up unexpectedly' >&2; exit 128; } ;;
*" merge-base --is-ancestor "*) [ -e "$mark/held" ] && [ ! -e "$mark/landed" ] && { "$real" $(cat "$mark/held") >/dev/null 2>&1; touch "$mark/landed"; } ;;
esac"#,
        ),
        S::LateLandingThenRemoved => git_tool(
            scene,
            r#"case " $* " in
*" push "*) [ -e "$mark/held" ] || { printf '%s\n' "$@" > "$mark/held"; echo 'fatal: the remote end hung up unexpectedly' >&2; exit 128; } ;;
*" merge-base --is-ancestor "*) [ -e "$mark/held" ] && [ ! -e "$mark/landed" ] && { "$real" $(cat "$mark/held") >/dev/null 2>&1; touch "$mark/landed"; } ;;
*" fetch "*) [ -e "$mark/held" ] && { echo x >> "$mark/fetches"; [ "$(wc -l < "$mark/fetches")" -eq 2 ] && { echo 'fatal: the connection went away' >&2; exit 128; }; } ;;
esac"#,
        ),
        _ => scene.root.join("no-bin"),
    };
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let run = |args: &[String]| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cm_env(&api.url, &scene.tokens, &[("PATH", path.as_str())], &args)
    };
    let plain = |adopt: bool| {
        let mut args: Vec<String> = ["submit", "--worktree", &w, "--launch", "launch-1"]
            .iter()
            .map(|a| (*a).to_owned())
            .collect();
        args.extend(["--summary".to_owned(), "s".to_owned()]);
        if adopt {
            args.extend(["--adopt".to_owned(), "rule/r=rules/r.md".to_owned()]);
        }
        args
    };
    let (mut cards, mut adopted, mut parent) = (1, true, before.clone());
    let mut last = plain(true);
    let mut out = run(&last);
    for round in 0..3 {
        if out.status.success() {
            break;
        }
        let said = printed(&out);
        let next = match (round, shape) {
            (0, S::RegisterRefusedThenMoved) => {
                scene.pushed_elsewhere();
                said
            }
            (0, S::RegisterRefusedThenRewound) => {
                sh(&scene.origin(), &["update-ref", "refs/heads/main", &before]);
                said
            }
            (0, S::RegisterRefusedThenMoreWork) => {
                std::fs::write(scene.work.join("rules/more.md"), "more\n").unwrap();
                sh(&scene.work, &["add", "--all"]);
                sh(&scene.work, &["commit", "-q", "-m", "more work"]);
                cards = 2;
                Some(plain(true))
            }
            (0, S::LostReplyThenMoved) => {
                scene.pushed_elsewhere();
                Some(plain(true))
            }
            (0, S::LateLandingThenRemoved) => {
                let marks = scene.root.join("marks");
                if !marks.join("landed").exists() {
                    let held = std::fs::read_to_string(marks.join("held")).unwrap();
                    let args: Vec<&str> = held.lines().collect();
                    let _ = std::process::Command::new("git").args(&args).output();
                    std::fs::write(marks.join("landed"), "").unwrap();
                }
                parent = scene.elsewhere("rules/r.md", None);
                std::fs::write(scene.work.join("more.txt"), "more\n").unwrap();
                sh(&scene.work, &["add", "--all"]);
                sh(&scene.work, &["commit", "-q", "-m", "more work, unrelated"]);
                adopted = false;
                Some(plain(false))
            }
            (0, S::RegisterRefusedThenAmended) => {
                sh(&scene.work, &["commit", "-q", "--amend", "-m", "amended"]);
                Some(plain(true))
            }
            (0, S::LostReplyThenRemoved) => {
                parent = scene.elsewhere("rules/r.md", None);
                std::fs::write(scene.work.join("more.txt"), "more\n").unwrap();
                sh(&scene.work, &["add", "--all"]);
                sh(&scene.work, &["commit", "-q", "-m", "more work, unrelated"]);
                adopted = false;
                Some(plain(false))
            }
            (0, _) => Some(said.unwrap_or_else(|| plain(true))),
            (_, _) => said.or(Some(last)),
        };
        let Some(next) = next else {
            break;
        };
        out = run(&next);
        last = next;
    }
    if !out.status.success() {
        if shape == S::RegisterRefusedThenRewound {
            assert_eq!(scene.remote_main(), before, "main was pushed to again");
        }
        return Refuse;
    }
    let body = api.requests().last().unwrap().json();
    let commit = body["revision"]["commit"].as_str().unwrap().to_owned();
    let tip = scene.remote_main();
    let landed = std::process::Command::new("git")
        .current_dir(scene.origin())
        .args(["merge-base", "--is-ancestor", &commit, &tip])
        .status()
        .unwrap()
        .success();
    if !adopted {
        let file = sh(&scene.origin(), &["ls-tree", &commit, "rules/r.md"]);
        let above = sh(&scene.origin(), &["rev-parse", &format!("{commit}~1")]);
        return match landed && file.is_empty() && above == parent && body["adopts"] == json!([]) {
            true => Accept,
            false => Refuse,
        };
    }
    let below = format!("{commit}~{cards}");
    let once = landed && sh(&scene.origin(), &["rev-parse", &below]) == parent;
    let pinned =
        body["adopts"][0]["reference"].as_str() == Some(format!("cmrn::rule/r@{commit}").as_str());
    let newest =
        cards == 1 || !sh(&scene.origin(), &["ls-tree", &commit, "rules/more.md"]).is_empty();
    match once && pinned && newest {
        true => Accept,
        false => Refuse,
    }
}

/// As `cm`, with `env` added to its environment.
fn cm_env(url: &str, tokens: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .envs(env.iter().copied())
        .args(args)
        .output()
        .unwrap()
}

/// A pull request stand-in: none open, one opened, and that one's head is the worktree's.
const GH: &str = r#"case "$1 $2" in
"pr list") echo '[]' ;;
"pr create") echo https://forge.example.invalid/o/r/pull/1 ;;
"pr view") printf '{"url":"%s","headRefOid":"%s","isCrossRepository":false,"state":"OPEN"}\n' "$3" "$(git rev-parse HEAD)" ;;
*) exit 1 ;;
esac"#;

/// The pinned plumbing diff from the merge base to `HEAD`, through `git patch-id
/// --verbatim`, by the shell, of the stored objects: no replacement, no `textconv`, no
/// display setting.
fn expected_patch(work: &Path, base: &str) -> String {
    let out = std::process::Command::new("sh")
        .current_dir(work)
        .arg("-c")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env_remove("GIT_PAGER_IN_USE")
        .arg(format!(
            "git -c core.quotePath=false diff-tree -p -U0 --no-color --full-index \
             --ignore-submodules=none --diff-algorithm=myers --indent-heuristic --no-textconv \
             --no-ext-diff $(git merge-base {base} HEAD) HEAD | git patch-id --verbatim"
        ))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn a_commit_is_published_only_when_the_remote_main_holds_it_by_id() {
    let wrong: Vec<String> = std::thread::scope(|s| {
        let runs: Vec<_> = ROWS
            .iter()
            .map(|&(place, shape, g, want)| {
                s.spawn(move || {
                    let got = observe(place, shape, g);
                    (got != want)
                        .then(|| format!("{place:?} {shape:?} {g:?}: {got:?}, not {want:?}"))
                })
            })
            .collect();
        runs.into_iter()
            .zip(ROWS)
            .filter_map(|(h, row)| match h.join() {
                Ok(wrong) => wrong,
                Err(_) => Some(format!("{row:?}: panicked")),
            })
            .collect()
    });
    assert!(
        wrong.is_empty(),
        "{} of {} cells:\n{}",
        wrong.len(),
        ROWS.len(),
        wrong.join("\n")
    );
}

/// Case table 23, W16 (R22c-1), W7, W9 and W21 (design P): the service takes a direct submit's
/// report, its reply is lost, and the call sent again is refused for its token. The command
/// printed then (W16), the one a plain submit prints (W7), the one a plain submit prints from
/// the card's commit before its rebase, which main holds every change of (W9), and a hand
/// `--commit` run again (W21) each send that exact report again, and the service answers it
/// with the first receipt, though the claim has closed and no registration is taken under it.
#[test]
fn a_report_whose_reply_was_lost_is_finished_by_sending_it_again() {
    for row in ["W16", "W7", "W9", "W21"] {
        let scene = Scene::new(true);
        let api = api_failing(work_card(&scene.start), None, true);
        let out = claim(&scene, &api, &["--launch", "launch-1", "--direct"]);
        assert!(out.status.success(), "{row}: {:?}", text(&out));
        if row == "W9" {
            scene.pushed_elsewhere();
        }
        std::fs::create_dir_all(scene.work.join("rules")).unwrap();
        std::fs::write(scene.work.join("rules/r.md"), "a rule\n").unwrap();
        sh(&scene.work, &["add", "--all"]);
        sh(&scene.work, &["commit", "-q", "-m", "the card's work"]);
        let card = sh(&scene.work, &["rev-parse", "HEAD"]);
        let w = scene.work.to_str().unwrap();
        let adopting = ["submit", "--worktree", w, "--launch", "launch-1"];
        let adopting = [&adopting[..], &["--adopt", "rule/r=rules/r.md"]].concat();
        let plain = [&adopting[..], &["--summary", "s"]].concat();
        let hand = [&adopting[..], &["--commit", &card]].concat();
        let run = |args: &[&str]| cm(&api.url, &scene.tokens, args);
        let first = match row {
            "W21" => {
                sh(
                    &scene.work,
                    &["push", "-q", "origin", "HEAD:refs/heads/main"],
                );
                run(&hand)
            }
            _ => run(&plain),
        };
        assert!(!first.status.success(), "{row}: {:?}", text(&first));
        let lost = api.requests().last().unwrap().json();
        let next = match row {
            "W16" => printed(&first).unwrap(),
            "W21" => hand.iter().map(|a| (*a).to_owned()).collect(),
            _ => {
                if row == "W9" {
                    sh(&scene.work, &["checkout", "-q", "--detach", &card]);
                }
                let out = run(&plain);
                let said = match row {
                    "W9" => "nothing of the card's is left to push",
                    _ => "main already holds",
                };
                assert!(text(&out).1.contains(said), "{row}: {:?}", text(&out));
                printed(&out).unwrap()
            }
        };
        let next: Vec<&str> = next.iter().map(String::as_str).collect();
        let out = run(&next);
        assert!(out.status.success(), "{row}: {:?}", text(&out));
        let seen = api.requests();
        let last = seen.last().unwrap();
        assert!(last.path.ends_with("/result"), "{row}: {}", last.path);
        assert_eq!(last.json(), lost, "{row}");
        assert!(lost["adopts"][0]["reference"].is_string(), "{row}");
    }
}
