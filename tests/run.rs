//! `cm run --once` against a stand-in API, and its ship script against a stand-in `gh` first on
//! `PATH` that answers exactly the calls a JSON file lists, in order, and refuses any other,
//! `gh pr merge` among them. The checkout is a real clone whose `origin` is a bare repository
//! named `o/r`, holding the reviewed head `R` at `refs/pull/7/head` and its squash merge on main.

#![allow(clippy::disallowed_methods)]

#[path = "run/check.rs"]
mod check;
mod common;
#[path = "run/landing.rs"]
mod landing_tests;
#[path = "run/observe.rs"]
mod observe;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, LazyLock, Mutex};

use common::*;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message;
use serde_json::{Value, json};

/// The stand-in `gh`. A GraphQL document is named by its operation and the fields its input
/// sets, so a call reads as `api graphql -f query=Enqueue(pullRequestId,expectedHeadOid) -f
/// id=PR_7 ...` and an enqueue that drops `expectedHeadOid` is a call no rule names. Each
/// call's answers are given in turn, the last again. A rule ending in `*` names every call that
/// starts with what comes before it. An answer's `sh` runs before it is given. Every call goes to `log`, and one no rule names to
/// `refused` as well.
const GH: &str = r#"#!/usr/bin/env python3
import json, os, re, subprocess, sys
d = os.environ["GH_STANDIN"]
def named(a):
    m = re.match(r"query=\s*(?:query|mutation)\s+(\w+)", a, re.S)
    if not m:
        return a
    i = re.search(r"input:\s*\{([^}]*)\}", a)
    fields = "(" + ",".join(re.findall(r"(\w+)\s*:", i.group(1))) + ")" if i else ""
    return "query=" + m.group(1) + fields
key = " ".join(named(a) for a in sys.argv[1:])
open(os.path.join(d, "log"), "a").write(key + "\n")
for i, rule in enumerate(json.load(open(os.path.join(d, "calls.json")))):
    if rule["call"] == key or (rule["call"].endswith("*") and key.startswith(rule["call"][:-1])):
        seen = os.path.join(d, "n%d" % i)
        n = int(open(seen).read()) if os.path.exists(seen) else 0
        open(seen, "w").write(str(n + 1))
        a = rule["answers"][min(n, len(rule["answers"]) - 1)]
        if a.get("out", "").startswith("HTTP/2.0 304 "):
            open(os.path.join(d, "unchanged"), "a").write(key + "\n")
        if "sh" in a:
            subprocess.run(["sh", "-ec", a["sh"]], check=True)
        if "enqueuer" in a.get("out", ""):
            assert "enqueuer{__typenamelogin}" in "".join(sys.argv[4].split())
        if "requiredStatusCheckContexts" in a.get("out", ""):
            query = "".join(sys.argv[4].split())
            assert "baseRef{branchProtectionRule{requiredStatusCheckContexts}refUpdateRule{requiredStatusCheckContexts}}" in query
        if "beforeCommit" in a.get("out", ""):
            query = "".join(sys.argv[4].split())
            assert "beforeCommit{statusCheckRollup{contexts(first:100,after:$cursor)" in query
            assert "pageInfo{hasNextPageendCursor}nodes{__typename" in query
            assert "...onCheckRun{nameconclusiondetailsUrlisRequired(pullRequestNumber:$number)}" in query
            assert "...onStatusContext{contextstatetargetUrlisRequired(pullRequestNumber:$number)}" in query
        sys.stdout.write(a.get("out", ""))
        sys.stderr.write(a.get("err", ""))
        sys.exit(a.get("code", 0))
open(os.path.join(d, "refused"), "a").write(key + "\n")
sys.stderr.write("stand-in gh: no such call: " + key + "\n")
sys.exit(1)
"#;

const READ: &str = "api graphql -f query=Pull -f owner=o -f name=r -F number=7";
const RULES: &str = "api repos/o/r/rules/branches/main --paginate --slurp";
const CHECKS: &str = "pr checks 7 -R o/r --required --json name,state,bucket,link";
const DEQUEUE: &str = "api graphql -f query=Dequeue(id) -f id=PR_7";
const RERUN: &str = "run rerun 123 -R o/r --failed";
/// The read of run 123's own status, which every job of it decides, required or not.
const RUN: &str = "run view 123 -R o/r --json status,attempt";
const FAILED_STEPS: &str = "run view 123 -R o/r --log-failed";
const JOBS: &str = "api repos/o/r/actions/runs/123/jobs --paginate --slurp";
const CARD: &str = "card-1~ship~1";
const QUEUE: &str = "github-merge-queue";

fn enqueue(r: &str) -> String {
    format!("api graphql -f query=Enqueue(pullRequestId,expectedHeadOid) -f id=PR_7 -f head={r}")
}

fn status(r: &str) -> String {
    format!(
        "api -X POST repos/o/r/statuses/{r} -f state=success -f context=cm/ship -f description=The accepted head, put in the merge queue"
    )
}

/// The notes the script writes before and after its enqueue.
fn arming(r: &str, after: &str) -> String {
    format!("arming the merge queue for {r} after removal {after}")
}

fn armed(r: &str, entry: &str) -> String {
    format!("armed the merge queue for {r}, entry {entry}")
}

/// One answer of the stand-in `gh`.
fn ok(out: Value) -> Value {
    json!({"out": out.to_string()})
}

fn refused(code: i32, err: &str) -> Value {
    json!({"code": code, "err": err})
}

/// The pull request as `READ` answers it: open at `head`, mergeable, no entry, no merge.
fn pr(head: &str) -> Value {
    json!({"data": {"viewer": {"login": "shipper"}, "repository": {"pullRequest": {
        "id": "PR_7", "state": "OPEN", "mergeable": "MERGEABLE", "baseRefName": "main",
        "headRefOid": head, "isMergeQueueEnabled": true, "mergeCommit": null,
        "mergeQueueEntry": null, "timelineItems": {"nodes": []}}}}})
}

fn set(mut pull: Value, key: &str, value: Value) -> Value {
    pull["data"]["repository"]["pullRequest"][key] = value;
    pull
}

fn entry(id: &str, by: &str, head: &str) -> Value {
    json!({"id": id, "state": "QUEUED", "headCommit": {"oid": head}, "enqueuer": {"login": by}})
}

fn queued(head: &str, id: &str) -> Value {
    set(pr(head), "mergeQueueEntry", entry(id, "shipper", head))
}

fn queued_by(head: &str, viewer: &str, kind: Option<&str>, login: &str) -> Value {
    let mut pull = pr(head);
    pull["data"]["viewer"]["login"] = json!(viewer);
    let mut queued = entry("E1", login, head);
    if let Some(kind) = kind {
        queued["enqueuer"]["__typename"] = json!(kind);
    }
    set(pull, "mergeQueueEntry", queued)
}

fn queued_by_app(head: &str) -> Value {
    queued_by(head, "shipper[bot]", Some("Bot"), "shipper")
}

fn merged(head: &str, merge: &str) -> Value {
    let pull = set(pr(head), "state", json!("MERGED"));
    set(pull, "mergeCommit", json!({"oid": merge}))
}

/// The pull request open with no entry, its newest removal `id` in the forge's words.
fn removed(head: &str, id: &str, reason: Option<&str>, actor: &str) -> Value {
    let removal = json!({"id": id, "reason": reason, "actor": {"login": actor},
        "createdAt": "2099-01-01T00:00:00Z"});
    set(pr(head), "timelineItems", json!({"nodes": [removal]}))
}

fn group_check(name: &str, conclusion: &str, required: bool) -> Value {
    json!({"__typename": "CheckRun", "name": name, "conclusion": conclusion, "isRequired": required})
}

/// A required check that failed on the queue's merge, as job `job` of run 123.
fn group_failure(name: &str, job: u32) -> Value {
    let mut check = group_check(name, "FAILURE", true);
    check["detailsUrl"] = json!(first_run(job));
    check
}

/// The queue's drop because the required check `name` failed as job `job` of run 123.
fn broke(head: &str, id: &str, name: &str, job: u32) -> Value {
    group(head, id, QUEUE, json!([group_failure(name, job)]))
}

/// What ran on the queue's merge, distinct from the checks on the reviewed head.
fn group(head: &str, id: &str, actor: &str, checks: Value) -> Value {
    let mut pull = removed(head, id, Some("failed_checks"), actor);
    let removal = &mut pull["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"][0];
    removal["beforeCommit"] = json!({"statusCheckRollup": {"contexts": {
        "nodes": checks, "pageInfo": {"hasNextPage": false, "endCursor": null}
    }}});
    pull
}

fn dropped(head: &str, id: &str) -> Value {
    group(
        head,
        id,
        QUEUE,
        json!([group_check("test", "TIMED_OUT", true)]),
    )
}

/// The queue's drop with no checks shown, which gives no reason to enqueue again.
fn unexplained(head: &str, id: &str) -> Value {
    removed(head, id, Some("failed_checks"), QUEUE)
}

/// The note that buys `r` one more entry after removal `id`, a drop because of `checks`.
fn again(r: &str, id: &str, checks: &str) -> String {
    format!(
        "one more entry for {r} after removal {id}: failed_checks, by github-merge-queue; {checks}"
    )
}

/// One required check, `test`, as job `job` of run 123.
fn check(state: &str, bucket: &str, job: u32) -> Value {
    named_check("test", state, bucket, job)
}

fn named_check(name: &str, state: &str, bucket: &str, job: u32) -> Value {
    ok(json!([{"name": name, "state": state, "bucket": bucket,
        "link": format!("https://forge.example.invalid/o/r/actions/runs/123/job/{job}")}]))
}

/// A required status `name` that failed with no Actions job behind it.
fn status_failed(name: &str) -> Value {
    ok(json!([{"name": name, "state": "FAILURE", "bucket": "fail",
        "link": "https://ci.example.invalid/o/r/builds/9"}]))
}

/// The address of job `job` of run 123, as a check's link gives it.
fn first_run(job: u32) -> String {
    format!("https://forge.example.invalid/o/r/actions/runs/123/job/{job}")
}

/// The retry note for `r` that re-runs run 123's `jobs`, naming each check it re-runs.
fn retry(r: &str, jobs: &str, told: &[String]) -> String {
    format!(
        "retry used for {r}: rerun of runs 123, jobs {jobs}; {}",
        told.join("; ")
    )
}

/// How a retry note names a check: its state, the jobs that did not pass, its first run.
fn told(check: &str, state: &str, jobs: &str, job: u32) -> String {
    format!("{check}: {state} in {jobs}, first run {}", first_run(job))
}

fn passed() -> Value {
    check("SUCCESS", "pass", 9)
}

fn timed_out(job: u32) -> Value {
    check("TIMED_OUT", "fail", job)
}

fn run_is(status: &str) -> Value {
    attempt(status, 1)
}

fn attempt(status: &str, attempt: u64) -> Value {
    ok(json!({"status": status, "attempt": attempt}))
}

fn entered(id: &str) -> Value {
    ok(json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {"id": id}}}}))
}

/// A checkout of `o/r` holding the reviewed head `r` at `refs/pull/7/head`, its squash merge
/// `merge` on main, and `other`, a later commit on main whose tree is not `r` put on its parent.
struct World {
    dir: tempfile::TempDir,
    checkout: PathBuf,
    r: String,
    merge: String,
    other: String,
    /// `r` squashed onto a commit that is not on main, on the branch `side`.
    side: String,
}

/// Git makes the world once, and each test has its own copy.
fn world() -> World {
    static MADE: LazyLock<(Snapshot, [String; 4])> = LazyLock::new(|| {
        let mut commits = None;
        let made = Snapshot::of(|dir| commits = Some(make_world(dir)));
        (made, commits.unwrap())
    });
    let (made, commits) = &*MADE;
    let dir = tempfile::tempdir().unwrap();
    made.write(dir.path());
    let [r, merge, other, side] = commits.clone();
    World {
        checkout: dir.path().join("checkout"),
        dir,
        r,
        merge,
        other,
        side,
    }
}

/// The world's origin and `checkout` in `dir`, and its commits `r`, `merge`, `other` and `side`.
fn make_world(dir: &Path) -> [String; 4] {
    let forge = dir.join("forge/o");
    std::fs::create_dir_all(&forge).unwrap();
    sh(&forge, &["init", "-q", "--bare", "-b", "main", "r.git"]);
    let origin = forge.join("r.git");
    let checkout = dir.join("builder");
    std::fs::create_dir_all(&checkout).unwrap();
    sh(&checkout, &["init", "-q", "-b", "main"]);
    sh(&checkout, &["config", "user.email", "t@example.invalid"]);
    sh(&checkout, &["config", "user.name", "t"]);
    sh(
        &checkout,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    commit(&checkout, &[("a.txt", "a\n"), ("b.txt", "b\n")], "start");
    sh(&checkout, &["checkout", "-q", "-b", "card"]);
    std::fs::write(checkout.join("a.txt"), "a, reviewed\n").unwrap();
    sh(&checkout, &["commit", "-q", "-am", "the card"]);
    let r = sh(&checkout, &["rev-parse", "HEAD"]);
    sh(
        &checkout,
        &["push", "-q", "origin", &format!("{r}:refs/pull/7/head")],
    );
    sh(&checkout, &["checkout", "-q", "main"]);
    std::fs::write(checkout.join("b.txt"), "b, moved on main\n").unwrap();
    sh(&checkout, &["commit", "-q", "-am", "main moves"]);
    sh(&checkout, &["merge", "-q", "--squash", "card"]);
    sh(&checkout, &["commit", "-q", "-m", "the card, squashed"]);
    let merge = sh(&checkout, &["rev-parse", "HEAD"]);
    std::fs::write(checkout.join("c.txt"), "not reviewed\n").unwrap();
    sh(&checkout, &["add", "c.txt"]);
    sh(&checkout, &["commit", "-q", "-m", "more than the card"]);
    let other = sh(&checkout, &["rev-parse", "HEAD"]);
    sh(&checkout, &["push", "-q", "origin", "main"]);
    sh(&checkout, &["checkout", "-q", "-b", "side", "HEAD~3"]);
    std::fs::write(checkout.join("b.txt"), "b, on a side branch\n").unwrap();
    sh(&checkout, &["commit", "-q", "-am", "a side branch"]);
    sh(&checkout, &["merge", "-q", "--squash", "card"]);
    sh(
        &checkout,
        &["commit", "-q", "-m", "the card, squashed off main"],
    );
    let side = sh(&checkout, &["rev-parse", "HEAD"]);
    sh(&checkout, &["push", "-q", "origin", "side"]);
    let builder = checkout;
    let checkout = dir.join("checkout");
    sh(
        dir,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            checkout.to_str().unwrap(),
        ],
    );
    std::fs::remove_dir_all(builder).unwrap();
    [r, merge, other, side]
}

impl World {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Writes the stand-in `gh` and the calls it answers.
    fn gh(&self, calls: &[(&str, Vec<Value>)]) {
        let mut rules: Vec<Value> = calls
            .iter()
            .map(|(call, answers)| json!({"call": call, "answers": answers}))
            .collect();
        if !calls.iter().any(|(call, _)| *call == RULES) {
            rules.push(json!({"call": RULES, "answers": [ok(json!([[]]))]}));
        }
        if !calls.iter().any(|(call, _)| *call == FAILED_STEPS) {
            rules.push(json!({"call": FAILED_STEPS, "answers": [{"out": ""}]}));
        }
        std::fs::create_dir_all(self.path("gh")).unwrap();
        std::fs::write(
            self.path("gh/calls.json"),
            serde_json::to_string(&rules).unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(self.path("bin")).unwrap();
        executable(&self.path("bin/gh"), GH);
    }

    fn log(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.path(&format!("gh/{name}")))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn count(&self, call: &str) -> usize {
        self.log("log").iter().filter(|l| *l == call).count()
    }
}

enum Restart {
    DuringRead,
    AfterRead,
    DuringMark,
    AfterSet,
    Done,
}

/// What the stand-in API knows: the demand it gives, the notes on the ship card, how old the
/// newest copy is, and the events; and what was written to it, kept as the service keeps it.
struct Api {
    demand: Value,
    notes: Vec<String>,
    copy_age: Option<u64>,
    events: Vec<Value>,
    histories: Vec<(String, Value)>,
    claim: Value,
    /// Another worker claimed the card after the demand read.
    claim_taken: bool,
    /// Every note is answered 503.
    notes_fail: bool,
    landing_failure: Option<Reply<String>>,
    restart: Option<Restart>,
    /// A stall on this card is refused: it is not claimable.
    unstallable: Option<String>,
    /// Every fault is refused with this code.
    unfaultable: Option<&'static str>,
    /// The read token's file, the bearer it held and the token it is renewed to after the first
    /// card read: the old bearer is refused from then on.
    renewal: Option<(PathBuf, String, String)>,
    /// A bare origin and a commit its main is moved to when the first landing note arrives.
    moves: Option<(PathBuf, String)>,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn lane(name: &str, claimable: &[&str], left: Option<u32>, pending: u32, unclaimed: u32) -> Value {
    let mut lane = json!({"lane": name, "claimable": claimable, "starts_pending": pending,
        "starts_unclaimed": unclaimed});
    if let Some(left) = left {
        lane["capacity_left"] = json!(left);
    }
    lane
}

fn view(card: &str, lane: &str, role: Value, notes: &[String], at: u64) -> Value {
    let notes: Vec<Value> = notes
        .iter()
        .map(|n| json!({"generation": 1, "note": n}))
        .collect();
    let mut result = json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": 0, "generation": 1, "notes": notes, "role": role,
        "seat": {"band": "gate", "position": 1}, "standing": {"kind": "planned"},
        "submissions": 0},
        "history": [{"seq": 1, "at": at, "actor": "t", "verb": "create"}],
        "line": {"card": card, "lane": lane, "stale": [], "state": "planned", "waits_on": []},
        "lineage": "l-1"});
    if card == CARD {
        result["line"]["subject"] = json!("card-1");
    }
    result
}

fn ship_role() -> Value {
    json!({"kind": "after", "gate": "ship", "stage": 2, "submission": 1, "pin": 1, "moves": 0,
        "read": {"kind": "patch", "patch": "0".repeat(40)}})
}

fn work_role(relies: &[&str]) -> Value {
    let relies: Vec<Value> = relies
        .iter()
        .map(|c| json!({"reference": format!("cmrn:demo:card/{c}@{}", "1".repeat(40)), "hash": "00"}))
        .collect();
    json!({"kind": "work", "file": {"reference": "cmrn:demo:card/x@0", "hash": "00"},
        "pin": 1, "moves": 0, "commits": [], "relies_on": relies})
}

impl Api {
    fn ship(r: &str, notes: &[String]) -> Self {
        Api {
            demand: json!({"lanes": [lane("ship", &[CARD], Some(1), 0, 0)]}),
            notes: notes.to_vec(),
            copy_age: Some(0),
            // A write a minute back: an epoch at work, where no card is a stall.
            events: vec![write(1, 60, "create")],
            histories: Vec::new(),
            claim: json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": CARD,
                "card_kind": "ship", "generation": 1, "lease_until": 4_000_000_000u64, "pins": [],
                "target": {"repository": "o/r", "branch": "card/demo/card-1"},
                "judges": {"kind": "pull", "patch": "0".repeat(40), "head": r,
                    "pull": "https://forge.example.invalid/o/r/pull/7"}}),
            claim_taken: false,
            notes_fail: false,
            landing_failure: None,
            restart: None,
            unstallable: None,
            unfaultable: None,
            renewal: None,
            moves: None,
        }
    }

    fn plain(demand: Value) -> Self {
        let mut api = Api::ship(&"0".repeat(40), &[]);
        api.demand = demand;
        api
    }

    fn lineage(&self) -> &'static str {
        if matches!(self.restart, Some(Restart::Done)) {
            "l-2"
        } else {
            "l-1"
        }
    }

    fn answer(&mut self, req: &Request) -> (u16, String) {
        let written = |receipt: Value| {
            json!({"repeated": false, "receipt": receipt, "opened": []}).to_string()
        };
        let path = req.path.split('?').next().unwrap_or_default();
        match (req.method.as_str(), path) {
            ("GET", "/health") => {
                let mut health =
                    json!({"version": "0.1.0", "schema": 1, "open": [], "min_client": "0.20.0"});
                if let Some(age) = self.copy_age {
                    health["copy_age"] = json!(age);
                }
                (200, health.to_string())
            }
            ("POST", "/v1/copies") => {
                self.copy_age = Some(0);
                (200, json!({"copy": "copy-1", "at": now()}).to_string())
            }
            ("GET", "/v1/epochs/demo/demand") => (200, self.demand.to_string()),
            ("GET", "/v1/epochs/demo/events") => (
                200,
                json!({"lineage": "l-1", "page": "all", "entries": self.events}).to_string(),
            ),
            ("GET", p) if p.starts_with("/v1/epochs/demo/cards/") => {
                let card = p.trim_start_matches("/v1/epochs/demo/cards/");
                if let Some((file, old, new)) = &self.renewal
                    && req.header("authorization") == Some(old)
                {
                    if std::fs::read_to_string(file).unwrap() == *new {
                        return (401, problem("token_expired", "the token has expired"));
                    }
                    std::fs::write(file, new).unwrap();
                }
                match self.histories.iter().find(|(c, _)| c == card) {
                    Some((_, Value::Null)) => (404, problem("no_such_card", "no such card")),
                    Some((_, v)) => (200, v.to_string()),
                    None => {
                        let mut gate = view(card, "ship", ship_role(), &self.notes, now());
                        gate["lineage"] = json!(self.lineage());
                        if card == CARD {
                            match self.restart {
                                Some(Restart::DuringRead) => {
                                    self.restart = Some(Restart::Done);
                                    return (502, "bad gateway".into());
                                }
                                Some(Restart::AfterRead) => self.restart = Some(Restart::Done),
                                _ => {}
                            }
                        }
                        (200, gate.to_string())
                    }
                }
            }
            ("POST", "/v1/epochs/demo/lanes/ship/starts") => (
                200,
                json!({"lane": "ship", "launch": req.json()["launch"]}).to_string(),
            ),
            ("POST", "/v1/epochs/demo/lanes/ship/claims") if self.claim_taken => {
                (409, problem("nothing_claimable", "already taken"))
            }
            ("POST", "/v1/epochs/demo/lanes/ship/claims") => (200, self.claim.to_string()),
            ("POST", "/v1/epochs/demo/claims/claim-1/cards/card-1/landing") => {
                if req.json()["lineage"] != self.lineage() {
                    return (409, problem("stale_edit", "the lineage changed"));
                }
                match self.restart {
                    Some(Restart::DuringMark) => {
                        self.restart = Some(Restart::Done);
                        return (502, "bad gateway".into());
                    }
                    Some(Restart::AfterSet) => self.restart = Some(Restart::Done),
                    _ => {}
                }
                (200, written(json!({"kind":"edited","card":"card-1"})))
            }
            ("POST", p) if p.ends_with("/notes") && self.notes_fail => {
                (503, problem("unavailable", "down"))
            }
            ("POST", p) if p.ends_with("/notes") => {
                let note = req.json()["note"].as_str().unwrap().to_owned();
                if note.starts_with("landing ")
                    && let Some((origin, to)) = self.moves.take()
                {
                    sh(&origin, &["update-ref", "refs/heads/main", &to]);
                }
                self.notes.push(note);
                (200, written(json!({"kind": "noted", "card": CARD})))
            }
            ("POST", p) if p.ends_with("/result") => {
                let verdict = req.json()["verdict"].clone();
                (
                    200,
                    written(json!({"kind": "judged", "card": CARD, "verdict": verdict})),
                )
            }
            ("POST", p) if p.ends_with("/asks") => (
                200,
                written(json!({"kind": "asked", "card": CARD, "bug": "bug-1"})),
            ),
            ("POST", p) if p.ends_with("/release") => {
                (200, written(json!({"kind": "released", "card": CARD})))
            }
            ("POST", p) if p.ends_with("/faults") && self.unfaultable.is_some() => (
                409,
                problem(self.unfaultable.unwrap_or_default(), "refused"),
            ),
            ("POST", p) if p.ends_with("/faults") => {
                let lane = p.split('/').nth(5).unwrap_or_default().to_owned();
                self.events.push(
                    json!({"seq": 99, "at": now(), "actor": "run", "verb": "file",
                    "event": {"verb": "file", "reason": req.json()["reason"],
                        "filing": {"kind": "fault", "lane": lane}}}),
                );
                (200, written(json!({"kind": "filed", "bug": "bug-fault"})))
            }
            ("POST", p)
                if p.ends_with("/stalls")
                    && self.unstallable.as_deref() == req.json()["card"].as_str() =>
            {
                (409, problem("not_claimable", "the card is not claimable"))
            }
            ("POST", p) if p.ends_with("/stalls") => {
                (200, written(json!({"kind": "filed", "bug": "bug-stall"})))
            }
            _ => (404, problem("no_path", "no such route")),
        }
    }
}

/// A stand-in API holding `api`, with run, read and ship tokens minted into `tokens`.
fn serve(api: Api, tokens: &Path) -> (StandIn, Arc<Mutex<Api>>) {
    token(tokens, "demo", "run", None);
    token(tokens, "demo", "read", None);
    token(tokens, "demo", "work", Some("ship"));
    let state = Arc::new(Mutex::new(api));
    let held = state.clone();
    let standin = StandIn::start_with(move |req, _| {
        if req.method == "STOP" {
            return Reply::Stop;
        }
        let mut api = held.lock().unwrap();
        if req.path.ends_with("/landing")
            && let Some(failure) = api.landing_failure.take()
        {
            return failure;
        }
        api.answer(req).into()
    });
    (standin, state)
}

fn run(world: &World, url: &str, args: &[&str]) -> Output {
    run_command(world, url, args).output().unwrap()
}

fn run_command(world: &World, url: &str, args: &[&str]) -> Command {
    let path = format!(
        "{}:{}",
        world.path("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let mut command = cm_command();
    command
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", world.path("tokens"))
        .env("CM_PATIENCE_SECONDS", "1")
        // On a busy Mac the summary and retry can spend the entire 4.8 s
        // deadline launching the Python stand-in. Use the loop tests' clock.
        .env(
            "CM_SHIP_MINUTE_MS",
            if cfg!(target_os = "macos") {
                "200"
            } else {
                "40"
            },
        )
        .env("GH_STANDIN", world.path("gh"))
        // Advance one configured minute per wait, regardless of how long gh took.
        .env("CM_TEST_SHIP_STEP", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env("PATH", path)
        .args(["--epoch", "demo", "run", "--once"])
        .args(args);
    command
}

/// What a ship pass did: how it exited, the report it sent, the notes it wrote.
struct Shipped {
    out: Output,
    report: (String, Value),
    notes: Vec<String>,
    requests: Vec<Request>,
}

fn ship(world: &World, notes: &[String], calls: &[(&str, Vec<Value>)]) -> Shipped {
    ship_with(world, notes, calls, |_| {})
}

fn ship_with(
    world: &World,
    notes: &[String],
    calls: &[(&str, Vec<Value>)],
    change: impl FnOnce(&mut Api),
) -> Shipped {
    ship_args(world, notes, calls, change, &[])
}

fn ship_args(
    world: &World,
    notes: &[String],
    calls: &[(&str, Vec<Value>)],
    change: impl FnOnce(&mut Api),
    extra: &[&str],
) -> Shipped {
    world.gh(calls);
    let mut api = Api::ship(&world.r, notes);
    change(&mut api);
    let retry = matches!(api.restart, Some(Restart::DuringRead | Restart::DuringMark));
    let (standin, _) = serve(api, &world.path("tokens"));
    let mut args = vec!["--worktree", world.checkout.to_str().unwrap()];
    args.extend_from_slice(extra);
    let mut command = run_command(world, &standin.url, &args);
    if calls.iter().any(|(call, _)| call.contains("--include")) {
        // The stepped clock can use real seconds for Retry-After.
        command
            .env("CM_TEST_SHIP_STEP", "trace")
            .env("CM_SHIP_MINUTE_MS", "60000");
    }
    if retry {
        command.env("CM_PATIENCE_SECONDS", "5");
    }
    let out = command.output().unwrap();
    let requests = standin.requests();
    // A replay starts a fresh API per case. Release its listener before the next case.
    use std::io::Write;
    std::net::TcpStream::connect(standin.url.strip_prefix("http://").unwrap())
        .unwrap()
        .write_all(b"STOP / HTTP/1.0\r\n\r\n")
        .unwrap();
    let report = requests
        .iter()
        .find_map(|r| {
            let route = r.path.rsplit('/').next()?;
            ["result", "asks", "release"]
                .contains(&route)
                .then(|| (route.to_owned(), r.json()))
        })
        .unwrap_or_default();
    let notes = requests
        .iter()
        .filter(|r| r.path.ends_with("/notes"))
        .map(|r| r.json()["note"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        world.log("refused").is_empty(),
        "gh calls no rule names: {:?}; stderr {:?}",
        world.log("refused"),
        text(&out).1
    );
    assert!(
        world.log("log").iter().all(|l| !l.contains("cmrn:")),
        "a forge write holds a CMRN"
    );
    Shipped {
        out,
        report,
        notes,
        requests,
    }
}

impl Shipped {
    fn marks(&self, expected: &[&str]) {
        self.marks_at(
            &expected
                .iter()
                .map(|form| (*form, "l-1"))
                .collect::<Vec<_>>(),
        );
    }

    fn marks_at(&self, expected: &[(&str, &str)]) {
        let mut marks = Vec::new();
        for r in &self.requests {
            if r.path.ends_with("/landing") {
                assert_eq!(
                    r.path,
                    "/v1/epochs/demo/claims/claim-1/cards/card-1/landing"
                );
                marks.push(r.json());
            }
            if r.path.ends_with("/result")
                || r.path.ends_with("/asks")
                || r.path.ends_with("/release")
            {
                assert_eq!(marks.len(), expected.len());
            }
        }
        assert_eq!(marks.len(), expected.len());
        for (body, &(form, lineage)) in marks.iter().zip(expected) {
            assert_eq!(body["form"], form);
            assert_eq!(body["lineage"], lineage);
        }
    }

    fn same_claim(&self) {
        let paths: Vec<_> = self
            .requests
            .iter()
            .map(|r| r.path.as_str())
            .filter(|p| p.ends_with("/claims") || p.ends_with("/release") || p.ends_with("/result"))
            .collect();
        assert_eq!(
            paths,
            [
                "/v1/epochs/demo/lanes/ship/claims",
                "/v1/epochs/demo/claims/claim-1/result",
            ]
        );
    }

    fn verdict(&self) -> (&str, &str) {
        assert_eq!(self.report.0, "result", "{:?}", self.said());
        let body = &self.report.1;
        let said = body["findings"][0]["text"]
            .as_str()
            .or(body["merge_commit"].as_str())
            .unwrap_or_default();
        (body["verdict"].as_str().unwrap_or_default(), said)
    }

    fn accepted(&self, merge: &str) {
        assert_eq!(self.verdict(), ("accept", merge), "{:?}", self.said());
        assert!(self.out.status.success(), "{:?}", self.said());
    }

    fn fixed(&self, says: &str) {
        let (verdict, text) = self.verdict();
        assert_eq!(verdict, "fix");
        assert!(text.contains(says), "{text:?}");
        assert!(self.out.status.success(), "{:?}", self.said());
    }

    fn finding(&self, verdict: &str, reason: &str) {
        assert_eq!(self.verdict(), (verdict, reason), "{:?}", self.said());
        assert_eq!(
            self.report.1["findings"],
            json!([{"row": "new", "text": reason}])
        );
        assert!(self.out.status.success(), "{:?}", self.said());
    }

    fn asked(&self, says: &str) {
        assert_eq!(self.report.0, "asks", "{:?}", self.said());
        let reason = self.report.1["reason"].as_str().unwrap();
        assert!(reason.contains(says), "{reason:?}");
        assert!(self.out.status.success(), "{:?}", self.said());
    }

    fn waited_for_pull(&self, says: &str) {
        assert_eq!(self.report.0, "release", "{:?}", self.said());
        assert_eq!(self.report.1["until"], "pull");
        let note = self.report.1["note"].as_str().unwrap();
        assert!(note.contains(says), "{note:?}");
        assert!(self.out.status.success(), "{:?}", self.said());
    }

    fn released(&self, says: &str) {
        assert_eq!(self.report.0, "release", "{:?}", self.said());
        let reason = self.report.1["reason"].as_str().unwrap();
        assert!(reason.contains(says), "{reason:?}");
        assert!(!self.out.status.success());
        assert!(text(&self.out).1.contains("ship"), "{:?}", self.said());
    }

    fn said(&self) -> (String, String) {
        text(&self.out)
    }
}

/// The checks pass, the read after them still shows `R`, the head is armed as `E1`, and the
/// forge reports `queued` reads before the merge.
fn arms(w: &World, queued_reads: usize) -> Vec<(String, Vec<Value>)> {
    let mut reads = vec![ok(pr(&w.r)), ok(pr(&w.r))];
    reads.extend(std::iter::repeat_n(ok(queued(&w.r, "E1")), queued_reads));
    reads.push(ok(merged(&w.r, &w.merge)));
    vec![
        (READ.to_owned(), reads),
        (CHECKS.to_owned(), vec![passed()]),
        (status(&w.r), vec![ok(json!({}))]),
        (enqueue(&w.r), vec![entered("E1")]),
    ]
}

fn calls(owned: &[(String, Vec<Value>)]) -> Vec<(&str, Vec<Value>)> {
    owned.iter().map(|(k, v)| (k.as_str(), v.clone())).collect()
}

fn writes(w: &World) -> Vec<String> {
    let reads = [READ, RULES, CHECKS, FAILED_STEPS];
    w.log("log")
        .into_iter()
        .filter(|l| !reads.contains(&l.as_str()))
        .collect()
}

#[test]
fn a_queue_landing_survives_an_api_restart_after_the_first_read() {
    let w = world();
    let s = ship_with(&w, &[], &calls(&arms(&w, 0)), |api| {
        api.restart = Some(Restart::AfterRead);
    });
    s.accepted(&w.merge);
    s.same_claim();
    s.marks_at(&[("set", "l-2")]);
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

#[test]
fn a_direct_landing_survives_an_api_restart_after_the_first_read() {
    let (w, origin, before) = direct_world();
    let s = direct(&w, &[], &landing_calls(&w.r), |api| {
        api.restart = Some(Restart::AfterRead);
    });
    let landed = main_of(&origin);
    s.accepted(&landed);
    s.same_claim();
    s.marks_at(&[("set", "l-2")]);
    proves(&origin, &landed, &before, &w.r);
}

#[test]
fn a_clear_survives_an_api_restart_after_the_mark() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1[2] = ok(removed(&w.r, "M1", Some("merge_conflict"), QUEUE));
    let s = ship_with(&w, &[], &calls(&c), |api| {
        api.restart = Some(Restart::AfterSet);
    });
    s.finding("conflict", "conflicts with the base");
    s.same_claim();
    s.marks_at(&[("set", "l-1"), ("clear", "l-2")]);
}

#[test]
fn a_mark_retries_with_the_new_lineage_after_a_502() {
    let w = world();
    let s = ship_with(&w, &[], &calls(&arms(&w, 0)), |api| {
        api.restart = Some(Restart::DuringMark);
    });
    s.accepted(&w.merge);
    s.same_claim();
    s.marks_at(&[("set", "l-1"), ("set", "l-2")]);
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

#[test]
fn the_first_ship_read_retries_after_a_502() {
    let w = world();
    let s = ship_with(&w, &[], &calls(&arms(&w, 0)), |api| {
        api.restart = Some(Restart::DuringRead);
    });
    s.accepted(&w.merge);
    s.same_claim();
    s.marks_at(&[("set", "l-2")]);
}

#[test]
fn a_squash_merge_of_the_reviewed_head_is_accepted() {
    let w = world();
    let s = ship(&w, &[], &calls(&arms(&w, 2)));
    s.marks(&["set"]);
    s.accepted(&w.merge);
    assert_eq!(s.notes, [arming(&w.r, "none"), armed(&w.r, "E1")]);
    assert_eq!(
        writes(&w),
        [status(&w.r), enqueue(&w.r)],
        "cm/ship is posted on R before the enqueue"
    );
}

/// Review 4's B3: `R` is on no ref the base and pull request fetches bring, so step 7
/// fetches it by its id before reading the merge.
#[test]
fn a_reviewed_head_no_fetched_ref_holds_is_fetched_by_its_id() {
    let w = world();
    let origin = w.path("forge/o/r.git");
    sh(&origin, &["update-ref", "refs/keep/r", &w.r]);
    sh(&origin, &["update-ref", "refs/pull/7/head", &w.other]);
    std::fs::remove_dir_all(&w.checkout).unwrap();
    let (from, to) = (origin.to_str().unwrap(), w.checkout.to_str().unwrap());
    sh(w.dir.path(), &["clone", "-q", "--no-local", from, to]);
    let s = ship(&w, &[], &calls(&arms(&w, 1)));
    s.accepted(&w.merge);
}

#[test]
fn a_checkout_of_another_repository_gives_the_claim_back() {
    let w = world();
    sh(
        &w.checkout,
        &[
            "remote",
            "set-url",
            "origin",
            "https://forge.example.invalid/o/other.git",
        ],
    );
    let s = ship(&w, &[], &[]);
    s.released("the checkout's origin is o/other");
    assert!(s.report.1.get("setup").is_none());
    assert!(w.log("log").is_empty(), "a forge call was made");
}

#[test]
fn a_login_the_forge_refuses_gives_the_claim_back_before_anything_is_written() {
    let w = world();
    let login = "To get started with GitHub CLI, please run:  gh auth login";
    let s = ship(&w, &[], &[(READ, vec![refused(4, login)])]);
    s.released("refused gh's login");
    assert!(s.notes.is_empty(), "a note was written: {:?}", s.notes);
    assert_eq!(w.log("log"), [READ], "a forge call after the refusal");
}

#[test]
fn a_401_from_the_forge_is_a_refused_login_too() {
    let w = world();
    let s = ship(
        &w,
        &[],
        &[(READ, vec![refused(1, "HTTP 401: Bad credentials")])],
    );
    s.released("refused gh's login");
    assert_eq!(w.log("log"), [READ]);
}

#[test]
fn a_claim_of_a_pull_request_in_another_repository_gives_it_back() {
    let w = world();
    let s = ship_with(&w, &[], &[], |api| {
        api.claim["judges"]["pull"] = json!("https://forge.example.invalid/o/other/pull/7");
    });
    s.released("is not one of o/r");
    assert!(w.log("log").is_empty());
}

#[test]
fn a_claim_that_is_not_a_ship_gates_is_given_back() {
    let w = world();
    let s = ship_with(&w, &[], &[], |api| api.claim["card_kind"] = json!("review"));
    s.released("not a ship gate's");
    assert!(w.log("log").is_empty());
}

#[test]
fn a_once_pass_exports_its_start_claim_and_terminal_report() {
    use common::telemetry::{attribute, child_of, collector, named, sent_in, spans};

    const SENTINEL: &str = "private ship claim text";
    for release in [true, false] {
        let w = world();
        let mut api = Api::ship(&w.r, &[]);
        api.demand["lanes"][0]["claimable"] = json!(["taken~ship~1", CARD]);
        api.claim["packet"] = json!(SENTINEL);
        if release {
            w.gh(&[(READ, vec![refused(4, SENTINEL)])]);
        } else {
            let conflicting = set(pr(&w.r), "mergeable", json!("CONFLICTING"));
            w.gh(&[(READ, vec![ok(conflicting)])]);
        }
        let (api, _) = serve(api, &w.path("tokens"));
        let otlp = collector();
        let out = run_command(&w, &api.url, &["--checkout", w.checkout.to_str().unwrap()])
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", format!("{}/otlp/", otlp.url))
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
            .env("OTEL_BSP_SCHEDULE_DELAY", "60000")
            .output()
            .unwrap();
        assert_eq!(out.status.success(), !release, "{:?}", text(&out));
        let starts = posted(&api, "/lanes/ship/starts");
        let claims = posted(&api, "/lanes/ship/claims");
        let launch = starts[0]["launch"].as_str().unwrap();
        assert_eq!(claims[0]["launch"], launch);
        assert!(claims[0]["card"].is_null());
        let report = if release { "release" } else { "result" };
        assert_eq!(posted(&api, &format!("/claims/claim-1/{report}")).len(), 1);
        let all = spans(&otlp, "/otlp/v1/traces", SENTINEL);
        assert_eq!(all.len(), 3 + api.requests().len(), "{all:#?}");
        let start = named(&all, "cm.start");
        let terminal = if release { "cm.release" } else { "cm.verdict" };
        for (route, name) in [
            ("/lanes/ship/starts".to_owned(), "cm.start"),
            ("/lanes/ship/claims".to_owned(), "cm.claim"),
            (format!("/claims/claim-1/{report}"), terminal),
        ] {
            let sent = api.requests();
            let request = sent.iter().find(|r| r.path.ends_with(&route)).unwrap();
            sent_in(request, &all, named(&all, name));
        }
        for name in ["cm.start", "cm.claim", terminal] {
            let span = named(&all, name);
            if name != "cm.start" {
                child_of(span, start);
            }
            assert_eq!(attribute(span, "cm.epoch")["stringValue"], "demo");
            assert_eq!(attribute(span, "cm.work_card")["stringValue"], "card-1");
            assert_eq!(attribute(span, "cm.launch_id")["stringValue"], launch);
            assert_eq!(attribute(span, "cm.card")["stringValue"], CARD);
            assert_eq!(attribute(span, "cm.lane")["stringValue"], "ship");
            assert!(attribute(span, "cm.account").is_null());
            assert!(attribute(span, "cm.requested_card").is_null());
        }
        if !release {
            assert_eq!(
                attribute(named(&all, terminal), "cm.verdict")["stringValue"],
                "conflict"
            );
        }
    }
}

#[test]
fn idle_once_traces_only_api_calls_and_keeps_the_same_output() {
    let w = world();
    let (api, _) = serve(Api::plain(json!({"lanes": []})), &w.path("tokens"));
    let out = run(&w, &api.url, &["--no-ship"]);
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{:?}",
        text(&out)
    );
    for (key, value) in [
        ("OTEL_TRACES_EXPORTER", "otlp"),
        ("OTEL_TRACES_EXPORTER", "none"),
        ("OTEL_SDK_DISABLED", "true"),
    ] {
        let otlp = telemetry::collector();
        let before = api.requests().len();
        let traced = run_command(&w, &api.url, &["--no-ship"])
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
            .env(key, value)
            .output()
            .unwrap();
        assert!(traced.status.success(), "{:?}", text(&traced));
        assert_eq!(text(&out), text(&traced));
        let sent = &api.requests()[before..];
        if value == "otlp" {
            let all = telemetry::spans(&otlp, "/v1/traces", "private");
            assert_eq!(all.len(), sent.len());
            for request in sent {
                telemetry::api_span(request, &all);
            }
        } else {
            assert!(otlp.requests().is_empty());
            sent.iter().for_each(telemetry::untraced);
        }
    }
}

fn active_ship(w: &World) -> StandIn {
    let conflicting = set(pr(&w.r), "mergeable", json!("CONFLICTING"));
    w.gh(&[(READ, vec![ok(conflicting)])]);
    serve(Api::ship(&w.r, &[]), &w.path("tokens")).0
}

fn assert_protobuf_pass(payload: &[u8], api: &StandIn) {
    let data = ExportTraceServiceRequest::decode(payload).unwrap();
    let resources = &data.resource_spans;
    assert_eq!(resources.len(), 1);
    let spans = &resources[0].scope_spans[0].spans;
    assert_eq!(spans.len(), 3 + api.requests().len());
    let start = spans.iter().find(|span| span.name == "cm.start").unwrap();
    assert!(start.parent_span_id.is_empty());
    assert_eq!(start.trace_id.len(), 16);
}

#[test]
fn once_exports_protobuf_by_default() {
    let w = world();
    let api = active_ship(&w);
    let otlp = StandIn::start(|_, _| (200, Vec::<u8>::new()));
    let out = run_command(&w, &api.url, &["--checkout", w.checkout.to_str().unwrap()])
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .output()
        .unwrap();
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{:?}",
        text(&out)
    );
    let requests = otlp.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/traces");
    assert_eq!(
        requests[0].header("content-type"),
        Some("application/x-protobuf")
    );
    assert_protobuf_pass(&requests[0].body, &api);
}

#[tokio::test]
async fn once_exports_over_grpc_when_configured() {
    let w = world();
    let api = active_ship(&w);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut conn = h2::server::handshake(stream).await.unwrap();
        while let Some(request) = conn.accept().await {
            let (request, mut respond) = request.unwrap();
            let send = send.clone();
            tokio::spawn(async move {
                assert_eq!(
                    request.uri().path(),
                    "/opentelemetry.proto.collector.trace.v1.TraceService/Export"
                );
                assert_eq!(request.headers()["x-otel-test"], "fixture");
                let mut stream = request.into_body();
                let mut payload = Vec::new();
                while let Some(chunk) = stream.data().await {
                    payload.extend_from_slice(&chunk.unwrap());
                }
                send.send(payload).unwrap();
                let response = http::Response::builder()
                    .header("content-type", "application/grpc")
                    .body(())
                    .unwrap();
                let mut body = respond.send_response(response, false).unwrap();
                body.send_data([0; 5].to_vec().into(), false).unwrap();
                let mut trailers = http::HeaderMap::new();
                trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                body.send_trailers(trailers).unwrap();
            });
        }
    });
    let mut command = tokio::process::Command::from(run_command(
        &w,
        &api.url,
        &["--checkout", w.checkout.to_str().unwrap()],
    ));
    let out = command
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            format!("http://{addr}"),
        )
        .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "grpc")
        .env("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-otel-test=fixture")
        .env("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", "2000")
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{:?}",
        text(&out)
    );
    let payload = received.try_recv().unwrap();
    assert_eq!(payload[0], 0, "uncompressed gRPC frame");
    let body_length = u32::from_be_bytes(payload[1..5].try_into().unwrap()) as usize;
    assert_eq!(body_length, payload[5..].len());
    assert_protobuf_pass(&payload[5..], &api);
    server.abort();
    if let Err(error) = server.await {
        assert!(error.is_cancelled());
    }
}

#[test]
fn a_refused_export_does_not_fail_the_pass() {
    let w = world();
    let api = active_ship(&w);
    let otlp = StandIn::start(|_, _| (403, "private collector response"));
    let out = run_command(&w, &api.url, &["--checkout", w.checkout.to_str().unwrap()])
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let stderr = text(&out).1;
    assert!(stderr.contains("403"), "{stderr}");
    assert!(!stderr.contains("private collector response"), "{stderr}");
    // No loop started it, so only the SDK's own word on its shutdown is there.
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.starts_with("cm: OTLP shutdown: "), "{stderr}");
    assert_eq!(otlp.requests().len(), 1);
}

#[test]
fn otlp_http_redirects_never_forward_traces_or_headers() {
    let w = world();
    for (status, protocol, header) in [
        (307, "http/json", "OTEL_EXPORTER_OTLP_HEADERS"),
        (308, "http/json", "OTEL_EXPORTER_OTLP_TRACES_HEADERS"),
        (307, "http/protobuf", "OTEL_EXPORTER_OTLP_TRACES_HEADERS"),
        (308, "http/protobuf", "OTEL_EXPORTER_OTLP_HEADERS"),
    ] {
        let api = active_ship(&w);
        let destination = telemetry::collector();
        let location = destination.url.replace("127.0.0.1", "localhost");
        let source = StandIn::start_with(move |_, _| {
            common::Reply::<Vec<u8>>::Redirect(status, location.clone())
        });
        let out = run_command(&w, &api.url, &["--checkout", w.checkout.to_str().unwrap()])
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &source.url)
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", protocol)
            .env(header, "x-api-key=synthetic")
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let requests = source.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].header("x-api-key"), Some("synthetic"));
        assert!(!requests[0].body.is_empty());
        assert!(
            destination.requests().is_empty(),
            "{protocol} followed HTTP {status}"
        );
    }
}

#[test]
fn a_pull_request_that_conflicts_before_it_is_armed_reports_conflict() {
    let w = world();
    let conflicting = set(pr(&w.r), "mergeable", json!("CONFLICTING"));
    let s = ship(&w, &[], &[(READ, vec![ok(conflicting)])]);
    s.finding("conflict", "conflicts with the base");
    assert!(s.notes.is_empty());
}

#[test]
fn a_closed_pull_request_is_a_fix() {
    let w = world();
    let closed = set(pr(&w.r), "state", json!("CLOSED"));
    ship(&w, &[], &[(READ, vec![ok(closed)])]).fixed("closed without a merge");
}

#[test]
fn a_head_moved_before_the_wait_is_a_fix_and_nothing_is_armed() {
    let w = world();
    let s = ship(&w, &[], &[(READ, vec![ok(pr(&w.merge))])]);
    s.fixed("the branch changed after review");
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

#[test]
fn a_head_moved_during_the_wait_takes_out_its_own_entry() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(queued(&w.r, "E1")),
        ok(queued(&w.merge, "E1")),
        ok(pr(&w.merge)),
    ];
    c.push((DEQUEUE.to_owned(), vec![ok(json!({}))]));
    let s = ship(&w, &[], &calls(&c));
    s.marks(&["set", "clear"]);
    s.fixed("the branch changed after review");
    assert_eq!(w.count(DEQUEUE), 1);
    assert_eq!(
        s.notes.last().unwrap(),
        "taking entry E1 out of the merge queue",
        "the dequeue's note goes first"
    );
}

/// S3.5: killed between the enqueue and the "armed" note, then a push before the takeover.
#[test]
fn a_moved_head_takes_out_the_entry_a_killed_pass_made_before_its_note() {
    let w = world();
    let mine = set(queued_by_app(&w.r), "headRefOid", json!(w.merge));
    let c = [
        (READ, vec![ok(mine), ok(pr(&w.merge))]),
        (DEQUEUE, vec![ok(json!({}))]),
    ];
    let s = ship(&w, &[arming(&w.r, "none")], &c);
    s.fixed("the branch changed after review");
    assert_eq!(w.count(DEQUEUE), 1);
}

/// S3.6 and S3.7: the dequeue for a moved head refused for the login, or failing otherwise.
#[test]
fn a_dequeue_for_a_moved_head_that_fails_is_never_a_fix() {
    for (answer, refused_login) in [
        (refused(1, "HTTP 401: Bad credentials"), true),
        (refused(1, "HTTP 502: Bad Gateway"), false),
    ] {
        let w = world();
        let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
        let moved = set(
            pr(&w.merge),
            "mergeQueueEntry",
            entry("E1", "shipper", &w.merge),
        );
        let c = [(READ, vec![ok(moved)]), (DEQUEUE, vec![answer])];
        let s = ship(&w, &notes, &c);
        if refused_login {
            s.released("refused gh's login");
            assert_eq!(w.count(DEQUEUE), 1, "a forge write after the refusal");
            assert_eq!(writes(&w), [DEQUEUE]);
        } else {
            s.asked("could not take its entry E1 out of the queue");
            let reason = s.report.1["reason"].as_str().unwrap().to_owned();
            assert!(reason.contains("queue entry E1"), "{reason}");
        }
    }
}

#[test]
fn a_head_moved_under_another_accounts_entry_takes_nothing_out() {
    let w = world();
    let theirs = set(
        pr(&w.merge),
        "mergeQueueEntry",
        entry("E9", "someone", &w.merge),
    );
    let notes = [armed(&w.r, "E1")];
    let s = ship(&w, &notes, &[(READ, vec![ok(theirs)])]);
    s.fixed("the branch changed after review");
    assert_eq!(w.count(DEQUEUE), 0);
}

#[test]
fn a_required_check_that_timed_out_is_run_again_once() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, [ok(pr(&w.r)), ok(pr(&w.r))]);
    c[1].1 = vec![timed_out(9), passed()];
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    c.push((RUN.to_owned(), vec![run_is("completed")]));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 1);
    let test = told("test", "TIMED_OUT", "job test (timed_out)", 9);
    assert_eq!(
        s.notes[..2],
        [
            retry(&w.r, "9", std::slice::from_ref(&test)),
            format!("rerun for {} passed; {test}", w.r)
        ]
    );
    let log = w.log("log");
    let noted = s.requests.iter().position(|r| r.path.ends_with("/notes"));
    assert!(noted.is_some() && log.contains(&RERUN.to_owned()));
}

fn ship_with_summary(w: &World, notes: &[String], calls: &[(&str, Vec<Value>)]) -> Shipped {
    let path = w.path("settings.toml");
    std::fs::write(
        &path,
        "[lanes.ship.repositories.'O/R']\nsummary = 'CI result'\n",
    )
    .unwrap();
    ship_args(
        w,
        notes,
        calls,
        |_| {},
        &["--settings", path.to_str().unwrap()],
    )
}

fn failed_summary(job: u32) -> Value {
    named_check("CI result", "FAILURE", "fail", job)
}

fn summary_jobs(job: u32, macos: &str, other: Option<&str>) -> Value {
    ok(json!([
        {"jobs": [
            {"id": 7, "name": "macOS", "conclusion": macos, "steps": []},
            {"id": job, "name": "CI result", "conclusion": "failure", "steps": [
                {"conclusion": "success"}, {"conclusion": "failure"}, {"conclusion": "success"}
            ]}
        ]},
        {"jobs": [{"id": 8, "name": "test", "conclusion": other, "steps": [{"conclusion": other}]}]}
    ]))
}

/// A failed summary whose macOS job ended `macos` is re-run once and ships; the retry note
/// names how that job ended.
fn a_failed_summary_is_rerun_and_ships(macos: &str) {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 3));
    // The checks can still show the first attempt while the jobs already show its replacement.
    c[1].1 = vec![
        failed_summary(9),
        failed_summary(9),
        named_check("CI result", "SUCCESS", "pass", 10),
    ];
    c.push((
        JOBS.to_owned(),
        vec![summary_jobs(9, macos, Some("success"))],
    ));
    c.push((RUN.to_owned(), vec![run_is("completed")]));
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    let s = ship_with_summary(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(JOBS), 1);
    assert_eq!(w.count(RERUN), 1);
    let job = format!("job macOS ({macos})");
    let summary = told("CI result", "FAILURE", &job, 9);
    assert_eq!(
        s.notes[..2],
        [
            retry(&w.r, "9", std::slice::from_ref(&summary)),
            format!("rerun for {} passed; {summary}", w.r)
        ]
    );
}

#[test]
fn a_failed_summary_of_a_cancelled_job_is_rerun_and_ships() {
    a_failed_summary_is_rerun_and_ships("cancelled");
}

/// The notes tell a job that failed behind the summary from one that was cancelled.
#[test]
fn a_failed_summary_of_a_failed_job_is_rerun_and_ships() {
    a_failed_summary_is_rerun_and_ships("failure");
}

/// A failed test job behind the summary is re-run once with the cancelled one, and the
/// summary failing again on the new attempt is a fix.
#[test]
fn a_failed_summary_with_a_failure_and_a_cancellation_is_rerun_once_then_a_fix() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (
            CHECKS,
            vec![failed_summary(9), failed_summary(9), failed_summary(10)],
        ),
        (
            JOBS,
            vec![
                summary_jobs(9, "cancelled", None),
                summary_jobs(9, "cancelled", Some("failure")),
                summary_jobs(10, "cancelled", Some("failure")),
            ],
        ),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship_with_summary(&w, &[], &c);
    // The cancelled macOS job is not named beside the one that failed.
    let why = format!("the required check CI result (test) on {} failed", w.r);
    s.finding("fix", &why);
    assert_eq!(w.count(JOBS), 3);
    assert_eq!(w.count(RERUN), 1);
    let summary = told(
        "CI result",
        "FAILURE",
        "jobs macOS (cancelled), test (failure)",
        9,
    );
    assert_eq!(
        s.notes,
        [
            retry(&w.r, "9", std::slice::from_ref(&summary)),
            format!("rerun for {} did not pass: {why}; {summary}", w.r),
        ]
    );
}

/// The first red is a fix at once when a check beside it has no re-run to make. The summary
/// names its job, and the checks that are no summary keep their names alone.
#[test]
fn a_summary_that_fails_beside_a_check_nothing_can_rerun_names_its_job() {
    for (macos, test, named) in [
        ("cancelled", "failure", "CI result (test)"),
        ("cancelled", "timed_out", "CI result (test)"),
        ("cancelled", "success", "CI result"),
        ("success", "success", "CI result"),
    ] {
        let w = world();
        let red = ok(json!([
            {"name": "status", "state": "FAILURE", "bucket": "fail", "link": ""},
            {"name": "lint", "state": "FAILURE", "bucket": "fail", "link": first_run(5)},
            {"name": "CI result", "state": "FAILURE", "bucket": "fail", "link": first_run(9)},
        ]));
        let c = [
            (READ, vec![ok(pr(&w.r))]),
            (CHECKS, vec![red]),
            (JOBS, vec![summary_jobs(9, macos, Some(test))]),
        ];
        let s = ship_with_summary(&w, &[], &c);
        s.finding(
            "fix",
            &format!(
                "the required checks status, lint, {named} on {} failed",
                w.r
            ),
        );
        assert_eq!(w.count(RERUN), 0);
    }
}

/// After a restart with the retry spent, the jobs are read again: up to five are named, and
/// the rest counted. A summary with no failed job behind it is named alone.
#[test]
fn a_failed_summary_names_five_jobs_and_counts_the_rest() {
    for (failed, named) in [
        (0, "CI result"),
        (2, "CI result (job 1, job 2)"),
        (5, "CI result (job 1, job 2, job 3, job 4, job 5)"),
        (
            6,
            "CI result (job 1, job 2, job 3, job 4, job 5 and 1 more)",
        ),
        (
            7,
            "CI result (job 1, job 2, job 3, job 4, job 5 and 2 more)",
        ),
    ] {
        let w = world();
        let notes = [format!("retry used for {}: rerun of runs 123, jobs 9", w.r)];
        let mut jobs = vec![json!({"id": 10, "name": "CI result", "conclusion": "failure"})];
        jobs.extend(
            (1..=failed).map(
                |n| json!({"id": 20 + n, "name": format!("job {n}"), "conclusion": "failure"}),
            ),
        );
        let c = [
            (READ, vec![ok(pr(&w.r))]),
            (CHECKS, vec![failed_summary(10)]),
            (JOBS, vec![ok(json!([{"jobs": jobs}]))]),
        ];
        let s = ship_with_summary(&w, &notes, &c);
        let why = format!("the required check {named} on {} failed", w.r);
        s.finding("fix", &why);
        assert_eq!(w.count(RERUN), 0);
    }
}

#[test]
fn a_failed_summary_of_another_timeout_after_restart_is_an_ask() {
    let w = world();
    let notes = [format!("retry used for {}: rerun of runs 123, jobs 9", w.r)];
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![failed_summary(10)]),
        (JOBS, vec![summary_jobs(10, "timed_out", Some("success"))]),
    ];
    let s = ship_with_summary(&w, &notes, &c);
    s.asked("timed out or was cancelled");
    assert_eq!(w.count(RERUN), 0);
}

/// A summary that failed with nothing cancelled behind it is re-run like any failed job.
#[test]
fn a_failed_summary_with_no_cancellation_behind_it_is_rerun_too() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 2));
    c[1].1 = vec![
        failed_summary(9),
        named_check("CI result", "SUCCESS", "pass", 10),
    ];
    c.push((
        JOBS.to_owned(),
        vec![
            refused(1, "HTTP 502"),
            summary_jobs(9, "skipped", Some("success")),
        ],
    ));
    c.push((RUN.to_owned(), vec![run_is("completed")]));
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    let s = ship_with_summary(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(JOBS), 2);
    assert_eq!(w.count(RERUN), 1);
    let summary = told("CI result", "FAILURE", "job CI result (failure)", 9);
    assert_eq!(s.notes[0], retry(&w.r, "9", &[summary]));
}

fn unassigned(id: u32, name: &str) -> Value {
    json!({"id":id,"name":name,"conclusion":"cancelled","steps":[],"runner_id":0,"runner_name":""})
}

fn no_machine(job: u32, other: &str) -> Value {
    ok(json!([
        {"jobs":[unassigned(7, "macOS"), {"id":job, "name":"CI result","conclusion":"failure"}]},
        {"jobs":[{"id":8,"name":"test","conclusion":other}]}
    ]))
}

fn green_summary() -> Value {
    named_check("CI result", "SUCCESS", "pass", 50)
}

#[test]
fn four_machine_requests_ship_without_spending_the_retry_or_repeating_stale_jobs() {
    let w = world();
    let mut c = arms(&w, 1);
    // For the first re-run the checks lag both a running and a finished newer attempt.
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 12));
    c[1].1 = vec![
        failed_summary(9),
        failed_summary(9),
        failed_summary(9),
        failed_summary(10),
        failed_summary(11),
        failed_summary(12),
        green_summary(),
    ];
    c.push((
        JOBS.into(),
        (9..=12).map(|job| no_machine(job, "success")).collect(),
    ));
    c.push((
        RUN.into(),
        vec![
            run_is("completed"),
            attempt("in_progress", 2),
            attempt("completed", 2),
            attempt("completed", 2),
            attempt("completed", 3),
            attempt("completed", 4),
        ],
    ));
    c.push((RERUN.into(), vec![ok(json!({}))]));
    let s = ship_with_summary(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 4);
    assert_eq!(w.count(JOBS), 4);
    assert_eq!(
        s.notes[..4],
        (1..=4)
            .map(|n| machine_request(&w.r, n, 8 + n))
            .collect::<Vec<_>>()
    );
    assert_eq!(s.notes[4], arming(&w.r, "none"));
}

#[test]
fn a_real_failure_after_a_machine_wait_still_gets_one_retry() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 4));
    c[1].1 = vec![failed_summary(9), failed_summary(10), green_summary()];
    c.push((
        JOBS.into(),
        vec![
            no_machine(9, "skipped"),
            summary_jobs(10, "failure", Some("success")),
        ],
    ));
    c.push((
        RUN.into(),
        vec![run_is("completed"), attempt("completed", 2)],
    ));
    c.push((RERUN.into(), vec![ok(json!({}))]));
    let s = ship_with_summary(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 2);
    assert_eq!(s.notes[0], machine_request(&w.r, 1, 9));
    assert_eq!(
        s.notes[1],
        retry(
            &w.r,
            "10",
            &[told("CI result", "FAILURE", "job macOS (failure)", 10)]
        )
    );
}

#[test]
fn a_machine_request_interrupted_after_the_note_resends_under_that_note() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 2));
    c[1].1 = vec![failed_summary(9), green_summary()];
    c.push((RUN.into(), vec![run_is("completed")]));
    c.push((RERUN.into(), vec![ok(json!({}))]));
    let s = ship_with_summary(&w, &[machine_request(&w.r, 1, 9)], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 1);
    assert_eq!(s.notes, [arming(&w.r, "none"), armed(&w.r, "E1")]);
}

#[test]
fn a_machine_request_needs_its_note_and_a_completed_run() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![check("CANCELLED", "cancel", 9)]),
        (JOBS, vec![ok(json!([{"jobs":[unassigned(9, "test")]}]))]),
        (RUN, vec![run_is("in_progress"), run_is("completed")]),
    ];
    let s = ship_with(&w, &[], &c, |api| api.notes_fail = true);
    s.released("the ship script failed");
    assert_eq!(w.count(RUN), 2);
    assert_eq!(w.count(RERUN), 0);
}

#[test]
fn a_required_job_waits_for_a_machine_and_checks_for_conflict_each_time() {
    let w = world();
    let conflict = set(pr(&w.r), "mergeable", json!("CONFLICTING"));
    let c = [
        (READ, vec![ok(pr(&w.r)), ok(pr(&w.r)), ok(conflict)]),
        (CHECKS, vec![check("CANCELLED", "cancel", 9)]),
        (
            JOBS,
            vec![ok(
                json!([{"jobs":[unassigned(9, "test"), {"id":8,"name":"optional","conclusion":"failure"}]}]),
            )],
        ),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship(&w, &[], &c);
    s.finding("conflict", "conflicts with the base");
    assert_eq!(w.count(RERUN), 1);
    assert_eq!(w.count(CHECKS), 1);
    assert_eq!(
        s.notes,
        [machine_request(&w.r, 1, 9)
            .replace("CI result", "test")
            .replace("macOS", "test")]
    );
}

#[test]
fn a_machine_miss_mixed_with_failure_uses_the_retry_then_fixes() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![failed_summary(9), failed_summary(10)]),
        (
            JOBS,
            vec![no_machine(9, "failure"), no_machine(10, "failure")],
        ),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship_with_summary(&w, &[], &c);
    s.fixed("CI result");
    assert!(s.notes[0].starts_with("retry used for "));
    assert_eq!(w.count(RERUN), 1);
}

fn cancelled_summary(job: u32) -> Value {
    named_check("CI result", "CANCELLED", "cancel", job)
}

/// The summary itself found no machine, after the job behind it ended `other`.
fn summary_without_a_machine(job: u32, other: Option<&str>) -> Value {
    ok(json!([
        {"jobs":[unassigned(job, "CI result")]},
        {"jobs":[{"id":8,"name":"test","conclusion":other}]}
    ]))
}

#[test]
fn a_failure_behind_a_summary_without_a_machine_uses_the_retry() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (
            CHECKS,
            // The first read still has the test going, so the check is read again.
            vec![
                cancelled_summary(9),
                cancelled_summary(9),
                cancelled_summary(10),
            ],
        ),
        (
            JOBS,
            vec![
                summary_without_a_machine(9, None),
                summary_without_a_machine(9, Some("failure")),
                summary_without_a_machine(10, Some("failure")),
            ],
        ),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship_with_summary(&w, &[], &c);
    s.asked("timed out or was cancelled");
    assert_eq!(w.count(RERUN), 1);
    let jobs = "jobs CI result (cancelled), test (failure)";
    assert_eq!(
        s.notes[0],
        retry(&w.r, "9", &[told("CI result", "CANCELLED", jobs, 9)])
    );
    assert!(!s.notes.iter().any(|n| n.contains("for a machine: ")));
}

#[test]
fn a_summary_without_a_machine_is_asked_for_again() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 2));
    c[1].1 = vec![cancelled_summary(9), green_summary()];
    c.push((
        JOBS.into(),
        vec![summary_without_a_machine(9, Some("success"))],
    ));
    c.push((RUN.into(), vec![run_is("completed")]));
    c.push((RERUN.into(), vec![ok(json!({}))]));
    let s = ship_with_summary(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 1);
    assert_eq!(
        s.notes[0],
        machine_request(&w.r, 1, 9).replace("macOS", "CI result")
    );
}

/// The report at the deadline when the newest attempt's summary found no machine and the job
/// behind it ended `other`.
fn deadline_report(other: &str) -> String {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (
            CHECKS,
            vec![named_check("CI result", "QUEUED", "pending", 10)],
        ),
        (JOBS, vec![summary_without_a_machine(10, Some(other))]),
        (RUN, vec![attempt("completed", 2)]),
    ];
    let s = ship_with_summary(&w, &[machine_request(&w.r, 1, 9)], &c);
    assert_eq!(w.count(RERUN), 0);
    s.report.0
}

#[test]
fn a_failure_behind_a_summary_without_a_machine_is_an_ask_at_the_deadline() {
    assert_eq!(deadline_report("failure"), "asks");
}

#[test]
fn a_summary_without_a_machine_is_a_release_at_the_deadline() {
    assert_eq!(deadline_report("success"), "release");
}

/// The check already names job 10 while the jobs API still answers with the attempt before.
#[test]
fn jobs_that_lag_the_check_are_read_again_and_spend_no_retry() {
    for summary in [true, false] {
        let w = world();
        let name = if summary { "CI result" } else { "test" };
        let missed = |job| match summary {
            true => failed_summary(job),
            false => check("CANCELLED", "cancel", job),
        };
        let jobs = |job| match summary {
            true => no_machine(job, "success"),
            false => ok(json!([{"jobs":[unassigned(job, name)]}])),
        };
        let mut c = arms(&w, 1);
        c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 5));
        c[1].1 = vec![
            missed(9),
            missed(10),
            missed(10),
            named_check(name, "SUCCESS", "pass", 11),
        ];
        c.push((JOBS.into(), vec![jobs(9), jobs(9), jobs(10)]));
        c.push((
            RUN.into(),
            vec![run_is("completed"), attempt("completed", 2)],
        ));
        c.push((RERUN.into(), vec![ok(json!({}))]));
        let s = ship_with_summary(&w, &[], &calls(&c));
        s.accepted(&w.merge);
        assert_eq!(w.count(RERUN), 2);
        assert!(!s.notes.iter().any(|n| n.starts_with("retry used for ")));
        assert!(s.notes[1].contains(r#""tries":2"#));
    }
}

#[test]
fn a_job_with_steps_or_a_runner_is_no_machine_wait() {
    for (key, value) in [
        ("steps", json!([{"name":"start"}])),
        ("runner_id", json!(1)),
        ("runner_name", json!("host")),
    ] {
        let w = world();
        let jobs = |id| {
            let mut job = unassigned(id, "test");
            job[key] = value.clone();
            ok(json!([{"jobs":[job]}]))
        };
        let c = [
            (READ, vec![ok(pr(&w.r))]),
            (
                CHECKS,
                vec![
                    check("CANCELLED", "cancel", 9),
                    check("CANCELLED", "cancel", 10),
                ],
            ),
            (JOBS, vec![jobs(9), jobs(10)]),
            (RUN, vec![run_is("completed")]),
            (RERUN, vec![ok(json!({}))]),
        ];
        let s = ship(&w, &[], &c);
        s.asked("timed out or was cancelled");
        assert!(s.notes[0].starts_with("retry used for "));
        assert_eq!(w.count(RERUN), 1);
    }
}

#[test]
fn a_machine_wait_ends_when_its_check_passes_before_another_one() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 4));
    c[1].1 = vec![
        check("CANCELLED", "cancel", 9),
        ok(json!([
            {"name":"test","state":"SUCCESS","bucket":"pass","link":first_run(10)},
            {"name":"lint","state":"QUEUED","bucket":"pending","link":first_run(11)}
        ])),
        check("SUCCESS", "pass", 10),
    ];
    c.push((
        JOBS.into(),
        vec![ok(json!([{"jobs":[unassigned(9,"test")]}]))],
    ));
    c.push((RUN.into(), vec![run_is("completed")]));
    c.push((RERUN.into(), vec![ok(json!({}))]));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 1);
    assert!(s.notes[0].starts_with("waiting for a machine: "));
    assert_eq!(s.notes[1], format!("machine wait ended for {}", w.r));
    assert_eq!(s.notes[2], arming(&w.r, "none"));
}

#[test]
fn one_timeout_beside_a_required_job_without_a_machine_uses_the_retry() {
    let w = world();
    let pair = |job| {
        ok(json!([
            {"name":"test","state":"CANCELLED","bucket":"cancel","link":first_run(job)},
            {"name":"lint","state":"TIMED_OUT","bucket":"fail","link":first_run(job+1)}
        ]))
    };
    let jobs = |id| ok(json!([{"jobs":[unassigned(id,"test")]}]));
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![pair(9), pair(11)]),
        (JOBS, vec![jobs(9), jobs(11)]),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship(&w, &[], &c);
    s.asked("timed out or was cancelled");
    assert_eq!(w.count(RERUN), 1);
    assert!(s.notes[0].starts_with("retry used for "));
}

#[test]
fn a_machine_request_resumes_only_the_run_that_did_not_advance() {
    let w = world();
    let mut c = arms(&w, 1);
    let pair = ok(json!([
        {"name":"test","state":"CANCELLED","bucket":"cancel","link":first_run(9)},
        {"name":"lint","state":"CANCELLED","bucket":"cancel","link":first_run(10).replace("/123/", "/456/")}
    ]));
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 4));
    c[1].1 = vec![pair.clone(), pair, check("SUCCESS", "pass", 11)];
    for (run, id, name) in [("123", 9, "test"), ("456", 10, "lint")] {
        c.push((
            JOBS.replace("123", run),
            vec![ok(json!([{"jobs":[unassigned(id,name)]}]))],
        ));
        c.push((
            RUN.replace("123", run),
            vec![
                run_is("completed"),
                attempt("completed", if id == 9 { 2 } else { 1 }),
            ],
        ));
        c.push((RERUN.replace("123", run), vec![ok(json!({}))]));
    }
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 1);
    assert_eq!(w.count(&RERUN.replace("123", "456")), 2);
    assert!(s.notes[0].contains(r#""runs":{"123":1,"456":1}"#));
    assert_eq!(s.notes[1], arming(&w.r, "none"));
}

#[test]
fn conflict_on_the_final_read_precedes_a_machine_release() {
    let w = world();
    let mut reads = vec![ok(pr(&w.r)); 120];
    reads.push(ok(set(pr(&w.r), "mergeable", json!("CONFLICTING"))));
    let c = [
        (READ, reads),
        (
            CHECKS,
            vec![named_check("CI result", "QUEUED", "pending", 10)],
        ),
    ];
    let s = ship_with_summary(&w, &[machine_request(&w.r, 1, 9)], &c);
    s.finding("conflict", "conflicts with the base");
    assert_eq!(w.count(CHECKS), 120);
    assert_eq!(w.count(RUN), 0);
}

#[test]
fn a_machine_wait_releases_at_the_deadline_and_the_next_pass_keeps_count() {
    for status in ["in_progress", "completed"] {
        let w = world();
        let c = [
            (READ, vec![ok(pr(&w.r))]),
            (
                CHECKS,
                vec![
                    failed_summary(9),
                    named_check("CI result", "QUEUED", "pending", 10),
                ],
            ),
            (
                JOBS,
                vec![no_machine(9, "success"), no_machine(10, "success")],
            ),
            (RUN, vec![run_is("completed"), attempt(status, 2)]),
            (RERUN, vec![ok(json!({}))]),
        ];
        let s = ship_with_summary(&w, &[], &c);
        assert_eq!(s.report.0, "release", "{:?}", s.said());
        assert_eq!(s.report.1["setup"], true);
        assert!(
            s.report.1["reason"]
                .as_str()
                .unwrap()
                .contains("waiting for a machine for CI result")
        );
        assert!(s.out.status.success());
        assert_eq!(s.notes, [machine_request(&w.r, 1, 9)]);
        assert_eq!(w.count(RERUN), 1);
        std::fs::rename(w.path("gh"), w.path("first-pass")).unwrap();
        let mut c = arms(&w, 1);
        c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 2));
        c[1].1 = vec![failed_summary(10), green_summary()];
        c.push((JOBS.into(), vec![no_machine(10, "success")]));
        c.push((RUN.into(), vec![attempt("completed", 2)]));
        c.push((RERUN.into(), vec![ok(json!({}))]));
        let second = ship_with_summary(&w, &s.notes, &calls(&c));
        second.accepted(&w.merge);
        assert_eq!(second.notes[0], machine_request(&w.r, 2, 10));
    }
}

#[test]
fn a_machine_request_refused_until_the_deadline_asks_with_the_forge_reason() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![failed_summary(9)]),
        (JOBS, vec![no_machine(9, "success")]),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![refused(1, "HTTP 403: re-run limit reached")]),
    ];
    let s = ship_with_summary(&w, &[], &c);
    s.asked("HTTP 403: re-run limit reached");
    assert_eq!(w.count(RERUN), 120);
    assert_eq!(s.notes.len(), 2);
    assert_eq!(s.notes[0], machine_request(&w.r, 1, 9));
    assert!(s.notes[1].starts_with("closed: "));
}

/// S4.7: after the retry, a new job of the run times out.
#[test]
fn a_required_check_that_times_out_twice_is_an_ask() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![timed_out(9), timed_out(10)]),
        (RERUN, vec![ok(json!({}))]),
        (RUN, vec![run_is("completed")]),
    ];
    let s = ship(&w, &[], &c);
    s.asked("timed out or was cancelled");
    assert_eq!(w.count(RERUN), 1);
    assert_eq!(w.count(&enqueue(&w.r)), 0);
    let over = format!("rerun for {} did not pass: the required check test", w.r);
    assert!(s.notes[1].starts_with(&over), "{:?}", s.notes);
}

/// S4.6, R2's P2: after the re-run the forge still shows the first attempt's job.
#[test]
fn the_first_attempts_timeout_still_shown_after_the_rerun_is_waited_out() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1
        .splice(0..0, [ok(pr(&w.r)), ok(pr(&w.r)), ok(pr(&w.r))]);
    c[1].1 = vec![timed_out(9), timed_out(9), passed()];
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    c.push((RUN.to_owned(), vec![run_is("completed")]));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 1);
}

/// S4.4: the retry's note cannot be written, so no re-run reaches the forge.
#[test]
fn no_rerun_reaches_the_forge_before_its_note() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![timed_out(9)]),
        (RERUN, vec![ok(json!({}))]),
        (RUN, vec![run_is("completed")]),
    ];
    let s = ship_with(&w, &[], &c, |api| api.notes_fail = true);
    s.released("the ship script failed");
    assert_eq!(w.count(RERUN), 0);
}

/// S4.5: the re-run's reply is lost; the retry is noted, so no second re-run follows.
#[test]
fn a_rerun_whose_reply_is_lost_is_noted_as_the_retry() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![timed_out(9)]),
        (RERUN, vec![refused(1, "HTTP 502: Bad Gateway")]),
        (RUN, vec![run_is("completed")]),
    ];
    let s = ship(&w, &[], &c);
    s.asked("two hours ran out");
    assert_eq!(w.count(RERUN), 1);
    assert!(
        s.notes[0].starts_with(&format!("retry used for {}", w.r)),
        "{:?}",
        s.notes
    );
}

/// S4.9: the head moves between the read and the checks, and the moved head's check was
/// cancelled.
#[test]
fn a_check_of_a_head_that_moved_meanwhile_is_not_rerun() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r)), ok(pr(&w.merge))]),
        (CHECKS, vec![check("CANCELLED", "cancel", 9)]),
        (JOBS, vec![ok(json!([{"jobs":[]}]))]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship(&w, &[], &c);
    s.fixed("the branch changed after review");
    assert_eq!(w.count(RERUN), 0);
}

/// A required check that failed as an Actions job is run again once, passes, and ships; the
/// notes name the check, its job and its first run, then that the second passed.
#[test]
fn a_failed_required_check_is_run_again_once_and_ships() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 3));
    c[1].1 = vec![
        check("FAILURE", "fail", 9),
        check("IN_PROGRESS", "pending", 10),
        check("SUCCESS", "pass", 10),
    ];
    c.push((RUN.to_owned(), vec![run_is("completed")]));
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 1);
    let test = told("test", "FAILURE", "job test (failure)", 9);
    assert_eq!(
        s.notes,
        [
            retry(&w.r, "9", std::slice::from_ref(&test)),
            format!("rerun for {} passed; {test}", w.r),
            arming(&w.r, "none"),
            armed(&w.r, "E1"),
        ]
    );
}

/// The re-run fails too: a fix, after one re-run, and a note that it did not pass.
#[test]
fn a_required_check_that_fails_twice_is_a_fix() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (
            CHECKS,
            vec![check("FAILURE", "fail", 9), check("FAILURE", "fail", 10)],
        ),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship(&w, &[], &c);
    let why = format!("the required check test on {} failed", w.r);
    s.finding("fix", &why);
    assert_eq!(w.count(RERUN), 1);
    let test = told("test", "FAILURE", "job test (failure)", 9);
    assert_eq!(
        s.notes,
        [
            retry(&w.r, "9", std::slice::from_ref(&test)),
            format!("rerun for {} did not pass: {why}; {test}", w.r),
        ]
    );
}

/// After the re-run the forge still shows the first attempt's failed job: it is waited out,
/// not read as the second failure.
#[test]
fn the_first_attempts_failure_still_shown_after_the_rerun_is_waited_out() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 3));
    c[1].1 = vec![
        check("FAILURE", "fail", 9),
        check("FAILURE", "fail", 9),
        check("SUCCESS", "pass", 10),
    ];
    c.push((RUN.to_owned(), vec![run_is("completed")]));
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 1);
    assert_eq!(w.count(CHECKS), 3);
}

/// The one re-run for the head went to a cancelled job: a failure after it is a fix at once.
#[test]
fn a_failure_after_the_retry_went_to_a_cancellation_is_a_fix() {
    let w = world();
    let notes = [retry(
        &w.r,
        "9",
        &[told("test", "CANCELLED", "job test (cancelled)", 9)],
    )];
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![named_check("lint", "FAILURE", "fail", 11)]),
    ];
    let s = ship(&w, &notes, &c);
    s.fixed("the required check lint");
    assert_eq!(w.count(RERUN), 0);
}

/// A failed required status with no Actions job behind it has nothing to re-run.
#[test]
fn a_failed_status_with_no_actions_job_is_a_fix_at_once() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![status_failed("test")]),
    ];
    let s = ship(&w, &[], &c);
    s.finding("fix", &format!("the required check test on {} failed", w.r));
    assert!(s.notes.is_empty());
    assert_eq!(w.log("log"), [READ, RULES, CHECKS, READ, RULES]);
}

/// The pull request on a base that has no merge queue.
fn no_queue(pull: Value) -> Value {
    set(pull, "isMergeQueueEnabled", json!(false))
}

/// The wait for a merge by hand. Nothing is armed, enqueued or filed against the lane.
fn waited_for_a_merge_by_hand(w: &World, s: &Shipped) {
    let note = format!(
        "o/r#7 at {} is reviewed, green and to be merged by hand, as a squash or a merge commit: the base branch main has no merge queue, and main has no .cm-direct.toml to land without one",
        w.r
    );
    s.waited_for_pull(&note);
    assert_eq!(s.report.1, json!({"until":"pull", "note":note}));
    assert_eq!(s.notes.last(), Some(&format!("closed: {note}")));
    assert!(!s.notes.iter().any(|n| n.starts_with("arming")));
    assert_eq!(w.count(&status(&w.r)), 0);
    assert_eq!(w.count(&enqueue(&w.r)), 0);
    assert!(!s.requests.iter().any(|r| r.path.ends_with("/faults")));
}

#[test]
fn a_green_head_on_a_base_with_no_merge_queue_waits_for_a_merge_by_hand() {
    let w = world();
    let c = [
        (READ, vec![ok(no_queue(pr(&w.r)))]),
        (
            CHECKS,
            vec![check("IN_PROGRESS", "pending", 9), timed_out(9), passed()],
        ),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship(&w, &[], &c);
    waited_for_a_merge_by_hand(&w, &s);
    assert_eq!(w.count(RERUN), 1, "the checks had their one re-run");
}

/// The checks and a conflict are judged as they are on a base with a queue.
#[test]
fn a_red_or_conflicting_head_on_a_base_with_no_merge_queue_is_not_asked_about() {
    let w = world();
    let c = [
        (READ, vec![ok(no_queue(pr(&w.r)))]),
        (
            CHECKS,
            vec![check("FAILURE", "fail", 9), check("FAILURE", "fail", 11)],
        ),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship(&w, &[], &c);
    s.finding("fix", &format!("the required check test on {} failed", w.r));
    assert_eq!(w.count(RERUN), 1);

    let w = world();
    let conflicting = set(no_queue(pr(&w.r)), "mergeable", json!("CONFLICTING"));
    let s = ship(&w, &[], &[(READ, vec![ok(conflicting)])]);
    s.finding("conflict", "conflicts with the base");
}

/// With no queue the script arms nothing, so a merge by hand needs no note: it is accepted when
/// it is the reviewed head put on its first parent, and asked about when it is anything else.
#[test]
fn a_merge_by_hand_on_a_base_with_no_merge_queue_is_accepted_by_its_tree() {
    let w = world();
    let by_hand = |merge: &str| vec![ok(no_queue(merged(&w.r, merge)))];
    let s = ship(&w, &[], &[(READ, by_hand(&w.merge))]);
    s.accepted(&w.merge);
    assert!(s.notes.is_empty(), "{:?}", s.notes);
    for (merge, why) in [
        (&w.other, "its tree is not the reviewed head"),
        (&w.side, "its first parent is not on main"),
    ] {
        let s = ship(&w, &[], &[(READ, by_hand(merge))]);
        s.asked(why);
    }
}

#[test]
fn a_merge_by_hand_while_the_checks_run_is_accepted() {
    let w = world();
    let c = [
        (
            READ,
            vec![ok(no_queue(pr(&w.r))), ok(no_queue(merged(&w.r, &w.merge)))],
        ),
        (CHECKS, vec![check("IN_PROGRESS", "pending", 9)]),
    ];
    ship(&w, &[], &c).accepted(&w.merge);
}

#[test]
fn a_pass_killed_between_the_enqueue_and_its_note_adopts_the_entry() {
    let w = world();
    let mine = set(pr(&w.r), "mergeQueueEntry", entry("E1", "shipper", &w.r));
    let c = [(READ, vec![ok(mine), ok(merged(&w.r, &w.merge))])];
    let s = ship(&w, &[arming(&w.r, "none")], &c);
    s.accepted(&w.merge);
    assert_eq!(w.count(&enqueue(&w.r)), 0, "enqueued twice");
    assert_eq!(s.notes, [armed(&w.r, "E1")]);
}

#[test]
fn an_arming_note_whose_call_never_landed_arms_again() {
    let w = world();
    let s = ship(&w, &[arming(&w.r, "none")], &calls(&arms(&w, 1)));
    s.accepted(&w.merge);
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

/// S5.7: the entry an "armed" note names is gone with no removal yet: wait, never arm.
#[test]
fn a_known_entry_gone_with_no_removal_is_waited_for() {
    let w = world();
    let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
    let c = [(READ, vec![ok(pr(&w.r)), ok(merged(&w.r, &w.merge))])];
    let s = ship(&w, &notes, &c);
    s.accepted(&w.merge);
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

/// Review 4's B1: a lost enqueue's entry taken out by step 8, the pass killed before its
/// closing note, and the forge not yet showing the removal. The taking note names the entry
/// as an "armed" note would: wait for the removal, never arm a second time.
#[test]
fn an_entry_a_taking_note_names_gone_with_no_removal_is_waited_for() {
    let w = world();
    let notes = [
        arming(&w.r, "none"),
        "taking entry E1 out of the merge queue".to_owned(),
    ];
    let mut c = arms(&w, 0);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(removed(&w.r, "M1", None, "shipper")),
    ];
    let s = ship(&w, &notes, &calls(&c));
    s.asked("dropped the pull request (no reason given, by shipper)");
    assert_eq!(writes(&w), Vec::<String>::new(), "armed a second time");
}

#[test]
fn an_entry_another_account_made_is_left_alone() {
    let w = world();
    let theirs = set(pr(&w.r), "mergeQueueEntry", entry("E9", "someone", &w.r));
    let s = ship(&w, &[], &[(READ, vec![ok(theirs)])]);
    s.asked("which this script did not make");
    assert_eq!(w.count(DEQUEUE) + w.count(&enqueue(&w.r)), 0);
}

#[test]
fn an_entry_made_under_an_arming_note_by_another_account_is_left_alone() {
    let w = world();
    let theirs = set(pr(&w.r), "mergeQueueEntry", entry("E1", "someone", &w.r));
    let s = ship(&w, &[arming(&w.r, "none")], &[(READ, vec![ok(theirs)])]);
    s.asked("which this script did not make");
    assert_eq!(s.notes.len(), 1, "only the closing note: {:?}", s.notes);
}

#[test]
fn an_unanswered_arming_note_matches_only_the_viewers_login_or_its_bot() {
    for (viewer, kind, login, mine) in [
        ("shipper[bot]", Some("Bot"), "shipper", true),
        ("shipper[bot]", Some("Bot"), "shipper[bot]", true),
        ("shipper[bot]", Some("User"), "shipper", false),
        ("shipper[bot]", Some("Bot"), "other", false),
        ("shipper[bot]", None, "shipper", false),
        ("shipper", Some("User"), "shipper", true),
        ("shipper", None, "shipper", true),
    ] {
        let w = world();
        let pull = queued_by(&w.r, viewer, kind, login);
        let reads = vec![ok(pull), ok(merged(&w.r, &w.merge))];
        let s = ship(&w, &[arming(&w.r, "none")], &[(READ, reads)]);
        if mine {
            s.accepted(&w.merge);
            assert_eq!(s.notes, [armed(&w.r, "E1")]);
        } else {
            s.asked("which this script did not make");
            assert!(!s.notes.contains(&armed(&w.r, "E1")));
        }
        assert_eq!(w.count(DEQUEUE) + w.count(&enqueue(&w.r)), 0);
    }
}

/// S5.12: the enqueue's reply is lost and it landed; the read after it decides, and adopts.
#[test]
fn an_enqueue_whose_reply_is_lost_adopts_the_entry_it_made() {
    let w = world();
    let mut c = arms(&w, 2);
    let mine = queued_by_app(&w.r);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(mine.clone()),
        ok(mine),
        ok(merged(&w.r, &w.merge)),
    ];
    c[3].1 = vec![refused(1, "HTTP 502: Bad Gateway")];
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert!(s.notes.contains(&armed(&w.r, "E1")), "{:?}", s.notes);
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

/// S5.13 and S5.14: the enqueue is refused because the head moved, the pull request merged,
/// or it closed meanwhile: the read after it gives step 3's or step 7's ending.
#[test]
fn an_enqueue_refused_by_what_happened_meanwhile_ends_as_the_read_says() {
    let refusal = refused(1, "GraphQL: Head sha didn't match expected head sha");
    for (after, end) in [("moved", "fix"), ("merged", "accept"), ("closed", "fix")] {
        let w = world();
        let then = match after {
            "moved" => pr(&w.merge),
            "merged" => merged(&w.r, &w.merge),
            _ => set(pr(&w.r), "state", json!("CLOSED")),
        };
        let mut c = arms(&w, 0);
        c[0].1 = vec![ok(pr(&w.r)), ok(pr(&w.r)), ok(then)];
        c[3].1 = vec![refusal.clone()];
        let s = ship(&w, &[], &calls(&c));
        match end {
            "accept" => s.accepted(&w.merge),
            _ => s.fixed(if after == "moved" {
                "the branch changed after review"
            } else {
                "closed without a merge"
            }),
        }
    }
}

/// A1's step 8: the read after a failed enqueue shows nothing decisive, so the pass asks and
/// makes no second write.
#[test]
fn an_enqueue_that_fails_with_nothing_decisive_after_it_asks() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1 = vec![ok(pr(&w.r))];
    c[3].1 = vec![refused(1, "HTTP 502: Bad Gateway")];
    let s = ship(&w, &[], &calls(&c));
    s.marks(&["set"]);
    s.asked("the enqueue failed");
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

/// S8.4: a read after a failed enqueue is refused for the login.
#[test]
fn a_401_on_the_read_after_a_failed_enqueue_gives_the_claim_back() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        refused(1, "HTTP 401: Bad credentials"),
    ];
    c[3].1 = vec![refused(1, "HTTP 502: Bad Gateway")];
    let s = ship(&w, &[], &calls(&c));
    s.marks(&["set"]);
    s.released("refused gh's login");
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

/// The brief's step 5 ownership, turned around by case table 1r's A2: no clock decides it.
/// An entry gh's account made while the newest note is an arming for `R` is the script's.
#[test]
fn an_entry_gh_s_account_made_under_an_open_arming_note_is_the_scripts() {
    let w = world();
    let mine = set(pr(&w.r), "mergeQueueEntry", entry("E1", "shipper", &w.r));
    let c = [(READ, vec![ok(mine), ok(merged(&w.r, &w.merge))])];
    let s = ship(&w, &[arming(&w.r, "none")], &c);
    s.accepted(&w.merge);
}

#[test]
fn a_merge_whose_first_parent_is_off_the_base_branch_is_an_ask() {
    let w = world();
    let mut c = arms(&w, 0);
    let last = c[0].1.len() - 1;
    c[0].1[last] = ok(merged(&w.r, &w.side));
    ship(&w, &[], &calls(&c)).asked("its first parent is not on main");
}

#[test]
fn a_merge_whose_tree_is_not_the_reviewed_head_is_an_ask() {
    let w = world();
    let mut c = arms(&w, 0);
    let last = c[0].1.len() - 1;
    c[0].1[last] = ok(merged(&w.r, &w.other));
    ship(&w, &[], &calls(&c)).asked("its tree is not the reviewed head");
}

#[test]
fn a_merge_this_script_never_armed_is_an_ask() {
    let w = world();
    let c = [(READ, vec![ok(merged(&w.r, &w.merge))])];
    ship(&w, &[], &c).asked("no arming note");
}

/// S7.4: a fetch that fails is a merge that cannot be read yet, not one that differs, nor a
/// main that grants nothing.
#[test]
fn a_fetch_that_fails_once_is_read_again() {
    for what in ["refs/pull/7/head", "refs/heads/main"] {
        a_failed_fetch_is_made_again(what);
    }
}

fn a_failed_fetch_is_made_again(what: &str) {
    let w = world();
    fail_one_fetch(&w, what);
    let mut c = arms(&w, 0);
    c[0].1.push(ok(merged(&w.r, &w.merge)));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert!(w.path("fetched-once").exists(), "no fetch failed");
}

fn fail_one_fetch(w: &World, what: &str) {
    let git = sh(&w.checkout, &["--exec-path"]);
    let flaky = format!(
        "#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in *{what}*) f=1 ;; esac; done\nif [ -n \"$f\" ] && [ ! -e \"{0}\" ]; then : > \"{0}\"; echo 'fatal: unable to access origin' >&2; exit 128; fi\nexec \"{1}/git\" \"$@\"\n",
        w.path("fetched-once").display(),
        git
    );
    std::fs::create_dir_all(w.path("bin")).unwrap();
    executable(&w.path("bin/git"), &flaky);
}

#[test]
fn a_queue_failure_on_a_base_that_now_conflicts_is_a_conflict_at_once() {
    let w = world();
    let checks = json!([
        group_check("lint", "SUCCESS", true),
        group_check("optional", "FAILURE", false),
        group_failure("build", 8),
        group_check("slow", "TIMED_OUT", true),
        group_failure("test", 9),
    ]);
    let drop = set(
        group(&w.r, "M1", QUEUE, checks),
        "mergeable",
        json!("CONFLICTING"),
    );
    let mut c = arms(&w, 0);
    c[0].1 = vec![ok(pr(&w.r)), ok(pr(&w.r)), ok(drop)];
    let s = ship(&w, &[], &calls(&c));
    s.marks(&["set", "clear"]);
    s.finding(
        "conflict",
        "the merge with the base fails checks: build, test",
    );
    assert_eq!(writes(&w), [status(&w.r), enqueue(&w.r)]);
    assert_eq!(s.notes, [arming(&w.r, "none"), armed(&w.r, "E1")]);
}

/// The required summary points at its own job. The compiler ran in another job of that run.
#[test]
fn a_queue_compile_error_skips_the_second_entry_and_names_the_first_error() {
    for (log, error) in [
        (
            "test\tRun\terror: test failed\n\
             build\tCheck\t2026-01-01T00:00:00Z \x1b[1;31merror[E0308]\x1b[0m: mismatched types\n\
             build\tCheck\terror[E0425]: cannot find value\n\
             build\tCheck\terror: could not compile `app` (lib) due to 2 previous errors",
            "error[E0308]: mismatched types",
        ),
        (
            "lint\tClippy\t2026-01-01T00:00:00.1234567Z ^[[91merror^[[0m^[[1m: use of a disallowed method `std::process::Command::new`^[[0m\n\
             lint\tClippy\t2026-01-01T00:00:01.1234567Z ^[[91merror^[[0m: could not compile `app` (bin) due to 1 previous error",
            "error: use of a disallowed method `std::process::Command::new`",
        ),
        (
            "build\tUNKNOWN STEP\t2026-01-01T00:00:00Z printf '::error::install-action: %s'\n\
             build\tUNKNOWN STEP\t2026-01-01T00:00:01Z ^[[91merror[E0061]^[[0m^[[1m: missing argument^[[0m\n\
             build\tUNKNOWN STEP\t2026-01-01T00:00:02Z error: could not compile `app`",
            "error[E0061]: missing argument",
        ),
        (
            "error: unused import: `Read`\nerror: could not compile `app` (lib)",
            "error: unused import: `Read`",
        ),
        (
            "error: could not compile `app`",
            "error: could not compile `app`",
        ),
    ] {
        let w = world();
        let drop = broke(&w.r, "M1", "CI result", 8);
        let mut c = arms(&w, 0);
        c[0].1 = vec![
            ok(pr(&w.r)),
            ok(pr(&w.r)),
            ok(drop),
            ok(merged(&w.r, &w.merge)),
        ];
        c.push((FAILED_STEPS.to_owned(), vec![json!({"out": log})]));
        let s = ship(&w, &[], &calls(&c));
        s.finding(
            "conflict",
            &format!("the merge with the base fails checks: CI result: {error}"),
        );
        s.marks(&["set", "clear"]);
        assert_eq!(w.count(FAILED_STEPS), 1);
        assert_eq!(w.count(&enqueue(&w.r)), 1);
        assert_eq!(s.notes, [arming(&w.r, "none"), armed(&w.r, "E1")]);
    }
}

#[test]
fn a_queue_test_failure_or_an_unreadable_log_still_gets_one_more_entry() {
    for log in [
        Some(json!({"out": "test result: FAILED\nerror: test failed, to rerun pass --lib"})),
        Some(refused(1, "log unavailable")),
        None,
    ] {
        let w = world();
        let (check, told) = match log {
            Some(_) => (
                group_failure("test", 8),
                format!("test FAILURE at {}", first_run(8)),
            ),
            None => (
                group_check("test", "FAILURE", true),
                "test FAILURE".to_owned(),
            ),
        };
        let drop = ok(group(&w.r, "M1", QUEUE, json!([check])));
        let mut c = arms(&w, 0);
        c[0].1 = vec![drop.clone(), drop, ok(merged(&w.r, &w.merge))];
        c[3].1 = vec![entered("E2")];
        let reads = usize::from(log.is_some());
        if let Some(log) = log {
            c.push((FAILED_STEPS.to_owned(), vec![log]));
        }
        let s = ship(&w, &[arming(&w.r, "none"), armed(&w.r, "E1")], &calls(&c));
        s.accepted(&w.merge);
        assert_eq!(w.count(FAILED_STEPS), reads);
        assert_eq!(w.count(&enqueue(&w.r)), 1);
        assert_eq!(s.notes[0], again(&w.r, "M1", &told));
    }
}

/// The note names only the required checks that failed, each with where it ran when the forge
/// says.
#[test]
fn a_queue_failure_buys_one_more_entry_and_ships() {
    let w = world();
    let drop = || {
        let checks = json!([
            group_check("lint", "SUCCESS", true),
            group_check("optional", "FAILURE", false),
            group_failure("build", 8),
            group_check("slow", "TIMED_OUT", true),
            {"__typename": "StatusContext", "context": "ci", "state": "FAILURE",
                "targetUrl": "https://ci.example.invalid/o/r/builds/9", "isRequired": true},
            {"__typename": "StatusContext", "context": "bare", "state": "FAILURE",
                "targetUrl": null, "isRequired": true},
        ]);
        ok(group(&w.r, "M1", QUEUE, checks))
    };
    let mut c = arms(&w, 1);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        drop(),
        drop(),
        ok(queued(&w.r, "E2")),
        ok(merged(&w.r, &w.merge)),
    ];
    c[3].1 = vec![entered("E1"), entered("E2")];
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    let once = [status(&w.r), enqueue(&w.r)];
    assert_eq!(writes(&w), [once.clone(), once].concat());
    let told = format!(
        "build FAILURE at {}, ci FAILURE at https://ci.example.invalid/o/r/builds/9, bare FAILURE",
        first_run(8)
    );
    assert_eq!(
        s.notes,
        [
            arming(&w.r, "none"),
            armed(&w.r, "E1"),
            again(&w.r, "M1", &told),
            arming(&w.r, "M1"),
            armed(&w.r, "E2"),
        ]
    );
}

/// The head has one second entry in all, whatever the first drop was for: a check that fails
/// after it is a conflict naming the second run's checks, and a timeout after it is the ask.
#[test]
fn a_drop_after_the_second_entry_is_decided_by_its_own_checks() {
    let build = format!("build FAILURE at {}", first_run(8));
    for (first_failed, second_failed) in [(true, true), (false, true), (true, false)] {
        let w = world();
        let first = || match first_failed {
            true => ok(broke(&w.r, "M1", "build", 8)),
            false => ok(dropped(&w.r, "M1")),
        };
        let second = match second_failed {
            true => broke(&w.r, "M2", "lint", 9),
            false => dropped(&w.r, "M2"),
        };
        let mut c = arms(&w, 0);
        c[0].1 = vec![
            ok(pr(&w.r)),
            ok(pr(&w.r)),
            first(),
            first(),
            ok(queued(&w.r, "E2")),
            ok(second),
        ];
        c[3].1 = vec![entered("E1"), entered("E2")];
        let s = ship(&w, &[], &calls(&c));
        match second_failed {
            true => s.finding("conflict", "the merge with the base fails checks: lint"),
            false => s.asked(&format!(
                "dropped the pull request (failed_checks, by github-merge-queue; test TIMED_OUT) after dropping it once before (failed_checks, by github-merge-queue; {build})"
            )),
        }
        assert_eq!(w.count(&enqueue(&w.r)), 2);
        let bought = match first_failed {
            true => build.as_str(),
            false => "test TIMED_OUT",
        };
        assert_eq!(s.notes[2], again(&w.r, "M1", bought));
    }
}

/// The base comes to conflict once the entry is bought: a conflict, and no second entry.
#[test]
fn a_conflict_seen_after_the_entry_is_bought_enters_nothing() {
    let w = world();
    let drop = broke(&w.r, "M1", "build", 8);
    let mut c = arms(&w, 0);
    c[0].1 = vec![
        ok(set(drop.clone(), "mergeable", json!("UNKNOWN"))),
        ok(set(drop, "mergeable", json!("CONFLICTING"))),
    ];
    let s = ship(&w, &[arming(&w.r, "none"), armed(&w.r, "E1")], &calls(&c));
    s.finding("conflict", "the merge with the base fails checks: build");
    assert!(writes(&w).is_empty());
}

#[test]
fn a_queue_failure_on_the_final_read_after_an_interrupted_enqueue_decides_the_verdict() {
    let w = world();
    let drop = group(
        &w.r,
        "M1",
        QUEUE,
        json!([group_check("build", "FAILURE", true)]),
    );
    let c = [
        (READ, vec![ok(pr(&w.r)), ok(pr(&w.r)), ok(drop)]),
        (CHECKS, vec![status_failed("test")]),
    ];
    let s = ship(&w, &[arming(&w.r, "none")], &c);
    s.finding("conflict", "the merge with the base fails checks: build");
    assert!(s.notes.is_empty());
}

#[test]
fn queue_checks_on_later_pages_must_belong_to_the_same_removal() {
    for id in ["M1", "M2"] {
        let w = world();
        // The second entry is bought, so a failed check ends the gate.
        let notes = [
            arming(&w.r, "none"),
            again(&w.r, "M0", "test TIMED_OUT"),
            arming(&w.r, "M0"),
            armed(&w.r, "E2"),
        ];
        let mut first = group(
            &w.r,
            "M1",
            QUEUE,
            json!([group_check("build", "FAILURE", true)]),
        );
        let event = &mut first["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"][0];
        event["beforeCommit"]["statusCheckRollup"]["contexts"]["pageInfo"] =
            json!({"hasNextPage": true, "endCursor": "next"});
        let last = group(
            &w.r,
            id,
            QUEUE,
            json!([{
                "__typename": "StatusContext", "context": "lint", "state": "FAILURE", "isRequired": true
            }]),
        );
        let next = format!("{READ} -f cursor=next");
        let c = [
            (READ, vec![ok(first), ok(unexplained(&w.r, "M2"))]),
            (next.as_str(), vec![ok(last)]),
        ];
        let s = ship(&w, &notes, &c);
        assert_eq!(w.count(&next), 1);
        if id == "M1" {
            s.finding(
                "conflict",
                "the merge with the base fails checks: build, lint",
            );
        } else {
            s.asked("dropped the pull request (failed_checks, by github-merge-queue)");
            assert_eq!(w.count(READ), 2);
        }
    }
}

#[test]
fn a_queue_drop_without_a_known_required_failure_is_an_ask() {
    let late = || group_check("test", "TIMED_OUT", true);
    let status = json!({"__typename": "StatusContext", "context": "ci", "state": "ERROR",
        "isRequired": true});
    for checks in [
        json!([group_check("lint", "FAILURE", false)]),
        json!([group_check("lint", "TIMED_OUT", false)]),
        json!([group_check("", "FAILURE", true)]),
        json!([group_check("", "TIMED_OUT", true)]),
        json!([late(), group_check("", "FAILURE", true)]),
        json!([late(), group_check("build", "STARTUP_FAILURE", true)]),
        json!([late(), status]),
        json!([]),
        Value::Null,
    ] {
        let w = world();
        let pull = match checks.is_null() {
            false => group(&w.r, "M1", QUEUE, checks),
            true => unexplained(&w.r, "M1"),
        };
        let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
        let s = ship(&w, &notes, &[(READ, vec![ok(pull)])]);
        s.asked("dropped the pull request (failed_checks, by github-merge-queue)");
        assert!(writes(&w).is_empty());
    }
}

/// Words this script doesn't know buy nothing, whatever the checks show, and neither does a
/// late check when someone else took the entry out.
#[test]
fn a_drop_in_other_words_or_by_someone_else_buys_no_entry() {
    for (reason, actor) in [("queue_took_too_long", QUEUE), ("failed_checks", "someone")] {
        let w = world();
        let mut drop = group(
            &w.r,
            "M1",
            actor,
            json!([group_check("test", "TIMED_OUT", true)]),
        );
        drop["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"][0]["reason"] =
            json!(reason);
        let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
        let s = ship(&w, &notes, &[(READ, vec![ok(drop)])]);
        s.asked(&format!("({reason}, by {actor})"));
        assert!(writes(&w).is_empty());
    }
}

/// The check that ended the queue's run can be on any page of its checks.
#[test]
fn a_check_on_a_later_page_buys_one_more_entry() {
    let failed = format!("build FAILURE at {}", first_run(8));
    for (check, told) in [
        (group_check("test", "TIMED_OUT", true), "test TIMED_OUT"),
        (group_failure("build", 8), failed.as_str()),
    ] {
        let w = world();
        let page = |checks| group(&w.r, "M1", QUEUE, checks);
        let mut first = page(json!([group_check("lint", "SUCCESS", true)]));
        let event = &mut first["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"][0];
        event["beforeCommit"]["statusCheckRollup"]["contexts"]["pageInfo"] =
            json!({"hasNextPage": true, "endCursor": "next"});
        let next = format!("{READ} -f cursor=next");
        let mut c = arms(&w, 0);
        c[0].1 = vec![ok(first.clone()), ok(first), ok(merged(&w.r, &w.merge))];
        c.push((next, vec![ok(page(json!([check])))]));
        let s = ship(&w, &[arming(&w.r, "none"), armed(&w.r, "E1")], &calls(&c));
        s.accepted(&w.merge);
        assert_eq!(s.notes[0], again(&w.r, "M1", told));
    }
}

#[test]
fn a_queue_timeout_or_cancellation_buys_one_more_entry_and_ships() {
    for ended in ["TIMED_OUT", "CANCELLED"] {
        let w = world();
        let drop = || {
            let checks = json!([
                group_check("lint", "SUCCESS", true),
                group_check("optional", "FAILURE", false),
                group_check("test", ended, true),
            ]);
            ok(group(&w.r, "M1", QUEUE, checks))
        };
        let mut c = arms(&w, 1);
        c[0].1 = vec![
            ok(pr(&w.r)),
            ok(pr(&w.r)),
            drop(),
            drop(),
            ok(queued(&w.r, "E2")),
            ok(merged(&w.r, &w.merge)),
        ];
        c[3].1 = vec![entered("E1"), entered("E2")];
        let s = ship(&w, &[], &calls(&c));
        s.accepted(&w.merge);
        let once = [status(&w.r), enqueue(&w.r)];
        assert_eq!(writes(&w), [once.clone(), once].concat());
        assert_eq!(
            s.notes,
            [
                arming(&w.r, "none"),
                armed(&w.r, "E1"),
                again(&w.r, "M1", &format!("test {ended}")),
                arming(&w.r, "M1"),
                armed(&w.r, "E2"),
            ]
        );
    }
}

#[test]
fn a_second_drop_asks_naming_both_and_buys_no_third_entry() {
    for (second, says) in [
        (
            Some(json!([group_check("slow", "CANCELLED", true)])),
            "failed_checks, by github-merge-queue; slow CANCELLED",
        ),
        (None, "failed_checks, by github-merge-queue"),
    ] {
        let w = world();
        let last = match second {
            Some(checks) => group(&w.r, "M2", QUEUE, checks),
            None => unexplained(&w.r, "M2"),
        };
        let mut c = arms(&w, 0);
        c[0].1 = vec![
            ok(pr(&w.r)),
            ok(pr(&w.r)),
            ok(dropped(&w.r, "M1")),
            ok(dropped(&w.r, "M1")),
            ok(queued(&w.r, "E2")),
            ok(last),
        ];
        c[3].1 = vec![entered("E1"), entered("E2")];
        let s = ship(&w, &[], &calls(&c));
        s.asked(&format!(
            "dropped the pull request ({says}) after dropping it once before (failed_checks, by github-merge-queue; test TIMED_OUT)"
        ));
        assert_eq!(w.count(&enqueue(&w.r)), 2);
        let reason = s.report.1["reason"].as_str().unwrap();
        assert_eq!(s.notes.last().unwrap(), &format!("closed: {reason}"));
    }
}

/// A pass killed anywhere between the drop and the second entry's note is taken up by one
/// that makes that entry if it isn't made, and never another.
#[test]
fn a_pass_killed_around_the_second_entry_resumes_to_exactly_one() {
    // How many of the notes the killed pass wrote, and whether its enqueue went through.
    let kills = [(2, false), (3, false), (4, false), (4, true), (5, true)];
    for (failed, (wrote, made)) in [false, true]
        .into_iter()
        .flat_map(|f| kills.map(|k| (f, k)))
    {
        let w = world();
        let drop = |id| match failed {
            true => broke(&w.r, id, "build", 8),
            false => dropped(&w.r, id),
        };
        let told = match failed {
            true => format!("build FAILURE at {}", first_run(8)),
            false => "test TIMED_OUT".to_owned(),
        };
        let all = [
            arming(&w.r, "none"),
            armed(&w.r, "E1"),
            again(&w.r, "M1", &told),
            arming(&w.r, "M1"),
            armed(&w.r, "E2"),
        ];
        let case = format!("failed: {failed}, {wrote} notes, made: {made}");
        let live = || {
            let entry = entry("E2", "shipper", &w.r);
            ok(set(drop("M1"), "mergeQueueEntry", entry))
        };
        let mut c = arms(&w, 0);
        c[0].1 = match made {
            true => vec![live(), live(), ok(merged(&w.r, &w.merge))],
            false => vec![
                ok(drop("M1")),
                ok(drop("M1")),
                live(),
                ok(merged(&w.r, &w.merge)),
            ],
        };
        c[3].1 = vec![entered("E2")];
        let s = ship(&w, &all[..wrote], &calls(&c));
        s.accepted(&w.merge);
        assert_eq!(
            w.count(FAILED_STEPS),
            usize::from(failed && wrote == 2),
            "{case}"
        );
        assert_eq!(w.count(&enqueue(&w.r)), usize::from(!made), "{case}");
        let notes = [&all[..wrote], &s.notes[..]].concat();
        let bought: Vec<_> = (notes.iter())
            .filter(|n| n.starts_with("one more entry for "))
            .collect();
        assert_eq!(bought, [&all[2]], "{case}");

        // The second entry's own drop, seen by the next pass, enqueues nothing.
        std::fs::remove_dir_all(w.path("gh")).unwrap();
        let s = ship(&w, &notes, &[(READ, vec![ok(drop("M2"))])]);
        match failed {
            true => s.finding("conflict", "the merge with the base fails checks: build"),
            false => s.asked("after dropping it once before"),
        }
        assert!(writes(&w).is_empty(), "{case}");
    }
}

/// A read that lags, showing neither the removal bought for nor an entry, is waited out.
#[test]
fn a_bought_entry_waits_for_a_read_that_shows_its_removal() {
    let w = world();
    let notes = [arming(&w.r, "none"), again(&w.r, "M1", "test TIMED_OUT")];
    let mut c = arms(&w, 0);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(dropped(&w.r, "M1")),
        ok(dropped(&w.r, "M1")),
        ok(merged(&w.r, &w.merge)),
    ];
    let s = ship(&w, &notes, &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(s.notes, [arming(&w.r, "M1"), armed(&w.r, "E1")]);
}

/// The head moves between the entries: seen with the drop, on the read after the checks, or
/// only by the enqueue's own expected-head guard.
#[test]
fn a_head_moved_between_the_entries_is_a_fix_and_enters_nothing() {
    let moves = [(0, 0), (1, 0), (2, 1)];
    for (failed, (drops, enqueues)) in [false, true]
        .into_iter()
        .flat_map(|f| moves.map(|m| (f, m)))
    {
        let w = world();
        let drop = |head: &str| match failed {
            true => ok(broke(head, "M1", "build", 8)),
            false => ok(dropped(head, "M1")),
        };
        let mut c = arms(&w, 0);
        c[0].1 = vec![drop(&w.r); drops];
        c[0].1.push(drop(&w.merge));
        c[3].1 = vec![refused(
            1,
            "GraphQL: Head sha didn't match expected head sha",
        )];
        let s = ship(&w, &[arming(&w.r, "none"), armed(&w.r, "E1")], &calls(&c));
        s.fixed("the branch changed after review");
        assert_eq!(w.count(&enqueue(&w.r)), enqueues);
        assert!(!s.notes.iter().any(|n| n.starts_with("armed ")));
    }
}

/// The second enqueue fails and nothing accounts for it: an ask, and no third call.
#[test]
fn a_second_enqueue_that_fails_asks() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1 = vec![ok(dropped(&w.r, "M1"))];
    c[3].1 = vec![refused(1, "HTTP 502: Bad Gateway")];
    let s = ship(&w, &[arming(&w.r, "none"), armed(&w.r, "E1")], &calls(&c));
    s.asked("the enqueue failed");
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

/// A timeout drop only the pass's last read shows is named in its ask.
#[test]
fn a_timeout_drop_first_seen_on_the_last_read_is_asked_about_by_name() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(dropped(&w.r, "M1")),
    ];
    c[3].1 = vec![refused(1, "HTTP 502: Bad Gateway")];
    let s = ship(&w, &[], &calls(&c));
    s.asked("the enqueue failed");
    s.asked("(failed_checks, by github-merge-queue; test TIMED_OUT)");
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

/// A drop after step 4's re-run that no late check explains is the same ask.
#[test]
fn a_drop_after_the_rerun_is_an_ask() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(unexplained(&w.r, "M1")),
    ];
    c[1].1 = vec![timed_out(9), passed()];
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    c.push((RUN.to_owned(), vec![run_is("completed")]));
    let s = ship(&w, &[], &calls(&c));
    s.asked("(failed_checks, by github-merge-queue)");
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

/// The queue's removal reason is enough even if GitHub has not computed mergeability yet.
#[test]
fn a_queue_removal_for_a_conflict_reports_conflict() {
    for mergeable in ["CONFLICTING", "UNKNOWN"] {
        let w = world();
        let conflict = removed(&w.r, "M1", Some("merge_conflict"), QUEUE);
        let conflict = set(conflict, "mergeable", json!(mergeable));
        let mut c = arms(&w, 0);
        c[0].1 = vec![ok(pr(&w.r)), ok(pr(&w.r)), ok(conflict)];
        ship(&w, &[], &calls(&c)).finding("conflict", "conflicts with the base");
    }
}

/// S6.4: the queue removes a merged entry with the reason `merged` while the pull request can
/// still read open.
#[test]
fn a_removal_for_the_merge_waits_for_the_merged_state() {
    let w = world();
    let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
    let removal = removed(&w.r, "M1", Some("merged"), QUEUE);
    let c = [(READ, vec![ok(removal), ok(merged(&w.r, &w.merge))])];
    let s = ship(&w, &notes, &c);
    s.accepted(&w.merge);
}

/// S6.5: a removal the queue did not make, whatever its words, is never a late check.
#[test]
fn a_removal_by_a_person_is_an_ask_and_never_a_retry() {
    for reason in [None, Some("failed_checks")] {
        let w = world();
        let mut c = arms(&w, 0);
        let drop = match reason {
            Some(_) => group(
                &w.r,
                "M1",
                "someone",
                json!([group_check("test", "FAILURE", true)]),
            ),
            None => removed(&w.r, "M1", reason, "someone"),
        };
        c[0].1 = vec![ok(pr(&w.r)), ok(pr(&w.r)), ok(drop)];
        let s = ship(&w, &[], &calls(&c));
        s.asked(&format!(
            "({}, by someone)",
            reason.unwrap_or("no reason given")
        ));
        assert_eq!(w.count(&enqueue(&w.r)), 1, "{reason:?}");
    }
}

/// S6.6: a successor reads the script's own dequeue, made before a kill, as its own.
#[test]
fn the_scripts_own_dequeue_is_never_read_as_a_cancellation() {
    let w = world();
    let notes = [
        arming(&w.r, "none"),
        armed(&w.r, "E1"),
        "taking entry E1 out of the merge queue".to_owned(),
    ];
    let read = ok(removed(&w.r, "M1", None, "shipper"));
    let s = ship(&w, &notes, &[(READ, vec![read])]);
    s.marks(&["clear"]);
    s.asked("dropped the pull request (no reason given, by shipper)");
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

/// The ship gate as its card's view shows it: each note with the generation of the claim that
/// wrote it, and in its history an ask applied from each generation in `asked`.
fn gate(notes: &[(u64, String)], asked: &[u64]) -> Value {
    let mut v = view(CARD, "ship", ship_role(), &[], now());
    v["detail"]["notes"] = notes
        .iter()
        .map(|(g, n)| json!({"generation": g, "note": n}))
        .collect();
    let history = v["history"].as_array_mut().unwrap();
    history.extend(asked.iter().map(|g| {
        json!({"seq": 10 + g, "at": now(), "actor": "ship", "verb": "ask",
            "event": {"verb": "ask", "card": CARD, "generation": g, "reason": "r"},
            "receipt": {"kind": "asked", "card": CARD, "bug": format!("bug-{g}")},
            "opened": [format!("bug-{g}")]})
    }));
    v
}

/// A ship pass as the claim of generation 2, on a gate whose view is `gate`.
fn ship_gate(w: &World, gate: Value, calls: &[(&str, Vec<Value>)]) -> Shipped {
    ship_with(w, &[], calls, |api| {
        api.histories.push((CARD.to_owned(), gate));
        api.claim["generation"] = json!(2);
    })
}

const FAILED_GROUP: &str = "closed: the merge queue dropped the pull request (failed_checks, by github-merge-queue), and this script never enqueues a head twice";

/// S9.3: a gate resumed after an ask does not ask again for the drop it already reported.
#[test]
fn a_gate_resumed_after_an_ask_arms_afresh() {
    let w = world();
    let notes = [
        (1, arming(&w.r, "none")),
        (1, armed(&w.r, "E1")),
        (1, FAILED_GROUP.to_owned()),
    ];
    let mut c = arms(&w, 1);
    c[0].1 = vec![
        ok(dropped(&w.r, "M1")),
        ok(dropped(&w.r, "M1")),
        ok(queued(&w.r, "E2")),
        ok(merged(&w.r, &w.merge)),
    ];
    c[3].1 = vec![entered("E2")];
    let s = ship_gate(&w, gate(&notes, &[1]), &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(s.notes[0], arming(&w.r, "M1"));
}

#[test]
fn a_pass_after_a_killed_one_has_two_hours_of_its_own() {
    let w = world();
    let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
    let mut reads = vec![ok(queued(&w.r, "E1")); 3];
    reads.push(ok(merged(&w.r, &w.merge)));
    let s = ship(&w, &notes, &[(READ, reads)]);
    s.accepted(&w.merge);
    assert_eq!(w.count(READ), 4);
}

/// The read back still shows the entry, so the ask closes nothing: the next claim of the gate
/// watches it.
#[test]
fn time_running_out_takes_out_its_own_entry_and_asks() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.pop();
    c.push((DEQUEUE.to_owned(), vec![ok(json!({}))]));
    let s = ship(&w, &[], &calls(&c));
    s.marks(&["set"]);
    s.asked("two hours ran out");
    assert_eq!(w.count(DEQUEUE), 1);
    let reason = s.report.1["reason"].as_str().unwrap();
    assert!(
        reason.contains("took its entry E1 out of the queue"),
        "{reason}"
    );
    let closing = s.notes.iter().find(|n| n.starts_with("closed: "));
    assert_eq!(closing, None, "{:?}", s.notes);
}

/// S8.5: step 8's dequeue refused for the login.
#[test]
fn a_401_on_the_dequeue_when_time_runs_out_gives_the_claim_back() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.pop();
    c.push((
        DEQUEUE.to_owned(),
        vec![refused(1, "HTTP 401: Bad credentials")],
    ));
    let s = ship(&w, &[], &calls(&c));
    s.released("refused gh's login");
    let log = w.log("log");
    assert_eq!(
        log.last().map(String::as_str),
        Some(DEQUEUE),
        "a forge call after the refusal"
    );
}

#[test]
fn checks_still_running_when_time_runs_out_end_in_an_ask() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![check("IN_PROGRESS", "pending", 9)]),
    ];
    let s = ship(&w, &[], &c);
    s.asked("two hours ran out");
    #[cfg(debug_assertions)]
    assert_eq!(w.count(CHECKS), 120);
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

const REQUIRED: [&str; 5] = ["build", "lint", "test", "package", "CI result"];

fn protected(head: &str) -> Value {
    set(
        pr(head),
        "baseRef",
        json!({"branchProtectionRule": {"requiredStatusCheckContexts": REQUIRED},
               "refUpdateRule": {"requiredStatusCheckContexts": []}}),
    )
}

fn app_pull(pull: Value) -> Value {
    let base = json!({"branchProtectionRule": null,
                      "refUpdateRule": {"requiredStatusCheckContexts": ["test"]}});
    let mut pull = set(pull, "baseRef", base);
    pull["errors"] = json!([{
        "type": "FORBIDDEN", "message": "Resource not accessible by integration",
        "path": ["repository", "pullRequest", "baseRef", "branchProtectionRule"]
    }]);
    pull
}

fn partial(pull: Value) -> Value {
    json!({"code": 1, "err": "gh: Resource not accessible by integration", "out": pull.to_string()})
}

#[test]
fn an_app_queues_a_green_head_with_the_update_rule() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1[..2].fill(partial(app_pull(pr(&w.r))));
    c[0].1[2] = partial(app_pull(merged(&w.r, &w.merge)));
    ship(&w, &[], &calls(&c)).accepted(&w.merge);
    assert_eq!(writes(&w), [status(&w.r), enqueue(&w.r)]);
}

fn quality(last: Option<(&str, &str)>) -> Value {
    let job = |name: &str, state: &str, bucket: &str| json!({"name": name, "state": state, "bucket": bucket, "link": ""});
    let mut checks: Vec<_> = REQUIRED[..4]
        .iter()
        .map(|name| job(name, "SUCCESS", "pass"))
        .collect();
    if let Some((state, bucket)) = last {
        checks.push(job(REQUIRED[4], state, bucket));
    }
    ok(json!(checks))
}

#[test]
fn a_missing_required_check_must_appear_and_pass_before_enqueue() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1
        .splice(..2, std::iter::repeat_n(ok(protected(&w.r)), 4));
    c[1].1 = vec![
        quality(None),
        quality(Some(("IN_PROGRESS", "pending"))),
        quality(Some(("SUCCESS", "pass"))),
    ];
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(
        w.log("log"),
        [
            READ,
            RULES,
            CHECKS,
            READ,
            RULES,
            CHECKS,
            READ,
            RULES,
            CHECKS,
            READ,
            RULES,
            &status(&w.r),
            &enqueue(&w.r),
            READ
        ]
    );
}

#[test]
fn a_missing_required_check_is_named_when_time_runs_out() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1 = vec![ok(protected(&w.r))];
    c[1].1 = vec![quality(None)];
    let s = ship(&w, &[], &calls(&c));
    s.asked("two hours ran out");
    s.asked("CI result");
    assert!(w.count(CHECKS) > 1);
    assert!(writes(&w).is_empty());
}

fn validation_rules() -> Value {
    ok(json!([
        [{"type": "merge_queue"}],
        [{"type": "required_status_checks", "parameters": {
            "required_status_checks": [{"context": "ci / validate", "integration_id": 1}]
        }}]
    ]))
}

#[test]
fn a_ruleset_check_must_report_and_pass_before_enqueue() {
    let w = world();
    let mut c = arms(&w, 0);
    let base = json!({"branchProtectionRule": null, "refUpdateRule": null});
    let open = ok(set(pr(&w.r), "baseRef", base));
    c[0].1.splice(..2, std::iter::repeat_n(open, 3));
    c.push((RULES.to_owned(), vec![validation_rules()]));
    c[1].1 = vec![
        refused(1, "no required checks reported"),
        named_check("ci / validate", "SUCCESS", "pass", 9),
    ];
    ship(&w, &[], &calls(&c)).accepted(&w.merge);
    assert_eq!(
        w.log("log"),
        [
            READ,
            RULES,
            CHECKS,
            READ,
            RULES,
            CHECKS,
            READ,
            RULES,
            &status(&w.r),
            &enqueue(&w.r),
            READ
        ]
    );
}

#[test]
fn a_new_ruleset_before_enqueue_adds_to_branch_protection() {
    let w = world();
    let mut c = arms(&w, 0);
    let base = json!({"branchProtectionRule": {"requiredStatusCheckContexts": ["test"]}});
    let open = ok(set(pr(&w.r), "baseRef", base));
    c[0].1.splice(..2, std::iter::repeat_n(open, 5));
    c.push((RULES.to_owned(), vec![ok(json!([[]])), validation_rules()]));
    c[1].1 = vec![
        passed(),
        named_check("ci / validate", "SUCCESS", "pass", 9),
        ok(json!([
            {"name": "test", "state": "SUCCESS", "bucket": "pass", "link": ""},
            {"name": "ci / validate", "state": "SUCCESS", "bucket": "pass", "link": ""}
        ])),
    ];
    ship(&w, &[], &calls(&c)).accepted(&w.merge);
    let log = w.log("log");
    let before = log.iter().take_while(|l| **l != status(&w.r));
    assert_eq!(before.filter(|l| *l == CHECKS).count(), 3, "{log:?}");
    assert_eq!(writes(&w), [status(&w.r), enqueue(&w.r)]);
}

#[test]
fn unreadable_rules_on_the_base_branch_never_authorize_enqueue() {
    let w = world();
    let branch = "api repos/o/r/rules/branches/release%2Fnext --paginate --slurp";
    let open = set(pr(&w.r), "baseRefName", json!("release/next"));
    let incomplete = ok(json!([[{"type": "required_status_checks"}]]));
    let c = [
        (READ, vec![ok(open)]),
        (branch, vec![incomplete, refused(4, "login required")]),
    ];
    ship(&w, &[], &c).released("login required");
    assert_eq!(w.log("log"), [READ, branch, branch]);
}

#[test]
fn a_branch_with_no_required_checks_can_ship() {
    let w = world();
    let mut c = arms(&w, 0);
    let base = json!({"branchProtectionRule": null, "refUpdateRule": null});
    c[0].1[..2].fill(ok(set(pr(&w.r), "baseRef", base)));
    c[1].1 = vec![refused(1, "no required checks reported")];
    ship(&w, &[], &calls(&c)).accepted(&w.merge);
    assert_eq!(writes(&w), [status(&w.r), enqueue(&w.r)]);
}

#[test]
fn a_new_requirement_on_the_read_before_enqueue_waits_for_its_first_report() {
    let w = world();
    let mut c = arms(&w, 0);
    let base = json!({"branchProtectionRule": null,
                      "refUpdateRule": {"requiredStatusCheckContexts": ["test"]}});
    let updated = ok(set(pr(&w.r), "baseRef", base));
    c[0].1.splice(1..2, std::iter::repeat_n(updated, 4));
    c[1].1 = vec![
        refused(1, "no required checks reported"),
        ok(json!([])),
        passed(),
    ];
    ship(&w, &[], &calls(&c)).accepted(&w.merge);
    let log = w.log("log");
    let before = log.iter().take_while(|l| **l != enqueue(&w.r));
    assert_eq!(before.filter(|l| *l == CHECKS).count(), 3, "{log:?}");
    assert_eq!(writes(&w), [status(&w.r), enqueue(&w.r)]);
}

/// Review 2's S2: a closing note whose ask the API never applied (the pass killed between
/// them, or the ask refused) closes nothing. The next claim still sees the drop and files the
/// failed-ship bug, and arms nothing, the checks green or not.
#[test]
fn a_closing_note_whose_ask_never_landed_leaves_the_drop_open() {
    let w = world();
    let notes = [
        (1, arming(&w.r, "none")),
        (1, armed(&w.r, "E1")),
        (1, FAILED_GROUP.to_owned()),
    ];
    let mut c = arms(&w, 1);
    c[0].1 = vec![ok(unexplained(&w.r, "M1"))];
    let s = ship_gate(&w, gate(&notes, &[]), &calls(&c));
    s.asked("dropped the pull request (failed_checks");
    assert!(writes(&w).is_empty(), "{:?}", writes(&w));
}

/// S2 with the same words closing two claims: only the first one's ask was applied, so the
/// second claim's drop is still open, and it is asked about again.
#[test]
fn a_closing_note_counts_by_the_claim_whose_ask_was_applied() {
    let w = world();
    let notes = [
        (1, arming(&w.r, "none")),
        (1, armed(&w.r, "E1")),
        (1, FAILED_GROUP.to_owned()),
        (2, arming(&w.r, "M1")),
        (2, armed(&w.r, "E2")),
        (2, FAILED_GROUP.to_owned()),
    ];
    let mut c = arms(&w, 1);
    c[0].1 = vec![ok(unexplained(&w.r, "M2"))];
    let s = ship_gate(&w, gate(&notes, &[1]), &calls(&c));
    s.asked("dropped the pull request (failed_checks");
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

/// Review 2's S1: the entry a killed pass made before its "armed" note is recognised on a
/// moved head, and the dequeue fails. The "taking" note names it, so it stays the script's:
/// step 8 tries once more, and the ask names the live entry. Never a `fix` over it.
#[test]
fn an_entry_the_script_set_out_to_take_out_stays_its_own_when_the_dequeue_fails() {
    let w = world();
    let mine = set(
        pr(&w.merge),
        "mergeQueueEntry",
        entry("E1", "shipper", &w.r),
    );
    let c = [
        (READ, vec![ok(mine)]),
        (DEQUEUE, vec![refused(1, "HTTP 502: Bad Gateway")]),
    ];
    let s = ship(&w, &[arming(&w.r, "none")], &c);
    s.asked("could not take its entry E1 out of the queue");
    assert!(
        s.report.1["reason"]
            .as_str()
            .unwrap()
            .contains("queue entry E1")
    );
    assert_eq!(w.count(DEQUEUE), 2);
    assert!(
        s.notes
            .contains(&"taking entry E1 out of the merge queue".to_owned())
    );
}

/// S1, killed just after the "taking" note: the next pass reads that note as ownership.
#[test]
fn a_taking_note_left_by_a_killed_pass_names_the_scripts_entry() {
    let w = world();
    let notes = [
        arming(&w.r, "none"),
        "taking entry E1 out of the merge queue".to_owned(),
    ];
    let mine = set(
        pr(&w.merge),
        "mergeQueueEntry",
        entry("E1", "shipper", &w.r),
    );
    let c = [
        (READ, vec![ok(mine), ok(pr(&w.merge))]),
        (DEQUEUE, vec![ok(json!({}))]),
    ];
    let s = ship(&w, &notes, &c);
    s.fixed("took its entry E1 out of the queue");
    assert_eq!(w.count(DEQUEUE), 1);
}

/// S1's other ends: the dequeue's reply lost with the entry gone, and someone else's entry in
/// its place after it. Both are the moved head's `fix`, and the other entry is left.
#[test]
fn after_a_failed_dequeue_a_gone_or_foreign_entry_is_the_moved_heads_fix() {
    for foreign in [false, true] {
        let w = world();
        let then = match foreign {
            true => set(
                pr(&w.merge),
                "mergeQueueEntry",
                entry("E2", "someone", &w.merge),
            ),
            false => pr(&w.merge),
        };
        let mine = set(
            pr(&w.merge),
            "mergeQueueEntry",
            entry("E1", "shipper", &w.r),
        );
        let c = [
            (READ, vec![ok(mine), ok(then)]),
            (DEQUEUE, vec![refused(1, "HTTP 502: Bad Gateway")]),
        ];
        let s = ship(&w, &[arming(&w.r, "none")], &c);
        s.fixed("the branch changed after review");
        assert_eq!(w.count(DEQUEUE), 1);
    }
}

/// S1 in step 8: the enqueue's reply is lost, and step 8's read shows the entry on a moved
/// head. It is taken out after its note; that dequeue fails, and the read back still shows
/// it: an ask naming it, not a `fix`.
#[test]
fn step_8_keeps_the_entry_it_set_out_to_take_out() {
    let w = world();
    let mine = set(queued_by_app(&w.r), "headRefOid", json!(w.merge));
    let mut c = arms(&w, 0);
    c[0].1 = vec![ok(pr(&w.r)), ok(pr(&w.r)), ok(pr(&w.r)), ok(mine)];
    c[3].1 = vec![refused(1, "HTTP 502: Bad Gateway")];
    c.push((
        DEQUEUE.to_owned(),
        vec![refused(1, "HTTP 502: Bad Gateway")],
    ));
    let s = ship(&w, &[], &calls(&c));
    s.asked("could not take its entry E1 out of the queue");
    assert!(
        s.report.1["reason"]
            .as_str()
            .unwrap()
            .contains("queue entry E1")
    );
    assert_eq!((w.count(&enqueue(&w.r)), w.count(DEQUEUE)), (1, 1));
}

/// Review 2's S3: an enqueue's reply is lost, the read after it shows nothing, and the checks
/// would read pending then green. No ordinary wait accounts for the first enqueue: step 8
/// asks, with one enqueue in all.
#[test]
fn a_lost_enqueue_is_not_followed_by_a_second_however_the_checks_read() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1 = vec![ok(pr(&w.r))];
    c[1].1 = vec![passed(), check("IN_PROGRESS", "pending", 9), passed()];
    c[3].1 = vec![refused(1, "HTTP 502: Bad Gateway"), entered("E2")];
    let s = ship(&w, &[], &calls(&c));
    s.asked("the enqueue failed");
    assert_eq!(w.count(&enqueue(&w.r)), 1);
    assert_eq!(w.count(CHECKS), 1);
}

/// S3: a removal the read after a lost enqueue shows is evidence the enqueue landed, and it
/// is decided as any drop: a timeout buys the one more entry.
#[test]
fn a_lost_enqueue_accounted_for_by_its_timeout_drop_gets_one_more_entry() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(dropped(&w.r, "M1")),
        ok(dropped(&w.r, "M1")),
        ok(queued(&w.r, "E2")),
        ok(merged(&w.r, &w.merge)),
    ];
    c[3].1 = vec![refused(1, "HTTP 502: Bad Gateway"), entered("E2")];
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(&enqueue(&w.r)), 2);
    assert_eq!(
        s.notes,
        [
            arming(&w.r, "none"),
            again(&w.r, "M1", "test TIMED_OUT"),
            arming(&w.r, "M1"),
            armed(&w.r, "E2"),
        ]
    );
}

/// Review 2's S4: the read after green checks decides on all it holds. A conflict, a queue
/// turned off, a removal by a person, a moved head or someone's entry in it: no status, no
/// re-run and no enqueue, and the ending that read calls for.
#[test]
fn the_read_after_green_checks_decides_on_every_field() {
    for case in ["conflict", "no queue", "removal", "moved", "entry"] {
        let w = world();
        let then = match case {
            "conflict" => set(pr(&w.r), "mergeable", json!("CONFLICTING")),
            "no queue" => no_queue(pr(&w.r)),
            "removal" => removed(&w.r, "M9", None, "someone"),
            "moved" => pr(&w.merge),
            _ => set(pr(&w.r), "mergeQueueEntry", entry("E9", "someone", &w.r)),
        };
        let mut c = arms(&w, 0);
        c[0].1 = vec![ok(pr(&w.r)), ok(then)];
        let s = ship(&w, &[arming(&w.r, "none")], &calls(&c));
        match case {
            "conflict" => s.finding("conflict", "conflicts with the base"),
            "no queue" => s.waited_for_pull("to be merged by hand"),
            "removal" => s.asked("by someone"),
            "moved" => s.fixed("the branch changed after review"),
            _ => s.asked("which this script did not make"),
        }
        assert!(writes(&w).is_empty(), "{case}: {:?}", writes(&w));
    }
}

/// S4 and case table 1r's S8.3: step 8's read back after its dequeue decides too. A merge that
/// proves is accepted, one that differs is asked about with both commits, a close is a `fix`,
/// and a refused login gives the claim back; nothing is written after the dequeue.
#[test]
fn step_8s_read_after_its_dequeue_decides_on_every_field() {
    for case in ["merged", "differs", "closed", "login"] {
        let w = world();
        let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
        let moved = set(
            pr(&w.merge),
            "mergeQueueEntry",
            entry("E1", "shipper", &w.r),
        );
        let back = match case {
            "merged" => ok(merged(&w.r, &w.merge)),
            "differs" => ok(merged(&w.r, &w.other)),
            "closed" => ok(set(pr(&w.merge), "state", json!("CLOSED"))),
            _ => refused(1, "HTTP 401: Bad credentials"),
        };
        let c = [
            (
                READ,
                vec![ok(moved.clone()), ok(moved.clone()), ok(moved), back],
            ),
            (
                DEQUEUE,
                vec![refused(1, "HTTP 502: Bad Gateway"), ok(json!({}))],
            ),
        ];
        let s = ship(&w, &notes, &c);
        match case {
            "merged" => s.accepted(&w.merge),
            "differs" => s.asked("its tree is not the reviewed head"),
            "closed" => s.fixed("closed without a merge"),
            _ => s.released("refused gh's login"),
        }
        assert_eq!(writes(&w), [DEQUEUE, DEQUEUE], "{case}");
    }
}

/// A start on `lane` `ago` seconds back, with its launch.
fn start(seq: u64, lane: &str, ago: u64, launch: &str) -> Value {
    json!({"seq": seq, "at": now() - ago, "actor": "run", "verb": "start", "lane": lane,
        "launch": launch})
}

/// A claim from `launch`, of `card`.
fn claim(seq: u64, ago: u64, launch: &str, card: &str) -> Value {
    json!({"seq": seq, "at": now() - ago, "actor": "w", "verb": "claim",
        "event": {"verb": "claim", "lane": "build", "launch": launch},
        "receipt": {"kind": "claimed", "card": card, "generation": 1}})
}

fn fault(seq: u64, at: u64, lane: &str) -> Value {
    json!({"seq": seq, "at": at, "actor": "run", "verb": "file",
        "event": {"verb": "file", "reason": "r", "filing": {"kind": "fault", "lane": lane}}})
}

/// A write with no more to it than its verb, `ago` seconds back.
fn write(seq: u64, ago: u64, verb: &str) -> Value {
    json!({"seq": seq, "at": now() - ago, "actor": "w", "verb": verb})
}

/// Three starts on `build` long past their ten minutes that made no claim: a lane that will
/// not start.
fn dead_lane() -> Api {
    let mut api = Api::plain(json!({"lanes": [lane("build", &[], Some(1), 0, 3)]}));
    api.copy_age = None;
    api.events = (1..=3)
        .map(|n| json!({"seq": n, "at": 1, "actor": "run", "verb": "start", "lane": "build", "launch": format!("l{n}")}))
        .collect();
    api
}

fn posted(standin: &StandIn, end: &str) -> Vec<Value> {
    let requests = standin.requests();
    let posts = requests
        .iter()
        .filter(|r| r.method == "POST" && r.path.ends_with(end));
    posts
        .map(|r| serde_json::from_slice(&r.body).unwrap_or(Value::Null))
        .collect()
}

#[test]
fn only_a_confirmed_fault_exempts_the_lane_from_stalls() {
    let w = world();
    for refusal in [Some("no_such_lane"), Some("epoch_closed"), None] {
        let mut api = dead_lane();
        api.demand = json!({"lanes": [lane("build", &["old"], Some(1), 0, 3)]});
        api.unfaultable = refusal;
        let (standin, _) = serve(api, &w.path("tokens"));
        let out = run(&w, &standin.url, &["--no-ship"]);
        assert_eq!(
            out.status.success(),
            refusal != Some("epoch_closed"),
            "{:?}",
            text(&out)
        );
        assert_eq!(posted(&standin, "/faults").len(), 1);
        assert_eq!(
            posted(&standin, "/stalls").len(),
            usize::from(refusal.is_some()),
            "{refusal:?}"
        );
    }
}

#[test]
fn a_second_pass_makes_no_second_copy_and_files_no_second_fault() {
    let w = world();
    let (standin, _) = serve(dead_lane(), &w.path("tokens"));
    for _ in 0..2 {
        let out = run(&w, &standin.url, &[]);
        let (stdout, err) = text(&out);
        assert!(out.status.success(), "{err}");
        assert!(
            stdout.contains("no --worktree: the pass works no script lane"),
            "{stdout}"
        );
    }
    let counts = (
        posted(&standin, "/v1/copies").len(),
        posted(&standin, "/faults").len(),
    );
    assert_eq!(counts, (1, 1));
}

#[test]
fn a_fault_after_its_bug_card_shipped_waits_for_three_new_starts() {
    let w = world();
    let mut api = dead_lane();
    api.events.push(fault(4, 2, "build"));
    api.events.push(json!({"seq": 5, "at": 3, "actor": "run", "verb": "start", "lane": "build", "launch": "l5"}));
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(&w, &standin.url, &["--no-ship"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(posted(&standin, "/faults").is_empty());
}

/// Ft4, Ft5, Ft6 and Ft7: after the fault, only starts that had their ten minutes, in a row
/// back to the newest start that claimed, count.
#[test]
fn a_repaired_lane_is_faulted_only_by_three_new_starts_that_had_their_ten_minutes() {
    let cases: [(&[(u64, bool)], bool); 4] = [
        (&[(60, false), (60, false), (60, false)], false),
        (&[(1200, false), (60, false), (60, false)], false),
        (&[(1200, false), (1200, false), (1200, false)], true),
        (
            &[(1500, false), (1400, true), (1300, false), (1200, false)],
            false,
        ),
    ];
    for (starts, faulted) in cases {
        let w = world();
        let mut api = dead_lane();
        api.events.push(fault(4, 2, "build"));
        for (n, (ago, claimed)) in starts.iter().enumerate() {
            let launch = format!("n{n}");
            api.events
                .push(start(10 + n as u64, "build", *ago, &launch));
            if *claimed {
                api.events
                    .push(claim(20 + n as u64, ago - 5, &launch, "c9"));
            }
        }
        let (standin, _) = serve(api, &w.path("tokens"));
        assert!(run(&w, &standin.url, &["--no-ship"]).status.success());
        assert_eq!(
            posted(&standin, "/faults").len(),
            usize::from(faulted),
            "{starts:?}"
        );
    }
}

/// A worker that records its own start, with a work token, may find the lane empty: only the
/// loop's starts count, and the others do not end the walk, claimed or not.
#[test]
fn only_the_starts_the_loop_recorded_fault_a_lane() {
    let (looped, own, own_claimed) = (("run", false), ("builder", false), ("builder", true));
    let cases: [(&[(&str, bool)], bool); 6] = [
        (&[looped, looped, looped], true),
        (&[own, own, own, own], false),
        (&[own, looped, own, looped, own], false),
        (&[looped, own, looped, own, looped], true),
        (&[looped, looped, own_claimed, looped, own_claimed], true),
        (&[looped, looped, ("run", true), looped], false),
    ];
    for (starts, faulted) in cases {
        let w = world();
        let mut api = dead_lane();
        api.events.clear();
        for (n, (actor, claimed)) in starts.iter().enumerate() {
            let (seq, launch) = (1 + n as u64, format!("n{n}"));
            let mut event = start(seq, "build", 1200, &launch);
            event["actor"] = json!(actor);
            api.events.push(event);
            if *claimed {
                api.events.push(claim(20 + seq, 1195, &launch, "c9"));
            }
        }
        let (standin, _) = serve(api, &w.path("tokens"));
        let out = run(&w, &standin.url, &["--no-ship"]);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(
            posted(&standin, "/faults").len(),
            usize::from(faulted),
            "{starts:?}"
        );
    }
}

fn json_lines(out: &Output) -> Vec<Value> {
    assert!(out.status.success(), "{:?}", text(out));
    std::str::from_utf8(&out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{line:?}: {e}")))
        .collect()
}

#[test]
fn once_json_keeps_counts_and_receipts_in_order_without_a_checkout() {
    let w = world();
    for args in [&["--json"][..], &["--json", "--no-ship"]] {
        let mut api = dead_lane();
        api.demand = json!({"lanes": [lane("build", &[], Some(2), 0, 3),
            lane("review", &["card-3"], Some(1), 0, 0), lane("ship", &[CARD], Some(1), 0, 0)]});
        let (standin, _) = serve(api, &w.path("tokens"));
        let out = run(&w, &standin.url, args);
        let rows = json_lines(&out);
        assert_eq!(rows.len(), 6, "{rows:?}");
        assert_eq!(rows[0], json!({"lane":"build", "start":0, "cards":[]}));
        assert_eq!(
            rows[1],
            json!({"lane":"review", "start":1, "cards":["card-3"]})
        );
        assert_eq!(
            rows[2]["receipt"],
            json!({"kind":"filed", "bug":"bug-fault"})
        );
        // Both review and ship have a stalled card.
        for row in &rows[3..5] {
            assert_eq!(row["receipt"], json!({"kind":"filed", "bug":"bug-stall"}));
        }
        assert_eq!(rows[5]["copy"], "copy-1");
        assert!(rows[5]["at"].is_u64());
        let status = "no --worktree: the pass works no script lane";
        assert_eq!(text(&out).1.contains(status), !args.contains(&"--no-ship"));
        assert!(posted(&standin, "/lanes/ship/starts").is_empty());
        assert!(posted(&standin, "/lanes/ship/claims").is_empty());
    }
}

#[test]
fn once_json_sends_idle_and_full_ship_status_to_stderr() {
    let w = world();
    for (ship, status) in [
        (
            Some(lane("ship", &[], Some(1), 0, 0)),
            "ship: nothing claimable",
        ),
        (None, "ship: nothing claimable"),
        (
            Some(lane("ship", &[CARD], Some(0), 0, 0)),
            "ship: no room on the lane",
        ),
    ] {
        let mut lanes = vec![lane("build", &["c1"], Some(1), 0, 0)];
        lanes.extend(ship);
        let (standin, _) = serve(Api::plain(json!({"lanes": lanes})), &w.path("tokens"));
        let checkout = w.checkout.to_str().unwrap();
        let out = run(&w, &standin.url, &["--json", "--worktree", checkout]);
        assert_eq!(
            json_lines(&out),
            [json!({"lane":"build", "start":1, "cards":["c1"]})]
        );
        assert!(text(&out).1.contains(status), "{:?}", text(&out));
        let plain = run(&w, &standin.url, &["--worktree", checkout]);
        assert!(plain.status.success(), "{:?}", text(&plain));
        assert!(text(&plain).0.contains(status), "{:?}", text(&plain));
        assert!(posted(&standin, "/lanes/ship/starts").is_empty());
    }
}

#[test]
fn once_json_leaves_stdout_empty_after_a_capped_or_lost_claim() {
    let w = world();
    for (taken, status) in [
        (false, "ship: only cards at their attempt cap, filed bug-1"),
        (true, "ship: nothing claimable"),
    ] {
        let s = ship_args(
            &w,
            &[],
            &[],
            |api| {
                api.claim_taken = taken;
                api.claim = json!({"kind":"capped", "repeated":false, "bugs":["bug-1"]});
            },
            &["--json"],
        );
        assert!(json_lines(&s.out).is_empty());
        assert!(s.said().1.contains(status), "{:?}", s.said());
        assert!(s.requests.iter().any(|r| r.path.ends_with("/claims")));
        assert!(s.report.0.is_empty());
    }
}

#[test]
fn once_json_keeps_the_ship_receipt_after_the_copy() {
    let w = world();
    let s = ship_args(
        &w,
        &[],
        &calls(&arms(&w, 0)),
        |api| {
            api.demand = json!({"lanes": [lane("build", &["c1"], Some(1), 0, 0),
                lane("ship", &[CARD], Some(1), 0, 0)]});
            api.copy_age = None;
        },
        &["--json"],
    );
    s.accepted(&w.merge);
    let rows = json_lines(&s.out);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[0], json!({"lane":"build", "start":1, "cards":["c1"]}));
    assert_eq!(rows[1]["copy"], "copy-1");
    assert_eq!(
        rows[2]["receipt"],
        json!({"kind":"judged", "card":CARD, "verdict":"accept"})
    );
    let claim = s
        .requests
        .iter()
        .find(|r| r.path.ends_with("/claims"))
        .unwrap()
        .json();
    let launch = claim["launch"].as_str().unwrap();
    assert!(
        s.said()
            .1
            .contains(&format!("ship: claimed {CARD} as launch {launch}"))
    );
}

#[test]
fn with_no_ship_every_other_duty_runs_and_no_script_card_is_claimed() {
    let w = world();
    let mut api = dead_lane();
    api.demand = json!({"lanes": [lane("build", &["card-2"], Some(2), 0, 3),
        lane("review", &["card-3"], Some(1), 0, 0), lane("ship", &[CARD], Some(1), 0, 0)]});
    let (standin, _) = serve(api, &w.path("tokens"));
    let checkout = w.checkout.to_str().unwrap();
    let out = run(&w, &standin.url, &["--no-ship", "--checkout", checkout]);
    let (stdout, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert!(stdout.contains("build: start 1 for card-2"), "{stdout}");
    let seen: Vec<String> = standin
        .requests()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path.split('?').next().unwrap()))
        .collect();
    for want in [
        "GET /v1/epochs/demo/demand",
        "POST /v1/copies",
        "POST /v1/epochs/demo/lanes/build/faults",
        "POST /v1/epochs/demo/lanes/review/stalls",
    ] {
        assert!(seen.iter().any(|s| s == want), "no {want}: {seen:?}");
    }
    assert!(
        !seen.iter().any(|s| s.contains("/lanes/ship/starts")
            || s.contains("/lanes/ship/claims")
            || s.contains("/lanes/build/stalls")),
        "a script claim, or a stall on the lane this pass faulted: {seen:?}"
    );
}

#[test]
fn with_no_checkout_no_script_card_is_claimed() {
    let w = world();
    let (standin, _) = serve(Api::ship(&w.r, &[]), &w.path("tokens"));
    let out = run(&w, &standin.url, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("no --worktree"));
    assert!(
        !standin
            .requests()
            .iter()
            .any(|r| r.path.contains("/lanes/ship/"))
    );
}

/// Ln2: a claimable ship gate on a lane with no room left records no start.
#[test]
fn a_ship_gate_on_a_full_lane_records_no_start() {
    let w = world();
    let mut api = Api::ship(&w.r, &[]);
    api.demand = json!({"lanes": [lane("ship", &[CARD], Some(0), 0, 0)]});
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(
        &w,
        &standin.url,
        &["--checkout", w.checkout.to_str().unwrap()],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(posted(&standin, "/lanes/ship/starts").is_empty());
}

/// Dm6: with no events read, demand recommends no start and is named failed.
#[test]
fn one_failing_duty_does_not_stop_the_others() {
    let w = world();
    let mut api = dead_lane();
    api.demand = json!({"lanes": [lane("build", &["c1"], Some(1), 0, 3)]});
    let (standin, _) = serve(api, &w.path("tokens"));
    std::fs::remove_file(w.path("tokens/demo/@read.jwt")).unwrap();
    let out = run(&w, &standin.url, &[]);
    let (stdout, err) = text(&out);
    assert!(!out.status.success());
    assert!(
        err.contains("these failed: demand, faults, stalls"),
        "{err}"
    );
    assert!(stdout.contains("build: start 0"), "{stdout}");
    assert!(
        standin.requests().iter().any(|r| r.path == "/v1/copies"),
        "the copy did not run"
    );
}

#[test]
fn demand_names_each_model_lanes_starts_less_those_not_yet_claimed() {
    let w = world();
    let api = Api::plain(json!({"lanes": [
        lane("build", &["c1", "c2", "c3"], Some(2), 1, 0),
        lane("disputes", &["o1"], None, 0, 0),
        lane("ship", &[CARD], Some(1), 0, 0)]}));
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(&w, &standin.url, &["--no-ship"]);
    let (stdout, err) = text(&out);
    assert!(out.status.success(), "{err}");
    let starts: Vec<&str> = stdout.lines().filter(|l| l.contains(": start ")).collect();
    assert_eq!(starts, ["build: start 1 for c2"]);
}

/// Dm2, Dm3 and Dm4: never past six starts a lane in the last hour.
#[test]
fn demand_stays_under_the_hourly_ceiling() {
    let cases: [(&[u64], &[&str], u32, &str); 3] = [
        (
            &[3000, 2500, 2000, 1500, 1000, 60],
            &["c1"],
            1,
            "build: start 0 for ",
        ),
        (
            &[3000, 2500, 2000, 1500, 1000],
            &["c1", "c2", "c3"],
            3,
            "build: start 1 for c1",
        ),
        (
            &[3660, 2500, 2000, 1500, 1000, 60],
            &["c1"],
            1,
            "build: start 1 for c1",
        ),
    ];
    for (agos, claimable, left, want) in cases {
        let w = world();
        let mut api = Api::plain(json!({"lanes": [lane("build", claimable, Some(left), 0, 0)]}));
        api.events = agos
            .iter()
            .enumerate()
            .map(|(n, ago)| start(n as u64, "build", *ago, &format!("l{n}")))
            .collect();
        let (standin, _) = serve(api, &w.path("tokens"));
        let out = run(&w, &standin.url, &["--no-ship"]);
        let (stdout, err) = text(&out);
        assert!(out.status.success(), "{err}");
        assert!(
            stdout.lines().any(|l| l == want.trim_end() || l == want),
            "{agos:?}: {stdout}"
        );
    }
}

/// A day and more back.
const OLD: u64 = 2 * 24 * 60 * 60;

#[test]
fn a_recent_date_delays_only_its_own_stall() {
    let w = world();
    let now = time::OffsetDateTime::now_utc();
    for cards in [&["ready"][..], &["ready", "old"]] {
        let mut row = lane("build", cards, Some(1), 0, 0);
        row["outside"] = json!({"ready": [
            {"after": stamp(now - time::Duration::minutes(1)), "met": true},
            {"after": stamp(now - time::Duration::hours(36)), "met": true}
        ]});
        let mut api = Api::plain(json!({"lanes": [row]}));
        api.events = vec![write(1, OLD, "create")];
        let (standin, _) = serve(api, &w.path("tokens"));
        let out = run(&w, &standin.url, &["--no-ship"]);
        let (stdout, err) = text(&out);
        assert!(out.status.success(), "{err}");
        assert!(stdout.contains("build: start 1 for ready"), "{stdout}");
        let stalled: Vec<_> = posted(&standin, "/stalls")
            .into_iter()
            .map(|body| body["card"].clone())
            .collect();
        assert_eq!(stalled, &cards[1..]);
    }
}

#[test]
fn a_stall_names_the_latest_date_lease_end_or_write() {
    let w = world();
    let at = now() - OLD;
    let date =
        |second: u64| stamp(time::OffsetDateTime::from_unix_timestamp(second as i64).unwrap());
    for (after, lease, write_at) in [(3, 2, 1), (2, 3, 1), (1, 2, 3)] {
        let mut row = lane("build", &["held"], Some(1), 0, 0);
        row["outside"] = json!({"held": [{"after": date(at + after), "met": true}]});
        let mut api = Api::plain(json!({"lanes": [row]}));
        api.events = vec![claim(1, OLD + 60, "l1", "held"), write(2, OLD, "edit")];
        api.events[1]["at"] = json!(at + write_at);
        let mut held = lapsed("held", OLD);
        held["detail"]["standing"]["lease_until"] = json!(at + lease);
        api.histories.push(("held".to_owned(), held));
        let (standin, _) = serve(api, &w.path("tokens"));
        let out = run(&w, &standin.url, &["--no-ship"]);
        assert!(out.status.success(), "{:?}", text(&out));
        let stalls = posted(&standin, "/stalls");
        assert_eq!(stalls.len(), 1);
        assert!(
            stalls[0]["reason"]
                .as_str()
                .unwrap()
                .contains(&date(at + 3)),
            "{stalls:?}"
        );
    }
}

#[test]
fn a_quiet_pass_files_only_the_first_stall_on_each_lane() {
    let w = world();
    let mut api = Api::plain(json!({"lanes": [
        lane("build", &["a", "b", "c"], Some(3), 0, 0),
        lane("review", &["d", "e", "f"], Some(3), 0, 0),
    ]}));
    api.events = vec![write(1, OLD, "create")];
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(&w, &standin.url, &["--no-ship"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let stalls = posted(&standin, "/stalls");
    assert_eq!(stalls.len(), 2, "{stalls:?}");
    assert_eq!(stalls[0]["card"], "a");
    assert_eq!(stalls[1]["card"], "d");
}

#[test]
fn a_stall_is_a_card_claimable_in_an_epoch_with_no_write_for_a_day() {
    let w = world();
    let mut api = Api::plain(json!({"lanes": [lane("build", &["pending", "old"], Some(3), 0, 0)]}));
    api.events = vec![write(1, OLD, "create"), start(2, "build", 60, "l1")];
    let (standin, _) = serve(api, &w.path("tokens"));
    for _ in 0..2 {
        assert!(run(&w, &standin.url, &["--no-ship"]).status.success());
    }
    let stalls = posted(&standin, "/stalls");
    assert_eq!(stalls.len(), 2, "{stalls:?}");
    assert_eq!(stalls[0], stalls[1], "a second pass sends another stall");
    assert_eq!(stalls[0]["card"], "old");
}

/// St3 to St7: a card freed today by a write that names neither it nor what it relies on (a
/// fault's card shipping, a bug card on it, a child in front, a card it relies on shipping
/// through its gate, a `fix` verdict) is no stall.
#[test]
fn a_card_freed_by_any_write_today_is_no_stall() {
    for verb in ["submit", "verdict", "file", "edit", "release"] {
        let w = world();
        let mut api = Api::plain(json!({"lanes": [lane("build", &["old"], Some(1), 0, 0)]}));
        let history = view("old", "build", work_role(&[]), &[], 1);
        api.histories.push(("old".to_owned(), history));
        api.events = vec![fault(1, 2, "build"), write(2, 60, verb)];
        let (standin, _) = serve(api, &w.path("tokens"));
        assert!(run(&w, &standin.url, &["--no-ship"]).status.success());
        assert!(posted(&standin, "/stalls").is_empty(), "{verb}");
    }
}

/// St8: a card held under a lease that ran out has been claimable since the lease's end.
#[test]
fn a_lapsed_lease_starts_the_stall_clock_at_its_end() {
    for (lease_ago, stalled) in [(3 * 60 * 60, false), (OLD, true)] {
        let w = world();
        let mut api = Api::plain(json!({"lanes": [lane("build", &["held"], Some(1), 0, 0)]}));
        let mut held = view("held", "build", work_role(&[]), &[], 1);
        held["detail"]["standing"] = json!({"kind": "working", "claim": "claim-1", "generation": 1, "cut": false,
            "launch": "l1", "lease_until": now() - lease_ago});
        api.histories.push(("held".to_owned(), held));
        api.events = vec![claim(1, OLD + 60, "l1", "held")];
        let (standin, _) = serve(api, &w.path("tokens"));
        assert!(run(&w, &standin.url, &["--no-ship"]).status.success());
        assert_eq!(
            posted(&standin, "/stalls").len(),
            usize::from(stalled),
            "{lease_ago}"
        );
    }
}

/// St9: one card's refused stall does not hide the next.
#[test]
fn a_refused_stall_does_not_stop_the_next() {
    let w = world();
    let mut api = Api::plain(json!({"lanes": [lane("build", &["a", "b", "c"], Some(3), 0, 0)]}));
    api.events = vec![write(1, OLD, "create")];
    api.unstallable = Some("a".to_owned());
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(&w, &standin.url, &["--no-ship"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let cards: Vec<Value> = posted(&standin, "/stalls")
        .iter()
        .map(|s| s["card"].clone())
        .collect();
    assert_eq!(cards, [json!("a"), json!("b")]);
}

/// A card held under a lease that ended `ago` seconds back, on `build`.
fn lapsed(card: &str, ago: u64) -> Value {
    let mut held = view(card, "build", work_role(&[]), &[], 1);
    held["detail"]["standing"] = json!({"kind": "working", "claim": "claim-1", "generation": 1, "cut": false,
        "launch": "l1", "lease_until": now() - ago});
    held
}

/// D1: the service keeps an id in the spelling it was given and compares ids without ASCII
/// case, so starts on `BUILD` count against `build`'s hourly ceiling, and a lane spelt `build-2`
/// does not.
#[test]
fn starts_spelt_in_another_case_count_against_the_hourly_ceiling() {
    for (spelt, want) in [
        (["BUILD", "Build"], "build: start 0 for "),
        (["build-2", "builds"], "build: start 1 for c1"),
    ] {
        let w = world();
        let mut api = Api::plain(json!({"lanes": [lane("build", &["c1"], Some(1), 0, 0)]}));
        api.events = (0..6)
            .map(|n| start(n, spelt[n as usize % 2], 60 * (n + 1), &format!("l{n}")))
            .collect();
        let (standin, _) = serve(api, &w.path("tokens"));
        let out = run(&w, &standin.url, &["--no-ship"]);
        let (stdout, err) = text(&out);
        assert!(out.status.success(), "{err}");
        assert!(
            stdout.lines().any(|l| l == want.trim_end() || l == want),
            "{spelt:?}: {stdout}"
        );
    }
}

/// D1: a claim whose launch is spelt otherwise than its start ends the walk, a fault filed on
/// `BUILD` answers `build`'s starts, and the script lane spelt `SHIP` is still the script lane.
#[test]
fn launches_lanes_and_cards_are_joined_as_the_service_compares_them() {
    let w = world();
    let mut api = dead_lane();
    api.events.push(claim(4, 1, "L3", "c9"));
    let (standin, _) = serve(api, &w.path("tokens"));
    assert!(run(&w, &standin.url, &["--no-ship"]).status.success());
    assert!(posted(&standin, "/faults").is_empty(), "a claimed start");
    let mut api = dead_lane();
    api.events.push(fault(4, 2, "BUILD"));
    api.demand = json!({"lanes": [lane("build", &[], Some(1), 0, 0),
        lane("SHIP", &[CARD], Some(1), 0, 0)]});
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(&w, &standin.url, &["--no-ship"]);
    assert!(posted(&standin, "/faults").is_empty(), "a fault on BUILD");
    assert!(!text(&out).0.contains("SHIP: start"), "{:?}", text(&out));
    let mut api = Api::plain(json!({"lanes": [lane("build", &["held"], Some(1), 0, 0)]}));
    api.histories
        .push(("held".to_owned(), lapsed("held", 3 * 60 * 60)));
    api.events = vec![claim(1, OLD + 60, "l1", "HELD")];
    let (standin, _) = serve(api, &w.path("tokens"));
    assert!(run(&w, &standin.url, &["--no-ship"]).status.success());
    assert!(
        posted(&standin, "/stalls").is_empty(),
        "a lease three hours gone"
    );
}

/// D4: a held card whose own history, read after the events, shows a write today (a claim and
/// a release since) is no stall; one whose newest write is old is.
#[test]
fn a_write_in_the_cards_own_history_holds_its_stall_back() {
    for (ago, stalled) in [(60, false), (OLD, true)] {
        let w = world();
        let mut api = Api::plain(json!({"lanes": [lane("build", &["held"], Some(1), 0, 0)]}));
        let mut held = view("held", "build", work_role(&[]), &[], 1);
        held["history"] = json!([
            write(1, OLD + 120, "create"),
            claim(2, ago + 30, "l2", "held"),
            write(3, ago, "release")
        ]);
        api.histories.push(("held".to_owned(), held));
        api.events = vec![claim(1, OLD + 60, "l1", "held")];
        let (standin, _) = serve(api, &w.path("tokens"));
        assert!(run(&w, &standin.url, &["--no-ship"]).status.success());
        assert_eq!(
            posted(&standin, "/stalls").len(),
            usize::from(stalled),
            "{ago}"
        );
    }
}

/// D3: each card read loads the read token as it is then, so one renewed between two reads,
/// the old one expired, is the one the second read sends.
#[test]
fn a_read_token_renewed_between_two_card_reads_is_the_one_sent() {
    let w = world();
    let mut api = Api::plain(json!({"lanes": [lane("build", &["a", "b", "c"], Some(3), 0, 0)]}));
    api.histories = vec![
        ("a".to_owned(), lapsed("a", 60)),
        ("b".to_owned(), lapsed("b", OLD)),
    ];
    api.events = vec![claim(1, OLD + 60, "l1", "a"), claim(2, OLD + 60, "l2", "b")];
    let (standin, state) = serve(api, &w.path("tokens"));
    let file = w.path("tokens/demo/@read.jwt");
    let old = std::fs::read_to_string(&file).unwrap();
    let key = w.path("tokens/signing.pem");
    let args = [
        "--epoch",
        "demo",
        "token",
        "mint",
        "--template",
        "reader",
        "--for",
        "2h",
        "--key",
    ];
    let out = cm(
        "http://127.0.0.1:1",
        &w.path("tokens"),
        &[&args[..], &[key.to_str().unwrap()]].concat(),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let new = std::fs::read_to_string(&file).unwrap();
    assert_ne!(old, new);
    std::fs::write(&file, &old).unwrap();
    state.lock().unwrap().renewal = Some((file, format!("Bearer {}", old.trim()), new));
    let out = run(&w, &standin.url, &["--no-ship"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let stalls = posted(&standin, "/stalls");
    assert_eq!(stalls.len(), 1, "{stalls:?}");
    assert_eq!(stalls[0]["card"], "b");
}

/// D2: a refusal about the whole epoch fails the duty and the pass, the other duties still
/// running; one about one lane or card leaves the duty to go on.
#[test]
fn a_refusal_for_the_epoch_fails_the_duty_and_one_for_a_card_does_not() {
    let w = world();
    let mut api = dead_lane();
    api.unfaultable = Some("epoch_closed");
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(&w, &standin.url, &["--no-ship"]);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("these failed: faults\n"),
        "{:?}",
        text(&out)
    );
    assert!(standin.requests().iter().any(|r| r.path == "/v1/copies"));
    let mut api = dead_lane();
    api.unfaultable = Some("no_such_lane");
    let (standin, _) = serve(api, &w.path("tokens"));
    assert!(run(&w, &standin.url, &["--no-ship"]).status.success());
    let mut api = Api::plain(json!({"lanes": [lane("build", &["gone", "held"], Some(2), 0, 0)]}));
    api.histories = vec![
        ("gone".to_owned(), Value::Null),
        ("held".to_owned(), lapsed("held", OLD)),
    ];
    api.events = vec![
        claim(1, OLD + 60, "l1", "gone"),
        claim(2, OLD + 60, "l2", "held"),
    ];
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(&w, &standin.url, &["--no-ship"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let cards: Vec<Value> = posted(&standin, "/stalls")
        .iter()
        .map(|s| s["card"].clone())
        .collect();
    assert_eq!(cards, [json!("held")]);
}

#[test]
fn once_json_and_spend_attempts_help_describe_their_formats() {
    for (args, format) in [
        (&["run", "--help"][..], "one JSON object per line"),
        (&["spend", "attempts", "--help"][..], "JSON array"),
    ] {
        let out = cm_command().args(args).output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let help = text(&out)
            .0
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(help.contains(format), "{help}");
        assert!(help.contains("--json Print results as JSON"), "{help}");
    }
}

#[test]
fn the_help_says_the_pass_can_wait_two_hours() {
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .args(["run", "--help"])
        .output()
        .unwrap();
    let help = text(&out).0;
    assert!(
        help.contains("two hours") && help.contains("background"),
        "{help}"
    );
}

/// Review 5's R5-2. Time runs out with `E1` in the queue and step 8's dequeue fails, so the
/// ask leaves `E1` live; the gate is resumed. Whether the resumed pass first sees `E1` live or
/// already dropped, the queue's `failed_checks` drop of the script's own entry is an ask that
/// names it, and never a second entry, though the head's checks are green.
#[test]
fn a_resumed_gate_asks_when_the_entry_a_failed_dequeue_left_is_dropped() {
    for first in [true, false] {
        let w = world();
        let mut c = arms(&w, 1);
        c[0].1.pop();
        c.push((
            DEQUEUE.to_owned(),
            vec![refused(1, "HTTP 502: Bad Gateway")],
        ));
        let s = ship(&w, &[], &calls(&c));
        s.asked("could not take its entry E1 out of the queue");
        let notes: Vec<(u64, String)> = s.notes.into_iter().map(|n| (1, n)).collect();
        std::fs::remove_dir_all(w.path("gh")).unwrap();
        let mut reads = vec![ok(unexplained(&w.r, "M1"))];
        if first {
            reads.insert(0, ok(queued(&w.r, "E1")));
        }
        let (status, enqueue) = (status(&w.r), enqueue(&w.r));
        let c = [
            (READ, reads),
            (CHECKS, vec![passed()]),
            (status.as_str(), vec![ok(json!({}))]),
            (enqueue.as_str(), vec![entered("E2")]),
        ];
        let s = ship_gate(&w, gate(&notes, &[1]), &c);
        s.asked("dropped the pull request (failed_checks, by github-merge-queue)");
        assert_eq!(w.count(&enqueue), 0, "live first: {first}");
    }
}

/// Review 5's R5-3: one required job timed out while another is still running. The forge
/// refuses a re-run of a run in progress, so the retry note and the re-run wait until no
/// required job is pending.
#[test]
fn a_timed_out_check_is_rerun_only_once_no_required_job_is_pending() {
    let w = world();
    let job = |name: &str, state: &str, bucket: &str, job: u32| {
        json!({"name": name, "state": state, "bucket": bucket,
            "link": format!("https://forge.example.invalid/o/r/actions/runs/123/job/{job}")})
    };
    let late = job("test", "TIMED_OUT", "fail", 9);
    let mut c = arms(&w, 1);
    c[0].1
        .splice(0..0, [ok(pr(&w.r)), ok(pr(&w.r)), ok(pr(&w.r))]);
    c[1].1 = vec![
        ok(json!([late, job("lint", "IN_PROGRESS", "pending", 10)])),
        ok(json!([late, job("lint", "SUCCESS", "pass", 10)])),
        passed(),
    ];
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    c.push((RUN.to_owned(), vec![run_is("completed")]));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    let log = w.log("log");
    let rerun = log.iter().position(|l| l == RERUN);
    let done = log.iter().enumerate().filter(|(_, l)| *l == CHECKS).nth(1);
    assert!(
        rerun
            .zip(done)
            .is_some_and(|(rerun, (done, _))| rerun > done),
        "re-ran while a required job was pending: {log:?}"
    );
}

/// Class H, the forge: `gh` answering the required checks as arrays in place of objects reads
/// as no answer, so nothing is armed on it, and the two hours end in an ask that says why.
#[test]
fn a_forge_answer_with_an_array_for_an_object_reads_as_no_answer() {
    let w = world();
    let link = "https://forge.example.invalid/o/r/actions/runs/123/job/9";
    let mut c = arms(&w, 1);
    c[0].1 = vec![ok(pr(&w.r))];
    c[1].1 = vec![ok(json!([["test", "SUCCESS", "pass", link]]))];
    let s = ship(&w, &[], &calls(&c));
    s.asked("gh pr checks answered what does not read: $[0] is an array where an object belongs");
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

/// Review 7's R7-1, the forge: serde reads a one-key object holding `null` as the unit variant
/// it names, so a resumed pass whose read gives the state `{"MERGED":null}` read it as merged
/// and accepted. It does not write back as given, so it is no answer: nothing is accepted or
/// armed on it, and the two hours end in an ask that says why.
#[test]
fn a_forge_answer_with_a_word_written_as_an_object_reads_as_no_answer() {
    let w = world();
    let mut c = arms(&w, 1);
    let state = json!({"MERGED": null});
    c[0].1 = vec![ok(set(merged(&w.r, &w.merge), "state", state))];
    let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
    let s = ship(&w, &notes, &calls(&c));
    s.asked("$.data.repository.pullRequest.state is an object where a string belongs");
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

/// The forge's answers are GitHub's, which may carry keys cm does not ask for, as GraphQL's
/// top-level `extensions`: those are skipped, and every key cm reads still writes back.
#[test]
fn a_forge_answer_with_keys_cm_does_not_read_is_read() {
    let w = world();
    let mut c = arms(&w, 2);
    let mut read = set(
        merged(&w.r, &w.merge),
        "updatedAt",
        json!("2026-12-09T00:00:00Z"),
    );
    read["extensions"] = json!({"warnings": []});
    *c[0].1.last_mut().unwrap() = ok(read);
    ship(&w, &[], &calls(&c)).accepted(&w.merge);
}

/// Review 6's R6-2. The enqueue's reply is lost and no read in the pass shows an entry, so
/// step 8 asks; that read settles nothing, and the arming note stays open. The entry then
/// shows and the queue drops it. Whether the resumed gate first sees it live or already
/// dropped, the drop is an ask naming `failed_checks`, and nothing is enqueued again.
#[test]
fn a_lost_enqueue_whose_entry_shows_after_the_ask_is_asked_about_when_dropped() {
    for first in [true, false] {
        let w = world();
        let mut c = arms(&w, 0);
        c[0].1 = vec![ok(pr(&w.r))];
        c[3].1 = vec![refused(1, "HTTP 502: Bad Gateway")];
        let s = ship(&w, &[], &calls(&c));
        s.asked("the enqueue failed");
        let notes: Vec<(u64, String)> = s.notes.iter().map(|n| (1, n.clone())).collect();
        std::fs::remove_dir_all(w.path("gh")).unwrap();
        let mut c = arms(&w, 0);
        c[0].1 = vec![ok(unexplained(&w.r, "M1"))];
        if first {
            c[0].1.insert(0, ok(queued(&w.r, "E1")));
        }
        c[3].1 = vec![entered("E2")];
        let again = ship_gate(&w, gate(&notes, &[1]), &calls(&c));
        again.asked("dropped the pull request (failed_checks, by github-merge-queue)");
        assert_eq!(w.count(&enqueue(&w.r)), 0, "live first: {first}");
        assert_eq!(s.notes, [arming(&w.r, "none")], "live first: {first}");
    }
}

/// R6-2 at step 4: a killed pass's arming note has no entry, removal or merge to answer it,
/// and the required check now fails. The ask leaves that note open, so the entry it may have
/// made, dropped before the next claim, is still asked about and never armed past.
#[test]
fn a_failed_check_under_an_unanswered_arming_note_leaves_it_open() {
    let w = world();
    let killed = [arming(&w.r, "none")];
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![status_failed("test")]),
    ];
    let s = ship(&w, &killed, &c);
    s.asked("the required check test");
    assert_eq!(w.log("log"), [READ, RULES, CHECKS, READ, RULES, READ]);
    assert!(s.notes.is_empty());
    let notes: Vec<(u64, String)> = killed
        .iter()
        .chain(&s.notes)
        .map(|n| (1, n.clone()))
        .collect();
    std::fs::remove_dir_all(w.path("gh")).unwrap();
    let mut c = arms(&w, 0);
    c[0].1 = vec![ok(unexplained(&w.r, "M1"))];
    c[3].1 = vec![entered("E2")];
    let again = ship_gate(&w, gate(&notes, &[1]), &calls(&c));
    again.asked("dropped the pull request (failed_checks, by github-merge-queue)");
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

/// R6-2's one notion in ownership: a retry note written after an arming note names no entry,
/// so an entry gh's account made under that arming note is still the script's.
#[test]
fn an_entry_made_under_an_arming_note_a_retry_note_follows_is_the_scripts() {
    let w = world();
    let notes = [
        arming(&w.r, "none"),
        format!("retry used for {}: rerun of runs 123, jobs 9", w.r),
    ];
    let mine = set(pr(&w.r), "mergeQueueEntry", entry("E1", "shipper", &w.r));
    let c = [(READ, vec![ok(mine), ok(merged(&w.r, &w.merge))])];
    let s = ship(&w, &notes, &c);
    s.accepted(&w.merge);
    assert_eq!(s.notes, [armed(&w.r, "E1")]);
}

/// Review 6's R6-3: the required checks show only `test`, timed out, while an optional job of
/// the same run is still going. The forge refuses a re-run of a run in progress, so the retry
/// note and the re-run wait until the run itself reads `completed`.
#[test]
fn a_timed_out_check_is_rerun_only_once_its_run_has_completed() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.splice(0..0, std::iter::repeat_n(ok(pr(&w.r)), 4));
    c[1].1 = vec![timed_out(9), timed_out(9), passed()];
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    c.push((
        RUN.to_owned(),
        vec![run_is("in_progress"), run_is("completed")],
    ));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    let log = w.log("log");
    let rerun = log.iter().position(|l| l == RERUN);
    let done = log.iter().enumerate().filter(|(_, l)| *l == RUN).nth(1);
    assert!(
        rerun
            .zip(done)
            .is_some_and(|(rerun, (done, _))| rerun > done),
        "re-ran a run still in progress: {log:?}"
    );
    assert_eq!(w.count(RERUN), 1);
    let noted = s
        .notes
        .iter()
        .position(|n| n.starts_with("retry used for "));
    assert_eq!(noted, Some(0), "{:?}", s.notes);
}

/// The other side of that notion: once a note names the entry the arming note's enqueue made,
/// a different entry gh's account made later, with the first one's removal shown, is not the
/// script's. It is asked about and never adopted.
#[test]
fn a_later_entry_gh_s_account_made_after_an_armed_note_is_not_the_scripts() {
    let w = world();
    let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
    let later = set(
        removed(&w.r, "M1", Some("failed_checks"), QUEUE),
        "mergeQueueEntry",
        entry("E2", "shipper", &w.r),
    );
    let s = ship(&w, &notes, &[(READ, vec![ok(later)])]);
    s.asked("entry E2 by shipper, which this script did not make");
    assert!(!s.notes.contains(&armed(&w.r, "E2")), "{:?}", s.notes);
    assert!(writes(&w).is_empty(), "{:?}", writes(&w));
}

/// A direct landing's read of the runs on the commit it landed, whose id no test knows ahead.
const RUNS: &str = "run list -R o/r --commit *";
const MAIN_RUNS: &str =
    "run list -R o/r --branch main --limit 100 --json databaseId,workflowName,status,conclusion";
const CLOSE: &str = "pr close 7 -R o/r --comment *";
/// The forge's read of whether its own main holds the landed commit.
const HOLDS: &str = "api repos/o/r/compare/*";

fn holds_on(landed: &str) -> String {
    format!("api repos/o/r/compare/{landed}...main --jq .status")
}

fn held() -> Value {
    json!({"out": "ahead\n"})
}

fn runs_on(landed: &str) -> String {
    format!(
        "run list -R o/r --commit {landed} --limit 100 --json databaseId,workflowName,status,conclusion"
    )
}

/// Lands `o/r` directly, waiting for `cm API` and `cm API model`.
const GRANT: &str = "repository = 'o/r'\nworkflows = ['cm API', 'cm API model']\n";

/// The world with origin's main put back to before the card's squash, so main lacks `R`'s
/// changes: its tip, returned, changed b.txt since `R`'s base and holds [`GRANT`].
fn direct_world() -> (World, PathBuf, String) {
    granting(GRANT)
}

fn granting(grant: &str) -> (World, PathBuf, String) {
    let w = world();
    let origin = w.path("forge/o/r.git");
    let before = grant_on(&w, &format!("{}^", w.merge), grant);
    (w, origin, before)
}

/// Origin's main made one commit on `parent` that writes `.cm-direct.toml`.
fn grant_on(w: &World, parent: &str, grant: &str) -> String {
    let c = &w.checkout;
    sh(c, &["checkout", "-q", "--detach", parent]);
    std::fs::write(c.join(DIRECT_GRANT.0), grant).unwrap();
    sh(c, &["add", DIRECT_GRANT.0]);
    let ident = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    sh(c, &[&ident[..], &["commit", "-qm", "the grant"]].concat());
    sh(c, &["push", "-qf", "origin", "HEAD:refs/heads/main"]);
    sh(c, &["rev-parse", "HEAD"])
}

/// The script that commits `grant` to origin's main, or the file's removal, as someone else.
fn regrant(origin: &Path, grant: Option<&str>) -> String {
    let file = DIRECT_GRANT.0;
    let change = match grant {
        Some(grant) => format!("cat > {file} <<'END'\n{grant}\nEND\ngit add {file}"),
        None => format!("git rm -q {file}"),
    };
    format!(
        "at=$(mktemp -d)\ngit clone -q -b main '{}' \"$at\"\ncd \"$at\"\n{change}\n\
         git -c user.name=t -c user.email=t@example.invalid commit -qm 'another grant'\n\
         git push -q origin HEAD:main\nrm -rf \"$at\"\n",
        origin.display()
    )
}

/// `answer`, given once `script` has run.
fn after(script: String, mut answer: Value) -> Value {
    answer["sh"] = json!(script);
    answer
}

/// Settings that bound a direct landing's wait, and name no repository.
fn direct_settings(w: &World) -> String {
    let path = w.path("settings.toml");
    std::fs::write(&path, "[lanes.ship]\ndirect_wait_minutes = 10\n").unwrap();
    path.to_str().unwrap().to_owned()
}

fn direct(
    w: &World,
    notes: &[String],
    calls: &[(&str, Vec<Value>)],
    change: impl FnOnce(&mut Api),
) -> Shipped {
    let settings = direct_settings(w);
    ship_args(w, notes, calls, change, &["--settings", &settings])
}

/// `gh run list`'s answer: each run's id, workflow, status and conclusion.
fn listed(runs: &[(u64, &str, &str, &str)]) -> Value {
    let runs: Vec<Value> = (runs.iter())
        .map(|(id, name, status, conclusion)| {
            json!({"databaseId": id, "workflowName": name, "status": status,
                "conclusion": conclusion})
        })
        .collect();
    ok(json!(runs))
}

fn green() -> Value {
    listed(&[
        (1, "cm API", "completed", "success"),
        (2, "cm API model", "completed", "success"),
    ])
}

fn closed() -> Value {
    json!({"out": ""})
}

fn titled(r: &str) -> Value {
    ok(set(pr(r), "title", json!("Add the reviewed change")))
}

fn landing(r: &str, landed: &str, after: &str) -> String {
    format!("landing {r} on main as {landed} after {after}")
}

fn main_of(origin: &Path) -> String {
    sh(origin, &["rev-parse", "refs/heads/main"])
}

/// `landed` is one commit on `before` whose tree is `R`'s changes put on `before`.
fn proves(origin: &Path, landed: &str, before: &str, r: &str) {
    assert_eq!(sh(origin, &["rev-parse", &format!("{landed}^")]), before);
    assert_eq!(
        sh(
            origin,
            &["rev-list", "--count", &format!("{before}..{landed}")]
        ),
        "1"
    );
    let put = sh(origin, &["merge-tree", "--write-tree", before, r]);
    assert_eq!(
        sh(origin, &["rev-parse", &format!("{landed}^{{tree}}")]),
        put
    );
}

/// A commit on `parent` that sets `file` to `text`, kept in origin under `refs/keep/<file>`.
fn on_main(w: &World, parent: &str, file: &str, text: &str) -> String {
    let c = &w.checkout;
    sh(c, &["config", "user.email", "t@example.invalid"]);
    sh(c, &["config", "user.name", "t"]);
    sh(c, &["checkout", "-q", "--detach", parent]);
    std::fs::write(c.join(file), text).unwrap();
    sh(c, &["add", file]);
    sh(c, &["commit", "-q", "-m", "elsewhere on main"]);
    let made = sh(c, &["rev-parse", "HEAD"]);
    sh(
        c,
        &["push", "-q", "origin", &format!("{made}:refs/keep/{file}")],
    );
    made
}

fn hand_merge(text: &str) -> (World, PathBuf, String) {
    let (w, origin, before) = direct_world();
    let merge = on_main(&w, &before, "a.txt", text);
    sh(&origin, &["update-ref", "refs/heads/main", &merge]);
    (w, origin, merge)
}

#[test]
fn one_at_a_time_waits_for_older_runs_on_main_whatever_their_result() {
    for conclusion in ["success", "failure", "cancelled"] {
        let (w, origin, before) = granting(&format!("{GRANT}one_at_a_time = true\n"));
        let mut calls = landing_calls(&w.r);
        let busy = |status| {
            listed(&[
                (9, "cm API", "completed", "success"),
                (8, "cm API", status, ""),
            ])
        };
        let done = listed(&[
            (10, "unrelated", "in_progress", ""),
            (8, "cm API", "completed", conclusion),
        ]);
        let unchanged = format!(
            "test \"$(git -C '{}' rev-parse main)\" = {before}",
            origin.display()
        );
        calls.push((
            MAIN_RUNS,
            vec![
                refused(1, "HTTP 502"),
                busy("pending"),
                busy("queued"),
                busy("in_progress"),
                after(unchanged, done),
            ],
        ));
        let s = direct(&w, &[], &calls, |_| {});
        let landed = main_of(&origin);
        s.accepted(&landed);
        proves(&origin, &landed, &before, &w.r);
        assert_eq!(w.count(MAIN_RUNS), 5);
        assert_eq!(
            s.notes[0],
            "waiting for run 8 of cm API on main before landing"
        );
        assert_eq!(w.count(&runs_on(&landed)), 1);
    }
}

#[test]
fn one_at_a_time_rechecks_the_head_after_a_run_beyond_the_first_page() {
    let (w, origin, before) = granting(&format!("{GRANT}one_at_a_time = true\n"));
    let full = listed(&[(9, "unrelated", "completed", "success"); 100]);
    let calls = [
        (READ, vec![ok(pr(&w.r)), ok(pr(&w.other))]),
        (MAIN_RUNS, vec![full, green()]),
        (
            "run list -R o/r --branch main --status pending *",
            vec![listed(&[(8, "cm API", "pending", "")])],
        ),
        (
            "run list -R o/r --branch main --status *",
            vec![listed(&[])],
        ),
    ];
    let s = direct(&w, &[], &calls, |_| {});
    s.fixed("the branch changed after review");
    s.marks(&[]);
    assert_eq!(main_of(&origin), before);
    assert_eq!(
        s.notes,
        ["waiting for run 8 of cm API on main before landing"]
    );
}

#[test]
fn one_at_a_time_bounds_the_wait_before_a_retry_pushes() {
    let (w, origin, before) = direct_world();
    let moved = grant_on(&w, &before, &format!("{GRANT}one_at_a_time = true\n"));
    sh(&origin, &["update-ref", "refs/heads/main", &before]);
    let mut calls = landing_calls(&w.r);
    calls.push((
        MAIN_RUNS,
        vec![listed(&[(12, "cm API model", "waiting", "")])],
    ));
    let s = direct(&w, &[], &calls, |api| {
        api.moves = Some((origin.clone(), moved.clone()))
    });
    s.asked("run 12 of cm API model on main did not finish in 10 minutes");
    assert_eq!(main_of(&origin), moved);
    s.marks(&["set"]);
    assert!(s.notes[0].starts_with("landing "));
}

#[test]
fn a_by_hand_file_on_a_fresh_tip_waits_before_any_push() {
    let (w, origin, _) = direct_world();
    let grant = format!("{GRANT}by_hand = ['a.txt']\none_at_a_time = true\n");
    let read = after(regrant(&origin, Some(&grant)), ok(pr(&w.r)));
    let s = direct(&w, &[], &[(READ, vec![read, ok(pr(&w.r))])], |_| {});
    s.waited_for_pull("to be merged by hand");
    s.waited_for_pull("a.txt");
    s.marks(&[]);
    assert!(s.notes.is_empty());
    assert_eq!(sh(&origin, &["show", "main:a.txt"]), "a");
}

#[test]
fn a_by_hand_file_that_conflicts_goes_to_the_merge_worker() {
    let (w, origin, before) = granting(&format!("{GRANT}by_hand = ['a.txt']\n"));
    let clash = on_main(&w, &before, "a.txt", "a, otherwise\n");
    sh(&origin, &["update-ref", "refs/heads/main", &clash]);
    let pull = set(no_queue(pr(&w.r)), "mergeable", json!("CONFLICTING"));
    let s = direct(&w, &[], &[(READ, vec![ok(pull)])], |_| {});
    s.finding("conflict", "conflicts with the base");
    s.marks(&[]);
    assert!(s.notes.is_empty());
    assert_eq!(main_of(&origin), clash);
}

#[test]
fn by_hand_counts_both_names_of_a_rename_out_of_a_folder() {
    let (mut w, origin, _) = granting(&format!("{GRANT}by_hand = ['private/', 'new name']\n"));
    let c = &w.checkout;
    sh(c, &["config", "user.email", "t@example.invalid"]);
    sh(c, &["config", "user.name", "t"]);
    let before = commit(c, &[("private/sub/old name", "contents")], "original");
    sh(c, &["mv", "private/sub/old name", "new name"]);
    sh(c, &["commit", "-qm", "rename"]);
    w.r = sh(c, &["rev-parse", "HEAD"]);
    sh(c, &["push", "-q", "origin", "+HEAD:refs/pull/7/head"]);
    let s = direct(&w, &[], &[(READ, vec![ok(pr(&w.r))])], |_| {});
    s.waited_for_pull("to be merged by hand");
    s.waited_for_pull("private/sub/old name");
    s.waited_for_pull("new name");
    assert_eq!(main_of(&origin), before);
    s.marks(&[]);
}

#[test]
fn by_hand_ignores_neighbors_patterns_and_changes_only_on_main() {
    let (w, origin, before) =
        granting(&format!("{GRANT}by_hand = ['a', 'a/', '*.txt', 'b.txt']\n"));
    let mut calls = landing_calls(&w.r);
    calls.push((MAIN_RUNS, vec![listed(&[(8, "cm API", "in_progress", "")])]));
    let s = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    s.accepted(&landed);
    proves(&origin, &landed, &before, &w.r);
    assert_eq!(w.count(MAIN_RUNS), 0);
}

#[test]
fn a_direct_grant_waits_for_the_runs_on_a_hand_merge() {
    let (w, origin, merge) = hand_merge("a, reviewed\n");
    let pending = listed(&[(1, "cm API", "in_progress", "")]);
    let calls = [
        (READ, vec![ok(merged(&w.r, &merge))]),
        (RUNS, vec![pending, green()]),
    ];
    let s = direct(&w, &[], &calls, |_| {});
    s.accepted(&merge);
    s.marks(&[]);
    assert_eq!(main_of(&origin), merge);
    assert_eq!(
        w.log("log"),
        [READ.to_owned(), runs_on(&merge), runs_on(&merge)]
    );
}

#[test]
fn a_direct_grant_retries_a_failed_fetch_on_a_hand_merge() {
    let (w, origin, merge) = hand_merge("a, reviewed\n");
    fail_one_fetch(&w, "refs/pull/7/head");
    let calls = [
        (READ, vec![ok(merged(&w.r, &merge))]),
        (RUNS, vec![green()]),
    ];
    let s = direct(&w, &[], &calls, |_| {});
    assert!(w.path("fetched-once").exists(), "no fetch failed");
    s.accepted(&merge);
    assert_eq!(main_of(&origin), merge);
    assert_eq!(w.log("log"), [READ.to_owned(), runs_on(&merge)]);
}

#[test]
fn a_direct_grant_asks_about_a_hand_merge_with_a_different_tree() {
    let (w, origin, merge) = hand_merge("otherwise\n");
    let read = ok(no_queue(merged(&w.r, &merge)));
    let s = direct(&w, &[], &[(READ, vec![read])], |_| {});
    s.asked(&format!(
        "merged as {merge}, reviewed at {}: its tree is not the reviewed head",
        w.r
    ));
    assert_eq!(main_of(&origin), merge);
    assert_eq!(w.log("log"), [READ]);
}

#[test]
fn a_direct_grant_never_reverts_a_red_hand_merge() {
    let (w, origin, merge) = hand_merge("a, reviewed\n");
    let calls = [
        (READ, vec![ok(no_queue(merged(&w.r, &merge)))]),
        (
            RUNS,
            vec![listed(&[(555, "cm API", "completed", "failure")])],
        ),
    ];
    let s = direct(&w, &[], &calls, |_| {});
    s.asked(&format!("run 555 of cm API on {merge} ended failure"));
    s.marks(&[]);
    assert!(s.notes.is_empty());
    assert_eq!(main_of(&origin), merge);
    assert_eq!(w.log("log"), [READ.to_owned(), runs_on(&merge)]);
}

/// The file on main is all it takes: no settings, and the wait is its default.
#[test]
fn a_direct_landing_whose_runs_pass_ships_one_commit_on_main() {
    let (w, origin, before) = direct_world();
    let s = ship_with(
        &w,
        &[],
        &[
            (READ, vec![titled(&w.r)]),
            (
                RUNS,
                vec![listed(&[(1, "cm API", "in_progress", "")]), green()],
            ),
            (HOLDS, vec![held()]),
            (CLOSE, vec![closed()]),
        ],
        |_| {},
    );
    let landed = main_of(&origin);
    s.marks(&["set"]);
    s.accepted(&landed);
    proves(&origin, &landed, &before, &w.r);
    let message = sh(&origin, &["log", "-1", "--format=%B", &landed]);
    assert!(
        message.starts_with("Add the reviewed change\n"),
        "{message}"
    );
    for named in [CARD, "o/r#7", w.r.as_str()] {
        assert!(message.contains(named), "{message}");
    }
    assert_eq!(s.notes.len(), 2, "{:?}", s.notes);
    assert_eq!(s.notes[0], landing(&w.r, &landed, &before));
    let receipt = format!(
        "landed {} on main as {landed}, its changes on {before}",
        w.r
    );
    assert!(s.notes[1].starts_with(&receipt), "{}", s.notes[1]);
    assert!(s.notes[1].contains("cm API: run 1 success; cm API model: run 2 success"));
    assert_eq!(
        w.log("log"),
        [
            READ.to_owned(),
            runs_on(&landed),
            runs_on(&landed),
            holds_on(&landed),
            READ.to_owned(),
            format!(
                "pr close 7 -R o/r --comment Landed on main as {landed}, and the runs on it passed."
            ),
        ]
    );
}

#[test]
fn a_direct_push_leaves_a_replaced_pull_head_open() {
    let (w, origin, before) = direct_world();
    let pull = "refs/pull/7/head";
    sh(&w.checkout, &["fetch", "origin", pull]);
    let child = on_main(&w, &w.r, "new.txt", "not reviewed\n");
    executable(
        &w.checkout.join(".git/hooks/pre-push"),
        &format!(
            "#!/bin/sh\ngit --git-dir='{}' update-ref {pull} {child} {}\n",
            origin.display(),
            w.r
        ),
    );
    leaves_changed_pull_open(&w, &origin, &before, &child, "main");
    assert_eq!(sh(&origin, &["rev-parse", pull]), child);
}

#[test]
fn a_direct_push_leaves_a_retargeted_pull_open() {
    let (w, origin, before) = direct_world();
    leaves_changed_pull_open(&w, &origin, &before, &w.r, "side");
}

fn leaves_changed_pull_open(w: &World, origin: &Path, before: &str, head: &str, base: &str) {
    let changed = ok(set(pr(head), "baseRefName", json!(base)));
    let mut calls = landing_calls(&w.r);
    calls[0].1.push(changed.clone());
    let s = direct(w, &[], &calls, |_| {});
    let landed = main_of(origin);
    proves(origin, &landed, before, &w.r);
    let check = |pass: &Shipped| {
        assert!(!closes(w), "{:?}", pass.report);
        pass.asked(&format!("reviewed head {} landed on main as {landed}", w.r));
        pass.asked(&format!("head {head} and base {base}"));
    };
    check(&s);
    s.marks(&["set"]);
    assert_eq!(s.notes, [landing(&w.r, &landed, before)]);

    calls[0] = (READ, vec![changed]);
    let again = direct(w, &s.notes, &calls, |_| {});
    check(&again);
    again.marks(&[]);
    assert!(again.notes.is_empty());
    assert_eq!(main_of(origin), landed);
}

#[test]
fn a_direct_landing_tries_once_more_when_main_moved() {
    let (w, origin, before) = direct_world();
    let moved = on_main(&w, &before, "c.txt", "elsewhere\n");
    let s = direct(
        &w,
        &[],
        &[
            (READ, vec![ok(pr(&w.r))]),
            (RUNS, vec![green()]),
            (HOLDS, vec![held()]),
            (CLOSE, vec![closed()]),
        ],
        |api| api.moves = Some((origin.clone(), moved.clone())),
    );
    let landed = main_of(&origin);
    s.accepted(&landed);
    proves(&origin, &landed, &moved, &w.r);
    assert_eq!(s.notes.len(), 3, "{:?}", s.notes);
    assert!(s.notes[0].starts_with(&format!("landing {} on main as ", w.r)));
    assert!(s.notes[0].ends_with(&format!(" after {before}")));
    assert_ne!(s.notes[0], landing(&w.r, &landed, &before));
    assert_eq!(s.notes[1], landing(&w.r, &landed, &moved));
    let message = sh(&origin, &["log", "-1", "--format=%s", &landed]);
    assert_eq!(message, "Land pull request #7");
}

#[test]
fn a_direct_landing_that_conflicts_takes_the_conflict_path() {
    let (w, origin, before) = direct_world();
    let clash = on_main(&w, &before, "a.txt", "a, otherwise\n");
    sh(&origin, &["update-ref", "refs/heads/main", &clash]);
    let s = direct(&w, &[], &[(READ, vec![ok(pr(&w.r))])], |_| {});
    s.finding("conflict", "conflicts with the base");
    assert!(s.notes.is_empty());
    assert_eq!(main_of(&origin), clash);
    assert_eq!(w.log("log"), [READ]);
}

#[test]
fn a_named_workflow_with_no_run_passes_after_its_grace() {
    let (w, origin, before) = direct_world();
    let s = direct(
        &w,
        &[],
        &[
            (READ, vec![ok(pr(&w.r))]),
            (RUNS, vec![listed(&[(1, "cm API", "completed", "success")])]),
            (HOLDS, vec![held()]),
            (CLOSE, vec![closed()]),
        ],
        |_| {},
    );
    let landed = main_of(&origin);
    s.accepted(&landed);
    proves(&origin, &landed, &before, &w.r);
    assert!(
        s.notes[1].contains(
            "cm API: run 1 success; cm API model: no run after 5 minutes, counted as passed"
        ),
        "{}",
        s.notes[1]
    );
    // Read again until the five minutes are up, not passed on the first read.
    assert!(w.count(&runs_on(&landed)) > 1, "{:?}", w.log("log"));
    // One read at the start and one per minute through the grace period.
    #[cfg(debug_assertions)]
    assert_eq!(w.count(&runs_on(&landed)), 6, "{:?}", w.log("log"));
}

#[test]
fn a_red_run_lands_a_revert_and_is_a_conflict_naming_both() {
    let (w, origin, before) = direct_world();
    let red = listed(&[
        (555, "cm API", "completed", "failure"),
        (2, "cm API model", "in_progress", ""),
    ]);
    // No rule closes the pull request: it stays open for the merge.
    let s = direct(
        &w,
        &[],
        &[(READ, vec![ok(pr(&w.r))]), (RUNS, vec![red])],
        |_| {},
    );
    let revert = main_of(&origin);
    let landed = sh(&origin, &["rev-parse", &format!("{revert}^")]);
    proves(&origin, &landed, &before, &w.r);
    let tree = |c: &str| sh(&origin, &["rev-parse", &format!("{c}^{{tree}}")]);
    assert_eq!(tree(&revert), tree(&before));
    let why = format!("run 555 of cm API on {landed} ended failure");
    let broken = format!("the merge with the base fails checks: {why}; reverted as {revert}");
    s.marks(&["set", "clear"]);
    s.finding("conflict", &broken);
    assert_eq!(
        s.notes,
        [
            landing(&w.r, &landed, &before),
            format!("reverting {landed} as {revert}: {why}")
        ]
    );
    assert!(!s.requests.iter().any(|r| r.path.ends_with("/faults")));
    // A pass after a crash once the revert landed reports the same and pushes nothing.
    let again = direct(&w, &s.notes, &[(READ, vec![ok(pr(&w.r))])], |_| {});
    again.marks(&["clear"]);
    again.finding("conflict", &broken);
    assert!(again.notes.is_empty());
    assert_eq!(main_of(&origin), revert);
}

#[test]
fn a_pass_after_a_crash_past_the_push_finds_the_noted_commit_and_lands_nothing() {
    let (w, origin, before) = granting(&format!(
        "{GRANT}one_at_a_time = true\nby_hand = ['a.txt']\n"
    ));
    let landed = landed_by_hand(&w, &origin, &before);
    let s = direct(
        &w,
        &[landing(&w.r, &landed, &before)],
        &[
            (READ, vec![ok(pr(&w.r))]),
            (RUNS, vec![green()]),
            (HOLDS, vec![held()]),
            (CLOSE, vec![closed()]),
        ],
        |_| {},
    );
    s.accepted(&landed);
    assert_eq!(main_of(&origin), landed);
    assert_eq!(s.notes.len(), 1, "{:?}", s.notes);
    assert!(s.notes[0].starts_with(&format!("landed {} on main as {landed}", w.r)));
}

#[test]
fn a_noted_landing_main_never_held_lands_afresh() {
    let (w, origin, before) = direct_world();
    let lost = landing(&w.r, &"f".repeat(40), &before);
    let s = direct(
        &w,
        std::slice::from_ref(&lost),
        &[
            (READ, vec![ok(pr(&w.r))]),
            (RUNS, vec![green()]),
            (HOLDS, vec![held()]),
            (CLOSE, vec![closed()]),
        ],
        |_| {},
    );
    let landed = main_of(&origin);
    s.accepted(&landed);
    proves(&origin, &landed, &before, &w.r);
    assert_eq!(s.notes[0], landing(&w.r, &landed, &before));
}

/// `R`'s changes on `before` as one commit, made main in origin as a landing whose push
/// went through before a crash.
fn landed_by_hand(w: &World, origin: &Path, before: &str) -> String {
    let tree = sh(origin, &["merge-tree", "--write-tree", before, &w.r]);
    let ident = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let made = [
        &ident[..],
        &["commit-tree", &tree, "-p", before, "-m", "landed"],
    ]
    .concat();
    let landed = sh(origin, &made);
    sh(origin, &["update-ref", "refs/heads/main", &landed]);
    landed
}

/// A pre-push hook in the checkout that moves origin's main to each of `moves` in turn, one
/// per push, after origin advertised it: origin itself then refuses the push.
fn move_on_push(w: &World, origin: &Path, moves: &[&str]) {
    let mut hook = String::from("#!/bin/sh\n");
    for (at, to) in moves.iter().enumerate() {
        let mark = w.path(&format!("moved-{at}"));
        hook.push_str(&format!(
            "if [ ! -e '{}' ]; then touch '{}'; git --git-dir='{}' update-ref refs/heads/main {to}; exit 0; fi\n",
            mark.display(),
            mark.display(),
            origin.display()
        ));
    }
    let path = w.checkout.join(".git/hooks/pre-push");
    std::fs::write(&path, hook).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

fn closes(w: &World) -> bool {
    w.log("log").iter().any(|l| l.starts_with("pr close"))
}

/// What the pass reads once main holds the landing, the runs green and the forge agreeing.
fn landing_calls(r: &str) -> Vec<(&'static str, Vec<Value>)> {
    vec![
        (READ, vec![ok(pr(r))]),
        (RUNS, vec![green()]),
        (HOLDS, vec![held()]),
        (CLOSE, vec![closed()]),
    ]
}

#[test]
fn a_pull_request_based_on_another_branch_lands_nothing() {
    let (w, origin, before) = direct_world();
    sh(&origin, &["update-ref", "refs/heads/release", &before]);
    let release = set(pr(&w.r), "baseRefName", json!("release"));
    let mut calls = landing_calls(&w.r);
    calls[0] = (READ, vec![ok(release)]);
    let s = direct(&w, &[], &calls, |_| {});
    s.asked("the pull request's base is release, and a direct landing goes only to main");
    assert!(s.notes.is_empty(), "{:?}", s.notes);
    assert_eq!(main_of(&origin), before);
    assert_eq!(sh(&origin, &["rev-parse", "refs/heads/release"]), before);
    assert_eq!(w.log("log"), [READ]);
}

#[test]
fn a_landing_pushes_only_where_main_is_read_back() {
    let (w, origin, before) = direct_world();
    let elsewhere = w.path("elsewhere.git");
    let (from, to) = (origin.to_str().unwrap(), elsewhere.to_str().unwrap());
    sh(&w.checkout, &["clone", "-q", "--bare", from, to]);
    sh(&w.checkout, &["remote", "set-url", "--push", "origin", to]);
    let mut calls = landing_calls(&w.r);
    calls[1] = (RUNS, vec![listed(&[])]);
    let s = direct(&w, &[], &calls, |_| {});
    s.asked("origin pushes to ");
    assert_eq!(main_of(&origin), before);
    assert_eq!(main_of(&elsewhere), before);
    assert!(!closes(&w), "{:?}", w.log("log"));
}

#[test]
fn a_landing_the_forge_s_own_main_lacks_is_not_accepted() {
    let (w, origin, _) = direct_world();
    let mut calls = landing_calls(&w.r);
    calls[2] = (
        HOLDS,
        vec![refused(1, "gh: No commit found for SHA (HTTP 404)")],
    );
    let s = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    s.asked(&format!(
        "landed as {landed} through origin, and o/r's main does not hold it"
    ));
    assert_eq!(s.notes.len(), 1, "{:?}", s.notes);
    assert!(!closes(&w), "{:?}", w.log("log"));
}

#[test]
fn a_landing_origin_refuses_because_main_moved_tries_once_more() {
    let (w, origin, before) = direct_world();
    let moved = on_main(&w, &before, "c.txt", "elsewhere\n");
    move_on_push(&w, &origin, &[&moved]);
    let s = direct(&w, &[], &landing_calls(&w.r), |_| {});
    let landed = main_of(&origin);
    s.accepted(&landed);
    proves(&origin, &landed, &moved, &w.r);
    assert_eq!(s.notes.len(), 3, "{:?}", s.notes);
    assert_eq!(s.notes[1], landing(&w.r, &landed, &moved));
}

#[test]
fn main_moving_on_both_pushes_gives_the_landing_back() {
    let (w, origin, before) = direct_world();
    let once = on_main(&w, &before, "c.txt", "elsewhere\n");
    let twice = on_main(&w, &once, "d.txt", "elsewhere again\n");
    move_on_push(&w, &origin, &[&once, &twice]);
    let s = direct(&w, &[], &landing_calls(&w.r), |_| {});
    s.released("main moved on both pushes of the landing, so nothing landed");
    assert_eq!(main_of(&origin), twice);
    assert!(!closes(&w), "{:?}", w.log("log"));
}

#[test]
fn a_noted_revert_main_never_held_is_landed_afresh() {
    let (w, origin, before) = direct_world();
    let landed = landed_by_hand(&w, &origin, &before);
    let why = format!("run 555 of cm API on {landed} ended failure");
    let notes = [
        landing(&w.r, &landed, &before),
        format!("reverting {landed} as {}: {why}", "e".repeat(40)),
    ];
    let s = direct(&w, &notes, &[(READ, vec![ok(pr(&w.r))])], |_| {});
    let revert = main_of(&origin);
    assert_eq!(sh(&origin, &["rev-parse", &format!("{revert}^")]), landed);
    s.finding(
        "conflict",
        &format!("the merge with the base fails checks: {why}; reverted as {revert}"),
    );
}

#[test]
fn the_direct_wait_bounds_the_forge_s_patience_too() {
    let (w, origin, _) = direct_world();
    let mut failing = vec![refused(1, "HTTP 502: bad gateway"); 30];
    failing.push(green());
    let mut calls = landing_calls(&w.r);
    calls[1] = (RUNS, failing);
    let s = direct(&w, &[], &calls, |_| {});
    s.asked("HTTP 502");
    assert_eq!(s.notes.len(), 1, "{:?}", s.notes);
    let landed = main_of(&origin);
    assert!(s.notes[0].starts_with(&format!("landing {} on main as {landed} after ", w.r)));
    assert!(!closes(&w), "{:?}", w.log("log"));
}

#[test]
fn runs_that_never_finish_ask_once_the_wait_runs_out() {
    let (w, _, _) = direct_world();
    let mut calls = landing_calls(&w.r);
    let running = listed(&[
        (1, "cm API", "in_progress", ""),
        (2, "cm API model", "queued", ""),
    ]);
    calls[1] = (RUNS, vec![running]);
    let s = direct(&w, &[], &calls, |_| {});
    s.marks(&["set"]);
    s.asked("the runs of cm API, cm API model on it did not finish in 10 minutes");
    assert!(!closes(&w), "{:?}", w.log("log"));
}

#[test]
fn a_cancelled_run_reverts_nothing_and_asks() {
    let (w, origin, _) = direct_world();
    let mut calls = landing_calls(&w.r);
    let cancelled = listed(&[
        (9, "cm API", "completed", "cancelled"),
        (2, "cm API model", "completed", "success"),
    ]);
    calls[1] = (RUNS, vec![cancelled]);
    let s = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    s.asked(&format!(
        "landed as {landed}, and run 9 of cm API on it ended cancelled, neither passed nor failed"
    ));
    assert_eq!(s.notes.len(), 1, "{:?}", s.notes);
    assert!(!s.requests.iter().any(|r| r.path.ends_with("/faults")));
}

#[test]
fn a_pull_request_that_will_not_close_is_asked_about_not_accepted() {
    let (w, origin, _) = direct_world();
    let mut calls = landing_calls(&w.r);
    calls[3] = (CLOSE, vec![refused(1, "HTTP 500: try later")]);
    let s = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    s.asked(&format!(
        "landed as {landed} and its runs passed, but the pull request could not be closed"
    ));
    assert_eq!(s.notes.len(), 1, "{:?}", s.notes);
    // The next pass finds the landing, lands nothing more and closes it.
    let again = direct(&w, &s.notes, &landing_calls(&w.r), |_| {});
    again.accepted(&landed);
    assert_eq!(main_of(&origin), landed);
}

#[test]
fn a_grant_that_names_no_workflows_waits_for_none() {
    let (w, origin, before) = granting(&format!("{}one_at_a_time = true\n", DIRECT_GRANT.1));
    let mut calls = landing_calls(&w.r);
    calls[1] = (RUNS, vec![refused(1, "HTTP 502: bad gateway")]);
    let s = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    s.accepted(&landed);
    proves(&origin, &landed, &before, &w.r);
    assert_eq!(w.count(&runs_on(&landed)), 0, "{:?}", w.log("log"));
}

/// The grant read at the start is gone, or names another repository, by the time the pull
/// request is read: main as it is then lands nothing.
#[test]
fn a_grant_revoked_before_the_push_lands_nothing() {
    for grant in [None, Some("repository = 'o/other'")] {
        let (w, origin, before) = direct_world();
        let read = after(regrant(&origin, grant), ok(pr(&w.r)));
        let mut calls = landing_calls(&w.r);
        calls[0] = (READ, vec![read]);
        let s = direct(&w, &[], &calls, |_| {});
        match grant {
            None => s.released("no longer holds .cm-direct.toml, so nothing landed"),
            Some(_) => s.asked("has a .cm-direct.toml that names \"o/other\""),
        }
        assert!(s.notes.is_empty(), "{:?}", s.notes);
        let main = main_of(&origin);
        assert_eq!(sh(&origin, &["rev-parse", &format!("{main}^")]), before);
        assert_eq!(w.log("log"), [READ]);
    }
}

/// The first push loses the race to the commit that revokes the grant.
#[test]
fn a_grant_revoked_between_a_landing_s_two_pushes_lands_nothing() {
    let (w, origin, before) = direct_world();
    let revoked = grant_on(&w, &before, "repository = 'o/other'\n");
    sh(&origin, &["update-ref", "refs/heads/main", &before]);
    let s = direct(&w, &[], &landing_calls(&w.r), |api| {
        api.moves = Some((origin.clone(), revoked.clone()));
    });
    s.asked("has a .cm-direct.toml that names \"o/other\"");
    assert_eq!(s.notes.len(), 1, "{:?}", s.notes);
    assert_eq!(main_of(&origin), revoked);
    assert_eq!(w.log("log"), [READ]);
}

#[test]
fn a_landing_waits_for_the_workflows_its_own_parent_names() {
    let (w, origin, _) = direct_world();
    let other = regrant(&origin, Some("repository = 'o/r'\nworkflows = ['later']"));
    let mut calls = landing_calls(&w.r);
    calls[0] = (READ, vec![after(other, ok(pr(&w.r))), ok(pr(&w.r))]);
    let runs = listed(&[
        (1, "cm API", "in_progress", ""),
        (3, "later", "completed", "success"),
    ]);
    calls[1] = (RUNS, vec![runs]);
    let s = direct(&w, &[], &calls, |_| {});
    s.accepted(&main_of(&origin));
    assert!(
        s.notes[1].contains("; later: run 3 success; "),
        "{:?}",
        s.notes
    );
}

/// A red run's revert needs main's grant as the landing did. Once main grants it again, the
/// next pass reverts.
#[test]
fn a_grant_revoked_during_the_runs_reverts_nothing_and_asks() {
    for (grant, says) in [
        (None, "has no file .cm-direct.toml"),
        (
            Some("repository = 'o/other'"),
            "has a .cm-direct.toml that names \"o/other\"",
        ),
    ] {
        let (w, origin, before) = direct_world();
        let red = listed(&[(555, "cm API", "completed", "failure")]);
        let runs = after(regrant(&origin, grant), red.clone());
        let read = (READ, vec![ok(pr(&w.r))]);
        let s = direct(&w, &[], &[read.clone(), (RUNS, vec![runs])], |_| {});
        let revoked = main_of(&origin);
        let landed = sh(&origin, &["rev-parse", &format!("{revoked}^")]);
        proves(&origin, &landed, &before, &w.r);
        s.asked(&format!(
            "run 555 of cm API on {landed} ended failure, and nothing was reverted: o/r does not grant direct commits: origin/main {says}"
        ));
        assert_eq!(s.notes, [landing(&w.r, &landed, &before)]);

        let restored = grant_on(&w, &fetched(&w, &revoked), GRANT);
        let again = direct(&w, &s.notes, &[read, (RUNS, vec![red])], |_| {});
        let revert = main_of(&origin);
        assert_eq!(sh(&origin, &["rev-parse", &format!("{revert}^")]), restored);
        again.finding(
            "conflict",
            &format!(
                "the merge with the base fails checks: run 555 of cm API on {landed} ended failure; reverted as {revert}"
            ),
        );
    }
}

/// `commit` of origin's main, brought into the checkout.
fn fetched(w: &World, commit: &str) -> String {
    sh(&w.checkout, &["fetch", "-q", "origin", "main"]);
    commit.to_owned()
}

/// The same repository and settings as the direct landings, without the file on main.
#[test]
fn a_repository_whose_main_holds_no_grant_ships_through_the_queue() {
    let w = world();
    let s = direct(&w, &[], &calls(&arms(&w, 2)), |_| {});
    s.accepted(&w.merge);
    assert_eq!(writes(&w), [status(&w.r), enqueue(&w.r)]);
}

/// Neither way: nothing lands, nothing is enqueued, and the forge is not even read.
#[test]
fn a_grant_that_is_wrong_stops_the_ship_and_says_why() {
    for (grant, why) in [
        (
            "repository = 'o/r'\nby_hand = []\none_at_time = true\n",
            "that cm cannot parse: unknown field `one_at_time`",
        ),
        ("repository = 'o/other'\n", "that names \"o/other\""),
        ("repository = [\n", "that cm cannot parse: "),
        (
            "repository = 'o/r'\nworkflows = 'cm API'\n",
            "that cm cannot parse: invalid type: string ",
        ),
    ] {
        let (w, origin, before) = granting(grant);
        let s = direct(&w, &[], &[], |_| {});
        s.asked(&format!(
            "o/r does not grant direct commits: origin/main has a .cm-direct.toml {why}"
        ));
        s.asked(". Correct that file, or delete it to ship through the merge queue");
        assert!(s.notes.is_empty(), "{:?}", s.notes);
        assert_eq!(main_of(&origin), before);
        assert!(w.log("log").is_empty(), "{:?}", w.log("log"));
    }
}
