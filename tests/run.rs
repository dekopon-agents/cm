//! `cm run --once` against a stand-in API, and its ship script against a stand-in `gh` first on
//! `PATH` that answers exactly the calls a JSON file lists, in order, and refuses any other,
//! `gh pr merge` among them. The checkout is a real clone whose `origin` is a bare repository
//! named `o/r`, holding the reviewed head `R` at `refs/pull/7/head` and its squash merge on main.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use common::*;
use serde_json::{Value, json};

/// The stand-in `gh`. A GraphQL query is named by its operation, so a call reads as
/// `api graphql -f query=Pull -f owner=o ...`; each call's answers are given in turn, the
/// last again. Every call goes to `log`, and one no rule names to `refused` as well.
const GH: &str = r#"#!/usr/bin/env python3
import json, os, re, sys
d = os.environ["GH_STANDIN"]
def named(a):
    m = re.match(r"query=\s*(?:query|mutation)\s+(\w+)", a, re.S)
    return "query=" + m.group(1) if m else a
key = " ".join(named(a) for a in sys.argv[1:])
open(os.path.join(d, "log"), "a").write(key + "\n")
for i, rule in enumerate(json.load(open(os.path.join(d, "calls.json")))):
    if rule["call"] == key:
        seen = os.path.join(d, "n%d" % i)
        n = int(open(seen).read()) if os.path.exists(seen) else 0
        open(seen, "w").write(str(n + 1))
        a = rule["answers"][min(n, len(rule["answers"]) - 1)]
        sys.stdout.write(a.get("out", ""))
        sys.stderr.write(a.get("err", ""))
        sys.exit(a.get("code", 0))
open(os.path.join(d, "refused"), "a").write(key + "\n")
sys.stderr.write("stand-in gh: no such call: " + key + "\n")
sys.exit(1)
"#;

const READ: &str = "api graphql -f query=Pull -f owner=o -f name=r -F number=7";
const CHECKS: &str = "pr checks 7 -R o/r --required --json name,state,bucket,link";
const DEQUEUE: &str = "api graphql -f query=Dequeue -f id=PR_7";
const RUNS: &str =
    "run list -R o/r --event merge_group --json databaseId,conclusion,name,headBranch,createdAt";
const QUEUE_RUN: &str = "run view 555 -R o/r --json jobs";
const RERUN: &str = "run rerun 123 -R o/r --failed";
const CARD: &str = "card-1~ship~1";
/// A time after any the pass writes: a drop the forge reports once the pass armed.
const LATER: &str = "2099-01-01T00:00:00Z";

fn enqueue(r: &str) -> String {
    format!("api graphql -f query=Enqueue -f id=PR_7 -f head={r}")
}

fn status(r: &str) -> String {
    format!(
        "api -X POST repos/o/r/statuses/{r} -f state=success -f context=cm/ship -f description=The head both reviews accepted, put in the merge queue"
    )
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

fn entry(id: &str, at: &str, by: &str, head: &str) -> Value {
    json!({"id": id, "state": "QUEUED", "enqueuedAt": at, "headCommit": {"oid": head},
        "enqueuer": {"login": by}})
}

fn queued(head: &str, id: &str) -> Value {
    set(
        pr(head),
        "mergeQueueEntry",
        entry(id, LATER, "shipper", head),
    )
}

fn merged(head: &str, merge: &str) -> Value {
    let pull = set(pr(head), "state", json!("MERGED"));
    set(pull, "mergeCommit", json!({"oid": merge}))
}

fn dropped(head: &str, reason: &str) -> Value {
    let removed = json!({"nodes": [{"createdAt": LATER, "reason": reason}]});
    set(pr(head), "timelineItems", removed)
}

fn checks(state: &str, bucket: &str) -> Value {
    json!([{"name": "test", "state": state, "bucket": bucket,
        "link": "https://forge.example.invalid/o/r/actions/runs/123/job/9"}])
}

fn passed() -> Value {
    ok(checks("SUCCESS", "pass"))
}

fn queue_runs() -> Value {
    ok(
        json!([{"databaseId": 555, "conclusion": "failure", "name": "CI",
        "headBranch": "gh-readonly-queue/main/pr-7-abc", "createdAt": LATER}]),
    )
}

fn queue_jobs(conclusion: &str) -> Value {
    ok(json!({"jobs": [{"name": "test", "conclusion": conclusion}]}))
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

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let forge = dir.path().join("forge/o");
    std::fs::create_dir_all(&forge).unwrap();
    sh(&forge, &["init", "-q", "--bare", "-b", "main", "r.git"]);
    let origin = forge.join("r.git");
    let checkout = dir.path().join("builder");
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
    let checkout = dir.path().join("checkout");
    sh(
        dir.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            checkout.to_str().unwrap(),
        ],
    );
    std::fs::remove_dir_all(builder).unwrap();
    World {
        dir,
        checkout,
        r,
        merge,
        other,
        side,
    }
}

impl World {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Writes the stand-in `gh` and the calls it answers.
    fn gh(&self, calls: &[(&str, Vec<Value>)]) {
        let rules: Vec<Value> = calls
            .iter()
            .map(|(call, answers)| json!({"call": call, "answers": answers}))
            .collect();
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

/// What the stand-in API knows: the demand it gives, the notes on the ship card, how old the
/// newest copy is, and the events; and what was written to it, kept as the service keeps it.
struct Api {
    demand: Value,
    notes: Vec<String>,
    copy_age: Option<u64>,
    events: Vec<Value>,
    histories: Vec<(String, Value)>,
    claim: Value,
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
    json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": 0, "generation": 1, "notes": notes, "role": role,
        "seat": {"band": "gate", "position": 1}, "standing": {"kind": "planned"},
        "submissions": 0},
        "history": [{"seq": 1, "at": at, "actor": "t", "verb": "create"}],
        "line": {"card": card, "lane": lane, "stale": [], "state": "planned", "waits_on": []},
        "lineage": "l-1"})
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
            events: Vec::new(),
            histories: Vec::new(),
            claim: json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": CARD,
                "card_kind": "ship", "generation": 1, "lease_until": 4_000_000_000u64, "pins": [],
                "target": {"repository": "o/r", "branch": "card/demo/card-1"},
                "judges": {"kind": "pull", "patch": "0".repeat(40), "head": r,
                    "pull": "https://forge.example.invalid/o/r/pull/7"}}),
        }
    }

    fn plain(demand: Value) -> Self {
        let mut api = Api::ship(&"0".repeat(40), &[]);
        api.demand = demand;
        api
    }

    fn answer(&mut self, req: &Request) -> (u16, String) {
        let written = |receipt: Value| {
            json!({"repeated": false, "receipt": receipt, "opened": []}).to_string()
        };
        let path = req.path.split('?').next().unwrap_or_default();
        match (req.method.as_str(), path) {
            ("GET", "/health") => {
                let mut health = json!({"version": "0.1.0", "schema": 1, "min_client": "0.20.0"});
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
                match self.histories.iter().find(|(c, _)| c == card) {
                    Some((_, v)) => (200, v.to_string()),
                    None => (
                        200,
                        view(card, "ship", ship_role(), &self.notes, now()).to_string(),
                    ),
                }
            }
            ("POST", "/v1/epochs/demo/lanes/ship/starts") => (
                200,
                json!({"lane": "ship", "launch": req.json()["launch"]}).to_string(),
            ),
            ("POST", "/v1/epochs/demo/lanes/ship/claims") => (200, self.claim.to_string()),
            ("POST", p) if p.ends_with("/notes") => {
                self.notes
                    .push(req.json()["note"].as_str().unwrap().to_owned());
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
            ("POST", p) if p.ends_with("/faults") => {
                let lane = p.split('/').nth(5).unwrap_or_default().to_owned();
                self.events.push(
                    json!({"seq": 99, "at": now(), "actor": "run", "verb": "file",
                    "event": {"verb": "file", "reason": req.json()["reason"],
                        "filing": {"kind": "fault", "lane": lane}}}),
                );
                (200, written(json!({"kind": "filed", "bug": "bug-fault"})))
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
    let standin = StandIn::start(move |req, _| held.lock().unwrap().answer(req));
    (standin, state)
}

fn run(world: &World, url: &str, args: &[&str]) -> Output {
    let path = format!(
        "{}:{}",
        world.path("bin").display(),
        std::env::var("PATH").unwrap()
    );
    Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", world.path("tokens"))
        .env("CM_PATIENCE_SECONDS", "1")
        .env("CM_SHIP_MINUTE_MS", "40")
        .env("GH_STANDIN", world.path("gh"))
        .env("PATH", path)
        .args(["--epoch", "demo", "run", "--once"])
        .args(args)
        .output()
        .unwrap()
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
    world.gh(calls);
    let mut api = Api::ship(&world.r, notes);
    change(&mut api);
    let (standin, _) = serve(api, &world.path("tokens"));
    let out = run(
        world,
        &standin.url,
        &["--checkout", world.checkout.to_str().unwrap()],
    );
    let requests = standin.requests();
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

    fn asked(&self, says: &str) {
        assert_eq!(self.report.0, "asks", "{:?}", self.said());
        let reason = self.report.1["reason"].as_str().unwrap();
        assert!(reason.contains(says), "{reason:?}");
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

/// The checks pass, the head is armed, and the forge reports `queued` reads before the merge.
fn arms(w: &World, queued_reads: usize) -> Vec<(String, Vec<Value>)> {
    let mut reads = vec![ok(pr(&w.r))];
    reads.extend(std::iter::repeat_n(ok(queued(&w.r, "E1")), queued_reads));
    reads.push(ok(merged(&w.r, &w.merge)));
    vec![
        (READ.to_owned(), reads),
        (CHECKS.to_owned(), vec![passed()]),
        (status(&w.r), vec![ok(json!({}))]),
        (
            enqueue(&w.r),
            vec![ok(
                json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {"id": "E1"}}}}),
            )],
        ),
    ]
}

fn calls(owned: &[(String, Vec<Value>)]) -> Vec<(&str, Vec<Value>)> {
    owned.iter().map(|(k, v)| (k.as_str(), v.clone())).collect()
}

#[test]
fn a_squash_merge_of_the_reviewed_head_is_accepted() {
    let w = world();
    let s = ship(&w, &[], &calls(&arms(&w, 2)));
    s.accepted(&w.merge);
    assert_eq!(w.count(&enqueue(&w.r)), 1);
    assert_eq!(w.count(&status(&w.r)), 1);
    assert!(s.notes[0].starts_with(&format!("arming the merge queue for {}", w.r)));
    assert_eq!(
        s.notes[1],
        format!("armed the merge queue for {}, entry E1", w.r)
    );
    let writes: Vec<String> = w
        .log("log")
        .into_iter()
        .filter(|l| l != READ && l != CHECKS)
        .collect();
    assert_eq!(
        writes,
        [status(&w.r), enqueue(&w.r)],
        "cm/ship is posted on R before the enqueue"
    );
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
    assert!(w.log("log").is_empty(), "a forge call was made");
}

#[test]
fn a_login_the_forge_refuses_gives_the_claim_back_before_anything_is_written() {
    let w = world();
    let s = ship(
        &w,
        &[],
        &[(
            READ,
            vec![refused(
                4,
                "To get started with GitHub CLI, please run:  gh auth login",
            )],
        )],
    );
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
fn a_pull_request_that_conflicts_before_it_is_armed_is_a_fix() {
    let w = world();
    let conflicting = set(pr(&w.r), "mergeable", json!("CONFLICTING"));
    let s = ship(&w, &[], &[(READ, vec![ok(conflicting)])]);
    s.fixed("conflicts with the base");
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
        ok(queued(&w.r, "E1")),
        ok(queued(&w.merge, "E1")),
    ];
    c.push((DEQUEUE.to_owned(), vec![ok(json!({}))]));
    let s = ship(&w, &[], &calls(&c));
    s.fixed("the branch changed after review");
    assert_eq!(w.count(DEQUEUE), 1);
}

#[test]
fn a_head_moved_under_another_accounts_entry_takes_nothing_out() {
    let w = world();
    let theirs = set(
        pr(&w.merge),
        "mergeQueueEntry",
        entry("E9", LATER, "someone", &w.merge),
    );
    let notes = [format!("armed the merge queue for {}, entry E1", w.r)];
    let s = ship(&w, &notes, &[(READ, vec![ok(theirs)])]);
    s.fixed("the branch changed after review");
    assert_eq!(w.count(DEQUEUE), 0);
}

#[test]
fn a_required_check_that_timed_out_is_run_again_once() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.insert(1, ok(pr(&w.r)));
    c[1].1 = vec![ok(checks("TIMED_OUT", "fail")), passed()];
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(RERUN), 1);
    assert_eq!(s.notes[0], format!("retry used for {}", w.r));
}

#[test]
fn a_required_check_that_times_out_twice_is_an_ask() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![ok(checks("TIMED_OUT", "fail"))]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = ship(&w, &[], &c);
    s.asked("timed out or was cancelled");
    assert_eq!(w.count(RERUN), 1);
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

#[test]
fn a_failed_required_check_is_an_ask() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![ok(checks("FAILURE", "fail"))]),
    ];
    ship(&w, &[], &c).asked("the required check test");
}

#[test]
fn an_enqueue_refused_for_want_of_a_queue_gives_back_and_files_a_fault() {
    let w = world();
    let no_queue = set(pr(&w.r), "isMergeQueueEnabled", json!(false));
    let (posted, enqueued) = (status(&w.r), enqueue(&w.r));
    let c = [
        (READ, vec![ok(pr(&w.r)), ok(no_queue)]),
        (CHECKS, vec![passed()]),
        (posted.as_str(), vec![ok(json!({}))]),
        (
            enqueued.as_str(),
            vec![refused(
                1,
                "GraphQL: the merge queue is not enabled for this branch",
            )],
        ),
    ];
    let s = ship(&w, &[], &c);
    s.released("has no merge queue");
    let faults: Vec<&Request> = s
        .requests
        .iter()
        .filter(|r| r.path.ends_with("/lanes/ship/faults"))
        .collect();
    assert_eq!(faults.len(), 1, "no fault on the ship lane");
}

#[test]
fn a_pass_killed_between_the_enqueue_and_its_note_adopts_the_entry() {
    let w = world();
    let notes = [format!(
        "arming the merge queue for {} at 2026-01-01T00:00:00Z",
        w.r
    )];
    let mine = set(
        pr(&w.r),
        "mergeQueueEntry",
        entry("E1", "2026-01-01T00:00:05Z", "shipper", &w.r),
    );
    let c = [
        (READ, vec![ok(mine), ok(merged(&w.r, &w.merge))]),
        (CHECKS, vec![passed()]),
    ];
    let s = ship(&w, &notes, &c);
    s.accepted(&w.merge);
    assert_eq!(w.count(&enqueue(&w.r)), 0, "enqueued twice");
    assert_eq!(
        s.notes,
        [format!("armed the merge queue for {}, entry E1", w.r)]
    );
}

#[test]
fn an_arming_note_whose_call_never_landed_arms_again() {
    let w = world();
    let notes = [format!(
        "arming the merge queue for {} at 2026-01-01T00:00:00Z",
        w.r
    )];
    let s = ship(&w, &notes, &calls(&arms(&w, 1)));
    s.accepted(&w.merge);
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

#[test]
fn an_entry_another_account_made_is_left_alone() {
    let w = world();
    let theirs = set(
        pr(&w.r),
        "mergeQueueEntry",
        entry("E9", LATER, "someone", &w.r),
    );
    let c = [(READ, vec![ok(theirs)]), (CHECKS, vec![passed()])];
    let s = ship(&w, &[], &c);
    s.asked("which this script did not make");
    assert_eq!(w.count(DEQUEUE) + w.count(&enqueue(&w.r)), 0);
}

#[test]
fn an_entry_made_after_an_arming_note_by_another_account_is_left_alone() {
    let w = world();
    let notes = [format!(
        "arming the merge queue for {} at 2026-01-01T00:00:00Z",
        w.r
    )];
    let theirs = set(
        pr(&w.r),
        "mergeQueueEntry",
        entry("E1", "2026-01-01T00:00:05Z", "someone", &w.r),
    );
    let s = ship(&w, &notes, &[(READ, vec![ok(theirs)])]);
    s.asked("which this script did not make");
    assert!(s.notes.is_empty());
}

#[test]
fn an_entry_made_before_the_arming_note_is_not_this_scripts() {
    let w = world();
    let notes = [format!(
        "arming the merge queue for {} at 2026-01-01T00:00:10Z",
        w.r
    )];
    let early = set(
        pr(&w.r),
        "mergeQueueEntry",
        entry("E1", "2026-01-01T00:00:05Z", "shipper", &w.r),
    );
    let s = ship(&w, &notes, &[(READ, vec![ok(early)])]);
    s.asked("which this script did not make");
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

#[test]
fn a_drop_for_a_timed_out_check_buys_one_new_entry() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(dropped(&w.r, "CI timed out")),
        ok(queued(&w.r, "E2")),
        ok(merged(&w.r, &w.merge)),
    ];
    c[3].1 = vec![
        ok(json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {"id": "E1"}}}})),
        ok(json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {"id": "E2"}}}})),
    ];
    c.push((RUNS.to_owned(), vec![queue_runs()]));
    c.push((QUEUE_RUN.to_owned(), vec![queue_jobs("timed_out")]));
    let s = ship(&w, &[], &calls(&c));
    s.accepted(&w.merge);
    assert_eq!(w.count(&enqueue(&w.r)), 2);
    assert!(
        s.notes.contains(&format!("retry used for {}", w.r)),
        "{:?}",
        s.notes
    );
}

#[test]
fn a_drop_for_a_timed_out_check_after_the_retry_is_used_is_an_ask() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(pr(&w.r)),
        ok(dropped(&w.r, "CI timed out")),
    ];
    c[1].1 = vec![ok(checks("TIMED_OUT", "fail")), passed()];
    c.push((RERUN.to_owned(), vec![ok(json!({}))]));
    c.push((RUNS.to_owned(), vec![queue_runs()]));
    c.push((QUEUE_RUN.to_owned(), vec![queue_jobs("timed_out")]));
    let s = ship(&w, &[], &calls(&c));
    s.asked("the retry for this head is used");
    assert_eq!(w.count(&enqueue(&w.r)), 1);
}

#[test]
fn a_second_drop_files_the_bug_card() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1 = vec![
        ok(pr(&w.r)),
        ok(dropped(&w.r, "CI timed out")),
        ok(dropped(&w.r, "CI timed out")),
    ];
    c.push((RUNS.to_owned(), vec![queue_runs()]));
    c.push((QUEUE_RUN.to_owned(), vec![queue_jobs("timed_out")]));
    let s = ship(&w, &[], &calls(&c));
    s.asked("dropped the pull request (CI timed out)");
    assert_eq!(w.count(&enqueue(&w.r)), 2);
}

#[test]
fn a_drop_for_a_failed_check_files_the_bug_card() {
    let w = world();
    let mut c = arms(&w, 0);
    c[0].1 = vec![ok(pr(&w.r)), ok(dropped(&w.r, "a check failed"))];
    c.push((RUNS.to_owned(), vec![queue_runs()]));
    c.push((QUEUE_RUN.to_owned(), vec![queue_jobs("failure")]));
    let s = ship(&w, &[], &calls(&c));
    s.asked("test failure");
    assert!(!s.notes.iter().any(|n| n.starts_with("retry")));
}

#[test]
fn a_drop_for_a_conflict_is_a_fix() {
    let w = world();
    let mut c = arms(&w, 0);
    let conflicting = set(dropped(&w.r, "conflict"), "mergeable", json!("CONFLICTING"));
    c[0].1 = vec![ok(pr(&w.r)), ok(conflicting)];
    ship(&w, &[], &calls(&c)).fixed("conflicts with the base");
}

#[test]
fn a_pass_after_a_killed_one_has_two_hours_of_its_own() {
    let w = world();
    let notes = [
        format!("arming the merge queue for {} at 2020-01-01T00:00:00Z", w.r),
        format!("armed the merge queue for {}, entry E1", w.r),
    ];
    let mut reads = vec![ok(queued(&w.r, "E1")); 3];
    reads.push(ok(merged(&w.r, &w.merge)));
    let s = ship(&w, &notes, &[(READ, reads), (CHECKS, vec![passed()])]);
    s.accepted(&w.merge);
    assert_eq!(w.count(READ), 4);
}

#[test]
fn time_running_out_takes_out_its_own_entry_and_asks() {
    let w = world();
    let mut c = arms(&w, 1);
    c[0].1.pop();
    c.push((DEQUEUE.to_owned(), vec![ok(json!({}))]));
    let s = ship(&w, &[], &calls(&c));
    s.asked("two hours ran out");
    assert_eq!(w.count(DEQUEUE), 1);
    assert!(
        s.notes
            .last()
            .unwrap()
            .contains("took its entry E1 out of the queue")
    );
}

#[test]
fn checks_still_running_when_time_runs_out_end_in_an_ask() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![ok(checks("IN_PROGRESS", "pending"))]),
    ];
    let s = ship(&w, &[], &c);
    s.asked("two hours ran out");
    assert_eq!(w.count(&enqueue(&w.r)), 0);
}

/// Three starts on `build` that made no claim: a lane that will not start.
fn dead_lane() -> Api {
    let mut api = Api::plain(json!({"lanes": [lane("build", &[], Some(1), 0, 3)]}));
    api.copy_age = None;
    api.events = (1..=3)
        .map(|n| json!({"seq": n, "at": 1, "actor": "run", "verb": "start", "lane": "build", "launch": format!("l{n}")}))
        .collect();
    api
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
            stdout.contains("no --checkout: the pass works no script lane"),
            "{stdout}"
        );
    }
    let posts = |end: &str| {
        let r = standin.requests();
        r.iter()
            .filter(|r| r.method == "POST" && r.path.ends_with(end))
            .count()
    };
    assert_eq!((posts("/v1/copies"), posts("/faults")), (1, 1));
}

#[test]
fn a_fault_after_its_bug_card_shipped_waits_for_three_new_starts() {
    let w = world();
    let mut api = dead_lane();
    let fault = json!({"seq": 4, "at": 2, "actor": "run", "verb": "file",
        "event": {"verb": "file", "reason": "r", "filing": {"kind": "fault", "lane": "build"}}});
    api.events.push(fault);
    api.events.push(json!({"seq": 5, "at": 3, "actor": "run", "verb": "start", "lane": "build", "launch": "l5"}));
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(&w, &standin.url, &["--no-ship"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(
        !standin
            .requests()
            .iter()
            .any(|r| r.path.ends_with("/faults"))
    );
}

#[test]
fn with_no_ship_every_other_duty_runs_and_no_script_card_is_claimed() {
    let w = world();
    let mut api = dead_lane();
    api.demand = json!({"lanes": [lane("build", &["card-2"], Some(2), 0, 3), lane("ship", &[CARD], Some(1), 0, 0)]});
    let old = view("card-2", "build", work_role(&[]), &[], 1);
    api.histories.push(("card-2".to_owned(), old));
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
        "POST /v1/epochs/demo/lanes/build/stalls",
    ] {
        assert!(seen.iter().any(|s| s == want), "no {want}: {seen:?}");
    }
    assert!(
        !seen
            .iter()
            .any(|s| s.contains("/lanes/ship/starts") || s.contains("/lanes/ship/claims")),
        "{seen:?}"
    );
}

#[test]
fn with_no_checkout_no_script_card_is_claimed() {
    let w = world();
    let (standin, _) = serve(Api::ship(&w.r, &[]), &w.path("tokens"));
    let out = run(&w, &standin.url, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("no --checkout"));
    assert!(
        !standin
            .requests()
            .iter()
            .any(|r| r.path.contains("/lanes/ship/"))
    );
}

#[test]
fn one_failing_duty_does_not_stop_the_others() {
    let w = world();
    let (standin, _) = serve(dead_lane(), &w.path("tokens"));
    std::fs::remove_file(w.path("tokens/demo/read.jwt")).unwrap();
    let out = run(&w, &standin.url, &[]);
    let (_, err) = text(&out);
    assert!(!out.status.success());
    assert!(err.contains("these failed: faults"), "{err}");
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
        lane("owner", &["o1"], None, 0, 0),
        lane("ship", &[CARD], Some(1), 0, 0)]}));
    let (standin, _) = serve(api, &w.path("tokens"));
    let out = run(&w, &standin.url, &["--no-ship"]);
    let (stdout, err) = text(&out);
    assert!(out.status.success(), "{err}");
    let starts: Vec<&str> = stdout.lines().filter(|l| l.contains(": start ")).collect();
    assert_eq!(starts, ["build: start 1 for c2"]);
}

#[test]
fn a_stall_is_a_card_untouched_a_day_whose_dependencies_did_not_move() {
    let w = world();
    let mut api =
        Api::plain(json!({"lanes": [lane("build", &["old", "recent", "freed"], Some(3), 0, 0)]}));
    api.histories = vec![
        (
            "old".to_owned(),
            view("old", "build", work_role(&[]), &[], 1),
        ),
        (
            "recent".to_owned(),
            view("recent", "build", work_role(&[]), &[], now() - 3600),
        ),
        (
            "freed".to_owned(),
            view("freed", "build", work_role(&["dep"]), &[], 1),
        ),
        (
            "dep".to_owned(),
            view("dep", "build", work_role(&[]), &[], now()),
        ),
    ];
    let (standin, _) = serve(api, &w.path("tokens"));
    for _ in 0..2 {
        assert!(run(&w, &standin.url, &["--no-ship"]).status.success());
    }
    let stalls: Vec<Value> = standin
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/stalls"))
        .map(|r| r.json())
        .collect();
    assert_eq!(stalls.len(), 2, "{stalls:?}");
    assert_eq!(stalls[0], stalls[1], "a second pass sends another stall");
    assert_eq!(stalls[0]["card"], "old");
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
