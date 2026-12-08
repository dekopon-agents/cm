//! One table: whether a commit is published, at every place `cm` decides it. Each row is
//! a cell: a place, the state of the clone, the commit given, and the required answer.
//! Every row runs in throwaway repositories against a stand-in API.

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
}

impl Scene {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let work = repository(
            &root,
            &[
                (".gitignore", "/target/\n"),
                ("cards/card-1.md", "one\n"),
                ("epochs/demo.toml", LANES),
                ("recipes/frame.md", "{{card}}\n"),
            ],
        );
        let start = sh(&work, &["rev-parse", "HEAD"]);
        let tokens = root.join("tokens");
        for scope in ["plan", "admin", "run"] {
            token(&tokens, "demo", scope, None);
        }
        token(&tokens, "demo", "work", Some("lane-a"));
        Self {
            _dir: dir,
            root,
            work,
            tokens,
            start,
        }
    }

    fn origin(&self) -> PathBuf {
        self.root.join("origin.git")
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
        let other = self.root.join("other");
        if !other.exists() {
            sh(
                &self.root,
                &["clone", "-q", self.origin().to_str().unwrap(), "other"],
            );
            sh(&other, &["config", "user.email", "o@example.invalid"]);
            sh(&other, &["config", "user.name", "o"]);
        }
        sh(&other, &["pull", "-q", "--ff-only", "origin", "main"]);
        let n = std::fs::read_dir(&other).unwrap().count();
        std::fs::write(other.join(format!("elsewhere-{n}.txt")), "elsewhere\n").unwrap();
        sh(&other, &["add", "--all"]);
        sh(&other, &["commit", "-q", "-m", "pushed elsewhere"]);
        let id = sh(&other, &["rev-parse", "HEAD"]);
        sh(&other, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        id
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
        }
        local.to_owned()
    }
}

/// The stand-in: a claim answers as `claimed` gives, and every other route takes the call.
fn api(claimed: serde_json::Value) -> StandIn {
    StandIn::start(move |req, _| {
        let path = req.path.as_str();
        let answer = if path.ends_with("/starts") {
            json!({"lane": "lane-a", "launch": req.json()["launch"]})
        } else if path.ends_with("/claims") {
            claimed.clone()
        } else if path.starts_with("/v1/revisions/") {
            let name = path.trim_start_matches("/v1/revisions/");
            json!({"reference": format!("cmrn::{name}@x"), "hash": req.json()["hash"], "mark": "0123456789abcdef0123456789abcdef"})
        } else if path == "/v1/epochs/demo" {
            json!({"epoch": "demo", "lanes": ["lane-a"]})
        } else if path.contains("/cards/") {
            json!({"repeated": false, "receipt": {"kind": "created", "card": "card-1"}})
        } else {
            json!({"repeated": false, "receipt": {"kind": "submitted", "card": "card-1", "submission": 1}})
        };
        (200, answer.to_string())
    })
}

fn work_card(base: &str) -> serde_json::Value {
    json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "card-1",
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Do the work.\n",
        "pins": [{"reference": format!("cmrn::card/card-1@{base}"), "hash": "00"}]})
}

fn made_card() -> serde_json::Value {
    json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "bug-1",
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
        G::OnMain => Some((scene.start.clone(), scene.start.clone())),
        G::BranchOnly => Some((local.to_owned(), local.to_owned())),
        G::UnknownNotOnMain => Some((UNKNOWN.to_owned(), UNKNOWN.to_owned())),
        G::JustPushed => {
            let id = scene.pushed_elsewhere();
            Some((id[..12].to_owned(), id))
        }
        G::HeadOnMain | G::HeadLocal | G::HeadBehind | G::None => None,
    }
}

/// What the row's command sent, or that it sent nothing beyond `before` requests.
fn sent(api: &StandIn, before: usize, out: &Output) -> Option<serde_json::Value> {
    let seen = api.requests();
    match (out.status.success(), seen.len() > before) {
        (true, true) => Some(seen.last().unwrap().json()),
        (false, false) => None,
        (ok, more) => panic!("exit ok {ok} with a request sent {more}: {:?}", text(out)),
    }
}

/// Runs one row and says what was observed: `Accept` with the right commit, or `Refuse`.
fn observe(place: Place, shape: Shape, g: Given) -> Want {
    let scene = Scene::new();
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
                    let out = cm(
                        &api.url,
                        &scene.tokens,
                        &[
                            "--epoch",
                            "demo",
                            "card",
                            "create",
                            "--lane",
                            "lane-a",
                            "--file",
                            &format!("{w}/cards/card-1.md"),
                            "--at",
                            &at,
                        ],
                    );
                    return match sent(&api, 0, &out) {
                        Some(body) => {
                            assert_eq!(body["file"]["commit"], full.as_str());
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
            let local = scene.local_commit(&scene.work, "local");
            sh(&scene.work, &["checkout", "-q", "--detach", &scene.start]);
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
                    Accept
                }
                false => {
                    assert!(seen.is_empty(), "a start was recorded before the fetch");
                    Refuse
                }
            }
        }
        P::PullPatch => {
            let api = api(work_card(&scene.start));
            let out = claim(&scene, &api, &["--launch", "launch-1"]);
            assert!(out.status.success(), "{:?}", text(&out));
            let first = scene.local_commit(&scene.work, "card, first");
            scene.local_commit(&scene.work, "card, second");
            scene.shape(&scene.work, shape, &first);
            let bin = scene.root.join("bin");
            tool(&bin, "gh", "echo https://forge.example.invalid/o/r/pull/1");
            let out = cm_with_path(
                &api.url,
                &scene.tokens,
                &bin,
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
            let card = scene.local_commit(&scene.work, "the card's work");
            sh(&scene.work, &["checkout", "-q", "--detach", &scene.start]);
            let local = scene.local_commit(&scene.work, "only here");
            sh(&scene.work, &["checkout", "-q", "--detach", &card]);
            if shape == S::StaleBehind {
                scene.pushed_elsewhere();
            }
            scene.shape(&scene.work, shape, &local);
            let before = scene.remote_main();
            let out = cm(
                &api.url,
                &scene.tokens,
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
            match sent(&api, 1, &out) {
                Some(body) => {
                    let after = scene.remote_main();
                    assert_eq!(body["revision"]["commit"], after.as_str());
                    assert_eq!(
                        sh(&scene.origin(), &["rev-parse", &format!("{after}^")]),
                        before,
                        "main gained more than the card's commit"
                    );
                    Accept
                }
                None => {
                    assert_eq!(scene.remote_main(), before);
                    Refuse
                }
            }
        }
        P::Bare => {
            let api = api(json!({}));
            let mut results = Vec::new();
            for route in ["submit", "bug-result"] {
                let before = api.requests().len();
                let out = cm(
                    &api.url,
                    &scene.tokens,
                    &[
                        "--epoch", "demo", route, "--lane", "lane-a", "--claim", "claim-1",
                        "--commit", UNKNOWN,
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

/// `git diff -U0 <base>...HEAD | git patch-id --verbatim`, by the shell.
fn expected_patch(work: &Path, base: &str) -> String {
    let out = std::process::Command::new("sh")
        .current_dir(work)
        .arg("-c")
        .arg(format!(
            "git diff -U0 {base}...HEAD | git patch-id --verbatim"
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
