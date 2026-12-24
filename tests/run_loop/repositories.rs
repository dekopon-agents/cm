//! Claim replies select the origin for loop workers, including failures before checkout.

use super::*;

pub(super) fn settings(rig: &Rig, entries: &str) {
    rig.settings(&format!(
        "{}{}\n[repositories]\n{entries}",
        default_harnesses(),
        rig.lane_settings("build", "")
    ));
}

pub(super) fn target(card: &str, repository: &str) -> Value {
    json!({"repository": repository, "branch": format!("card/demo/{card}")})
}

pub(super) fn reply(card: &str, kind: &str, target: Option<Value>, judged: Option<&str>) -> Value {
    let packet = format!("{kind}\n");
    let mut reply = json!({
        "kind": "claimed", "repeated": false, "claim": format!("claim-{card}"),
        "card": card, "card_kind": kind, "generation": 1,
        "lease_until": 4_000_000_000u64, "packet": packet, "pins": [],
    });
    if let Some(target) = target {
        reply["target"] = target;
    }
    if let Some(judged) = judged {
        reply["judges"] = json!({"kind": "commit", "commit": judged});
    }
    reply
}

pub(super) fn clone_path(trees: &Path, request: &Value) -> PathBuf {
    trees.join(request["launch"].as_str().unwrap())
}

fn reason(report: &Request) -> String {
    report.json()["reason"].as_str().unwrap().to_owned()
}

#[test]
fn claims_on_one_lane_select_their_origins_and_checkout_commits() {
    let rig = Rig::new();
    let x = repository(&rig.path("x"), &[("source", "in x\n")]);
    let y = repository(&rig.path("y"), &[("source", "in y\n")]);
    let x_base = sh(&x, &["rev-parse", "HEAD"]);
    let y_base = sh(&y, &["rev-parse", "HEAD"]);
    let x_tip = commit(&x, &[("source", "x updated\n")], "advance x");
    let y_tip = commit(&y, &[("source", "y updated\n")], "advance y");
    let x_origin = rig.path("x/origin.git");
    let y_origin = rig.path("y/origin.git");
    let fallback = rig.path("origin.git");
    let fallback_tip = sh(&fallback, &["rev-parse", "main"]);
    for (origin, other_commit) in [(&x_origin, &y_base), (&y_origin, &x_base)] {
        let absent = Command::new("git")
            .current_dir(origin)
            .args(["cat-file", "-e", other_commit])
            .status()
            .unwrap();
        assert!(!absent.success(), "{other_commit} exists in {origin:?}");
    }
    settings(
        &rig,
        &format!(
            "\"a/x\" = {x_origin:?}\n\"A/Y\" = {y_origin:?}\n\
             \"a/ssh\" = 'ssh://git@example.invalid/project.git'\n\
             \"a/scp\" = 'git@example.invalid:project.git'"
        ),
    );
    tool(
        &rig.path("bin"),
        "harness",
        r#"
set -e
cat > packet-seen
case "$(cat packet-seen)" in
    review|preflight) printf '{"verdict":"accept","findings":[],"blocked":null}' ;;
    bug) printf '{"result":"none"}' ;;
    work) printf '{"ask":"test worker finished"}' ;;
    *) exit 1 ;;
esac > .cm/result.json
"#,
    );
    let cases = [
        ("review-x", "review", Some("A/X"), &x_origin, &x_base),
        ("review-y", "review", Some("a/y"), &y_origin, &y_base),
        ("bug-y", "bug", Some("a/y"), &y_origin, &y_tip),
        ("preflight-x", "preflight", Some("a/x"), &x_origin, &x_tip),
        ("work-y", "work", Some("a/y"), &y_origin, &y_base),
        ("unmapped", "bug", Some("a/z"), &fallback, &fallback_tip),
        ("no-target", "bug", None, &fallback, &fallback_tip),
    ];
    let cards = cases.map(|(card, ..)| card);
    let replies: BTreeMap<_, _> = cases
        .iter()
        .map(|&(card, kind, repository, _, commit)| {
            let target = repository.map(|repository| {
                let mut target = target(card, repository);
                if kind == "work" {
                    target["base"] = json!({"from": "preflight", "commit": commit});
                }
                target
            });
            let judged = (kind == "review").then_some(commit.as_str());
            (card, reply(card, kind, target, judged))
        })
        .collect();
    let state = rig.basic(vec![lane("build", &cards, cards.len() as u32, 0)]);
    let trees = rig.path("trees/build");
    let api = StandIn::start({
        let trees = trees.clone();
        move |req, _| {
            if req.path.ends_with("/claims") {
                let body = req.json();
                assert!(body.get("base").is_none(), "{body}");
                assert!(!clone_path(&trees, &body).exists());
                let card = body["card"].as_str().unwrap();
                return (200, replies[card].to_string());
            }
            // A review judging a commit reads its card: these judge direct work.
            if let Some(card) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
                let commit = &replies[card]["judges"]["commit"];
                let read = json!({"kind": "commit", "commit": commit});
                return (200, review_view(card, read).to_string());
            }
            if let Some(claim) = req.path.strip_suffix("/result") {
                let card = claim
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .strip_prefix("claim-")
                    .unwrap();
                let body = req.json();
                let receipt = if body["kind"] == "verdict" {
                    json!({"kind": "judged", "card": card, "verdict": "accept"})
                } else {
                    json!({"kind": "submitted", "card": card, "submission": 1})
                };
                return (
                    200,
                    json!({"repeated": false, "receipt": receipt, "opened": []}).to_string(),
                );
            }
            state.answer(req)
        }
    });
    // Seven cards on one lane need a second pass because of the hourly start ceiling.
    let runner = rig.run(&api, "1");
    let results = calls(&api, "/result", 6);
    assert_eq!(calls(&api, "/asks", 1).len(), 1);
    runner.stop();
    assert!(requests(&api, "/release").is_empty());
    let claims = requests(&api, "/claims");
    let starts = requests(&api, "/starts");
    assert_eq!(claims.len(), cases.len());
    assert_eq!(starts.len(), cases.len());
    for (card, kind, _, origin, commit) in cases {
        let claim = claims
            .iter()
            .find(|req| req.json()["card"] == card)
            .unwrap()
            .json();
        assert!(
            starts
                .iter()
                .any(|start| start.json()["launch"] == claim["launch"])
        );
        let clone = clone_path(&trees, &claim);
        assert_eq!(
            sh(&clone, &["remote", "get-url", "origin"]),
            origin.to_str().unwrap()
        );
        assert_eq!(sh(&clone, &["rev-parse", "HEAD"]), *commit);
        assert_eq!(
            fs::read_to_string(clone.join("packet-seen"))
                .unwrap()
                .trim(),
            kind
        );
        let branch = sh(&clone, &["branch", "--show-current"]);
        if kind == "work" {
            assert_eq!(branch, format!("card/demo/{card}"));
        } else {
            assert!(branch.is_empty(), "{card} ran on {branch}");
        }
        if kind != "work" {
            let result = results
                .iter()
                .find(|req| req.path.ends_with(&format!("/claim-{card}/result")))
                .unwrap()
                .json();
            if kind == "preflight" {
                assert_eq!(result["target"], *commit);
                let file: Value =
                    serde_json::from_slice(&fs::read(clone.join(".cm/claim.json")).unwrap())
                        .unwrap();
                assert!(file["target"].get("base").is_none());
            }
            if kind == "bug" {
                assert_eq!(result["revision"]["commit"], *commit);
            }
        }
    }
}

/// A review card's view, reading a bug card's result.
pub(super) fn reviews_result(card: &str, result: &str) -> Value {
    review_view(
        card,
        json!({"kind":"result","result":result,"set":"0".repeat(64)}),
    )
}

/// A review card's view, reading `read`.
fn review_view(card: &str, read: Value) -> Value {
    let role = json!({"kind":"after","gate":"review","stage":1,"submission":1,"pin":1,"moves":0,
        "read":read});
    card_view(card, "build", "gate", role)
}

pub(super) fn card_view(card: &str, lane: &str, band: &str, role: Value) -> Value {
    json!({
        "detail":{"counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},
            "edits":0,"generation":1,"notes":[],"submissions":0,
            "role":role,"seat":{"band":band,"position":1},"standing":{"kind":"planned"}},
        "line":{"card":card,"lane":lane,"stale":[],"state":"planned","waits_on":[]},
        "history":[],"lineage":"l-1"
    })
}

#[test]
fn a_replace_posts_the_registered_child_commit_for_review_in_the_ledger() {
    const BUG: &str = "x~bug~1";
    const REVIEW: &str = "x~bug~1~review~1";
    let rig = Rig::new();
    let subject = repository(&rig.path("x"), &[("source", "in x\n")]);
    let ledger = repository(&rig.path("ledger"), &[("cards/demo/new.md", "new\n")]);
    let registered = sh(&ledger, &["rev-parse", "HEAD"]);
    commit(&ledger, &[("later", "later\n")], "advance the ledger");
    let origin = rig.path("ledger/origin.git");
    rig.settings(&format!(
        "ledger = 'a/ledger'\n{}{}\n[repositories]\n\"a/x\" = {:?}\n\"a/ledger\" = {origin:?}",
        default_harnesses(),
        rig.lane_settings("build", ""),
        rig.path("x/origin.git")
    ));
    tool(
        &rig.path("bin"),
        "harness",
        r#"
set -e
case "$(cat)" in
    bug)
        "$TEST_CM" child --worktree . --launch "${PWD##*/}" --on build --front --new-line \
            --file "$CHILD_FILE" --at "$CHILD_COMMIT"
        printf '{"result":"replace","reason":"split in two"}' > .cm/result.json ;;
    review)
        printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json ;;
esac
"#,
    );
    let state = RefCell::new(rig.basic(vec![lane("build", &[BUG], 1, 0)]));
    let submitted = RefCell::new(None::<String>);
    let api = StandIn::start(move |req, _| {
        let mut state = state.borrow_mut();
        match req.path.as_str() {
            "/v1/epochs/demo/lanes/build/claims" => {
                let body = req.json();
                let card = body["card"].as_str().unwrap();
                let target = Some(target(card, "a/x"));
                let reply = if card == BUG {
                    reply(BUG, "bug", target, None)
                } else {
                    assert_eq!(card, REVIEW);
                    reply(REVIEW, "review", target, submitted.borrow().as_deref())
                };
                (200, reply.to_string())
            }
            "/v1/epochs/demo/claims/claim-x~bug~1/children/new" => {
                let body = req.json();
                let at = body["file"]["commit"].as_str().unwrap();
                let receipt = json!({"kind":"created","card":"new"});
                let now = state.events[0]["at"].clone();
                state.events.push(json!({
                    "seq":2, "at":now, "actor":"t", "verb":"create", "receipt":receipt, "opened":[],
                    "event":{"verb":"create","lane":body["lane"],
                        "parent":{"card":BUG,"generation":1,"front":body["front"]},
                        "file":{"reference":format!("cmrn:demo:card/new@{at}"),"hash":body["file"]["hash"]}}
                }));
                (
                    200,
                    json!({"repeated":false,"receipt":receipt,"opened":[]}).to_string(),
                )
            }
            "/v1/epochs/demo/claims/claim-x~bug~1/result" => {
                submitted.replace(Some(
                    req.json()["revision"]["commit"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                ));
                state.demand["lanes"][0] = lane("build", &[BUG, REVIEW], 1, 0);
                state.answer(req)
            }
            "/v1/epochs/demo/cards/x~bug~1~review~1" => {
                (200, reviews_result(REVIEW, "replace").to_string())
            }
            "/v1/epochs/demo/claims/claim-x~bug~1~review~1/result" => {
                let receipt = json!({"kind":"judged","card":REVIEW,"verdict":"accept"});
                (
                    200,
                    json!({"repeated":false,"receipt":receipt,"opened":[]}).to_string(),
                )
            }
            _ => state.answer(req),
        }
    });
    let mut command = rig.cmd(&api);
    command
        .env("TEST_CM", env!("CARGO_BIN_EXE_cm"))
        .env("CHILD_FILE", ledger.join("cards/demo/new.md"))
        .env("CHILD_COMMIT", &registered);
    let runner = rig.run_with(command, "1");
    let result = calls(&api, "/result", 1)[0].json();
    assert_eq!(result["result"], "replace");
    assert_eq!(result["reason"], "split in two");
    assert_eq!(result["revision"]["commit"], registered);
    let children = requests(&api, "/children/new");
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].json()["front"], true);
    assert_eq!(children[0].json()["file"]["commit"], registered);
    let verdict = calls(&api, "/result", 2)[1].json();
    runner.stop();
    assert_eq!(verdict["verdict"], "accept");
    assert!(requests(&api, "/release").is_empty());
    assert!(requests(&api, "/faults").is_empty());
    let claims = requests(&api, "/claims");
    let trees = rig.path("trees/build");
    let bug = clone_path(&trees, &claims[0].json());
    assert_eq!(
        sh(&bug, &["rev-parse", "HEAD"]),
        sh(&subject, &["rev-parse", "HEAD"])
    );
    let review = clone_path(&trees, &claims[1].json());
    assert_eq!(
        sh(&review, &["remote", "get-url", "origin"]),
        origin.to_str().unwrap()
    );
    assert_eq!(sh(&review, &["rev-parse", "HEAD"]), registered);
}

#[test]
fn a_replace_is_reviewed_from_the_ledger_and_a_resume_from_the_cards_repository() {
    let rig = Rig::new();
    let x = repository(&rig.path("x"), &[("source", "in x\n")]);
    let ledger = repository(&rig.path("ledger"), &[("cards/old.md", "old\n")]);
    let resumed = commit(&x, &[("source", "fixed\n")], "fix x");
    let replaced = commit(&ledger, &[("cards/new.md", "new\n")], "the successor");
    let x_origin = rig.path("x/origin.git");
    let ledger_origin = rig.path("ledger/origin.git");
    let absent = Command::new("git")
        .current_dir(&x_origin)
        .args(["cat-file", "-e", &replaced])
        .status()
        .unwrap();
    assert!(!absent.success(), "{replaced} is in the card's repository");
    rig.settings(&format!(
        "ledger = 'A/Ledger'\n{}{}\n[repositories]\n\"a/x\" = {x_origin:?}\n\"a/ledger\" = {ledger_origin:?}",
        default_harnesses(),
        rig.lane_settings("build", "")
    ));
    tool(
        &rig.path("bin"),
        "harness",
        r#"
set -e
cat > packet-seen
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json
"#,
    );
    // Both review a bug card on a card whose repository is a/x.
    let cases = [
        ("x~bug~1~review~1", "replace", ledger_origin, replaced),
        ("y~bug~1~review~1", "resume", x_origin, resumed),
    ];
    let cards = cases.each_ref().map(|(card, ..)| *card);
    let state = rig.basic(vec![lane("build", &cards, cards.len() as u32, 0)]);
    let trees = rig.path("trees/build");
    let served = cases
        .each_ref()
        .map(|(card, result, _, commit)| (*card, *result, commit.clone()));
    let api = StandIn::start(move |req, _| {
        for (card, result, commit) in &served {
            let (card, result) = (*card, *result);
            if req.path.ends_with("/claims") && req.json()["card"] == card {
                let target = target(card, "a/x");
                return (
                    200,
                    reply(card, "review", Some(target), Some(commit)).to_string(),
                );
            }
            if req.path == format!("/v1/epochs/demo/cards/{card}") {
                return (200, reviews_result(card, result).to_string());
            }
            if req.path.ends_with(&format!("/claim-{card}/result")) {
                let receipt = json!({"kind": "judged", "card": card, "verdict": "accept"});
                return (
                    200,
                    json!({"repeated": false, "receipt": receipt, "opened": []}).to_string(),
                );
            }
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    let results = calls(&api, "/result", cases.len());
    runner.stop();
    assert!(requests(&api, "/release").is_empty());
    let claims = requests(&api, "/claims");
    for (card, _, origin, commit) in &cases {
        let claim = claims
            .iter()
            .find(|req| req.json()["card"] == *card)
            .unwrap()
            .json();
        let clone = clone_path(&trees, &claim);
        assert_eq!(
            sh(&clone, &["remote", "get-url", "origin"]),
            origin.to_str().unwrap(),
            "{card}"
        );
        assert_eq!(sh(&clone, &["rev-parse", "HEAD"]), *commit, "{card}");
        assert_eq!(
            fs::read_to_string(clone.join("packet-seen"))
                .unwrap()
                .trim(),
            "review"
        );
        let result = results
            .iter()
            .find(|req| req.path.ends_with(&format!("/claim-{card}/result")))
            .unwrap()
            .json();
        assert_eq!(result["verdict"], "accept", "{card}");
    }
}

#[test]
fn no_base_retries_the_same_launch_and_releases_a_base_from_the_wrong_origin() {
    for mode in ["empty", "same", "different"] {
        let rig = Rig::new();
        let fallback = rig.path("origin.git");
        let other = rig.path("different.git");
        let entries = match mode {
            "empty" => String::new(),
            "same" => format!("\"A/X\" = {fallback:?}"),
            _ => format!("\"A/X\" = {other:?}"),
        };
        settings(&rig, &entries);
        let state = rig.basic(vec![lane("build", &["work"], 1, 0)]);
        let trees = rig.path("trees/build");
        let tip = state.base.clone();
        let api = StandIn::start({
            let trees = trees.clone();
            move |req, _| {
                if req.path.ends_with("/claims") {
                    let body = req.json();
                    let clone = clone_path(&trees, &body);
                    if body.get("base").is_none() {
                        assert!(!clone.exists());
                        return (409, problem("no_base", "a work card needs a base"));
                    }
                    assert_eq!(body["base"], state.base);
                    assert_eq!(sh(&clone, &["rev-parse", "HEAD"]), state.base);
                    let mut target = target("work", "a/x");
                    target["base"] = json!({"from": "client", "commit": state.base});
                    return (200, reply("work", "work", Some(target), None).to_string());
                }
                state.answer(req)
            }
        });
        let runner = rig.run(&api, "60");
        let different = mode == "different";
        let route = if different { "/release" } else { "/asks" };
        calls(&api, route, 1);
        runner.stop();
        let report = requests(&api, route);
        assert_eq!(report.len(), 1);
        let starts = requests(&api, "/starts");
        assert_eq!(starts.len(), 1, "{mode}");
        let claims: Vec<_> = requests(&api, "/claims")
            .iter()
            .map(Request::json)
            .collect();
        assert_eq!(claims.len(), 2, "{mode}");
        let launch = &starts[0].json()["launch"];
        for claim in &claims {
            assert_eq!(claim["launch"], *launch);
            assert_eq!(claim["card"], "work");
        }
        assert!(claims[0].get("base").is_none());
        assert_eq!(claims[1]["base"], tip);
        let clone = clone_path(&trees, &claims[1]);
        assert_eq!(
            sh(&clone, &["remote", "get-url", "origin"]),
            fallback.to_str().unwrap()
        );
        assert_eq!(clone.join("packet-seen").exists(), !different);
        if different {
            assert!(requests(&api, "/asks").is_empty());
            let reason = reason(&report[0]);
            for required in ["a/x", fallback.to_str().unwrap(), other.to_str().unwrap()] {
                assert!(reason.contains(required), "{reason}");
            }
        } else {
            assert!(requests(&api, "/release").is_empty());
            assert_eq!(sh(&clone, &["rev-parse", "HEAD"]), tip);
        }
    }
}

#[test]
fn preflight_uses_the_pinned_repository_on_its_first_claim_and_keeps_the_default() {
    use sha2::{Digest, Sha256};

    let rig = Rig::new();
    let files = [
        ("cards/demo/x.md", "+++\nrepo = 'A/Ledger'\n+++\n"),
        ("cards/demo/y.md", "+++\nrepo = 'a/tools'\n+++\n"),
        ("cards/demo/z.md", "+++\nrepo = 'a/app'\n+++\n"),
        // The pin's hash distinguishes another file with the same name.
        ("archive/demo/y.md", "+++\nrepo = 'a/app'\n+++\n"),
    ];
    let ledger = repository(&rig.path("ledger"), &files);
    let pin = sh(&ledger, &["rev-parse", "HEAD"]);
    // The pinned file selects the repository, but its current main supplies the base.
    let main = commit(
        &ledger,
        &[("cards/demo/x.md", files[2].1)],
        "change repository",
    );
    let ledger = rig.path("ledger/origin.git");
    let app = rig.path("origin.git");
    repository(&rig.path("tools"), &[("source", "tools\n")]);
    let tools = rig.path("tools/origin.git");
    rig.configure(&[("preflight", "codex-exec", "model-a", "high")]);
    rig.settings(&format!(
        "ledger = 'a/ledger'\n{}{}\n[repositories]\n'a/ledger' = {ledger:?}\n'a/app' = {app:?}\n'a/tools' = {tools:?}",
        default_harnesses(),
        rig.lane_settings("preflight", "")
    ));
    tool(
        &rig.path("bin"),
        "harness",
        r#"
set -e
cat > packet-seen
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json
"#,
    );
    let cards = ["x~pre~1", "y~pre~1", "z~pre~1"];
    let state = rig.basic(vec![lane("preflight", &cards, 3, 0)]);
    let api = StandIn::start(move |req, _| {
        if let Some(card) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
            let view = if let Some(subject) = card.strip_suffix("~pre~1") {
                let role = json!({"kind":"preflight","pin":1});
                let mut view = card_view(card, "preflight", "preflight", role);
                view["line"]["subject"] = json!(subject);
                view
            } else {
                let path = format!("cards/demo/{card}.md");
                let (_, text) = files.iter().find(|(name, _)| *name == path).unwrap();
                let hash: String = Sha256::digest(text.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let role = json!({
                    "kind":"work","pin":1,"moves":0,"commits":[pin],"relies_on":[],
                    "file":{"reference":format!("cmrn:demo:card/{card}@{pin}"),"hash":hash}
                });
                card_view(card, "build", "work", role)
            };
            return (200, view.to_string());
        }
        if req.path.ends_with("/claims") {
            let body = req.json();
            let Some(base) = body.get("base") else {
                return (409, problem("no_base", "need a client base"));
            };
            let card = body["card"].as_str().unwrap();
            let mut target = target(
                card,
                match card {
                    "x~pre~1" => "a/ledger",
                    "y~pre~1" => "a/tools",
                    _ => "a/app",
                },
            );
            target["base"] = json!({"from":"client","commit":base});
            return (
                200,
                reply(card, "preflight", Some(target), None).to_string(),
            );
        }
        if let Some(path) = req.path.strip_suffix("/result") {
            let card = path.rsplit_once("claim-").unwrap().1;
            let receipt = json!({"kind":"judged","card":card,"verdict":"accept"});
            return (
                200,
                json!({"repeated":false,"receipt":receipt,"opened":[]}).to_string(),
            );
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    until(|| {
        (requests(&api, "/result").len() + requests(&api, "/release").len() == 3).then_some(())
    });
    runner.stop();
    assert!(requests(&api, "/release").is_empty());
    assert_eq!(requests(&api, "/starts").len(), 3);
    let claims: Vec<_> = requests(&api, "/claims")
        .iter()
        .map(Request::json)
        .collect();
    assert_eq!(claims.len(), 4, "{claims:?}");
    assert_eq!(claims[2]["card"], cards[2]);
    assert!(claims[2].get("base").is_none());
    assert_eq!(claims[2]["launch"], claims[3]["launch"]);
    for (claim, card, origin, tip) in [
        (&claims[0], cards[0], &ledger, main),
        (
            &claims[1],
            cards[1],
            &tools,
            sh(&tools, &["rev-parse", "main"]),
        ),
        (&claims[3], cards[2], &app, sh(&app, &["rev-parse", "main"])),
    ] {
        assert_eq!(claim["card"], card);
        assert_eq!(claim["base"], tip);
        let dir = clone_path(&rig.path("trees/preflight"), claim);
        assert_eq!(
            sh(&dir, &["remote", "get-url", "origin"]),
            origin.to_str().unwrap()
        );
        assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), tip);
        assert_eq!(
            fs::read_to_string(dir.join("packet-seen")).unwrap(),
            "preflight\n"
        );
    }
}

#[test]
fn preflight_retries_with_the_mapped_main_and_keeps_the_default_for_other_cards() {
    for restart in [false, true] {
        let rig = Rig::new();
        repository(&rig.path("other"), &[("source", "other\n")]);
        let other = rig.path("other/origin.git");
        let fallback = rig.path("origin.git");
        let configure = |origin: &Path| {
            rig.settings(&format!(
                "{}{}\n[repositories]\n'A/X' = {origin:?}\n'a/y' = {fallback:?}",
                default_harnesses(),
                rig.lane_settings("preflight", "")
            ));
        };
        rig.configure(&[("preflight", "codex-exec", "model-a", "high")]);
        configure(&other);
        tool(
            &rig.path("bin"),
            "harness",
            r#"
set -e
cat > packet-seen
git remote get-url origin > origin-seen
git rev-parse HEAD > head-seen
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json
"#,
        );
        let first = rig.basic(vec![lane("preflight", &["x"], 1, 0)]);
        let next = RefCell::new(rig.basic(vec![lane("preflight", &["x", "y"], 2, 0)]));
        let now = rig.now;
        let api = StandIn::start(move |req, _| {
            let mut next = next.borrow_mut();
            let released = next.events.len() > 1;
            if req.path.ends_with("/claims") {
                let body = req.json();
                let Some(base) = body.get("base") else {
                    return (409, problem("no_base", "need a client base"));
                };
                let card = body["card"].as_str().unwrap();
                let mut target = target(card, &format!("a/{card}"));
                target["base"] = json!({"from":"client", "commit":base});
                let mut claim = reply(card, "preflight", Some(target), None);
                if released && card == "x" {
                    claim["generation"] = json!(2);
                    claim["claim"] = json!("retry-x");
                }
                return (200, claim.to_string());
            }
            if req.path.ends_with("/claim-x/release") {
                // Replay the first launch and offer the released card alongside
                // a new card that still needs the default origin.
                let mut start = start_event(2, "preflight", now);
                start["launch"] = json!(first.starts.borrow()["preflight"].first().unwrap());
                let claim = claim_event(3, "preflight", now, &start["launch"], "x", 1);
                next.events
                    .extend([start, claim, release_event(4, now, "x", 1)]);
            }
            if let Some(path) = req.path.strip_suffix("/result") {
                let card = if path.ends_with("retry-x") { "x" } else { "y" };
                let receipt = json!({"kind":"judged", "card":card, "verdict":"accept"});
                return (
                    200,
                    json!({"repeated":false, "receipt":receipt, "opened":[]}).to_string(),
                );
            }
            if released {
                next.answer(req)
            } else {
                first.answer(req)
            }
        });
        let mut runner = rig.run(&api, if restart { "60" } else { "1" });
        let release = calls(&api, "/release", 1);
        assert!(release[0].path.ends_with("/claim-x/release"));
        assert_eq!(release[0].json()["setup"], true);
        let other = if restart {
            runner.stop();
            repository(&rig.path("moved"), &[("source", "new main\n")]);
            let moved = rig.path("moved/origin.git");
            configure(&moved);
            runner = rig.run(&api, "60");
            moved
        } else {
            other
        };
        until(|| {
            (requests(&api, "/result").len() + requests(&api, "/release").len() >= 3).then_some(())
        });
        runner.stop();
        assert_eq!(requests(&api, "/release").len(), 1);
        let starts = requests(&api, "/starts");
        assert_eq!(starts.len(), 3);
        let claims = requests(&api, "/claims");
        assert_eq!(claims.len(), 6);
        let trees = rig.path("trees/preflight");
        assert_eq!(
            claims[1].json()["base"],
            sh(&fallback, &["rev-parse", "main"])
        );
        assert!(
            !clone_path(&trees, &claims[1].json())
                .join("packet-seen")
                .exists()
        );
        for (index, card, origin, id) in
            [(1, "x", &other, "retry-x"), (2, "y", &fallback, "claim-y")]
        {
            let claim = claims[index * 2 + 1].json();
            let main = sh(origin, &["rev-parse", "main"]);
            assert_eq!(claim["launch"], starts[index].json()["launch"]);
            assert_eq!(claim["card"], card);
            assert_eq!(claim["base"], main);
            let clone = clone_path(&trees, &claim);
            let seen = |name| fs::read_to_string(clone.join(name)).unwrap();
            assert_eq!(seen("origin-seen").trim(), origin.to_str().unwrap());
            assert_eq!(seen("head-seen").trim(), main);
            let result = requests(&api, "/result")
                .into_iter()
                .find(|req| req.path.ends_with(&format!("/{id}/result")))
                .unwrap()
                .json();
            assert_eq!(result["verdict"], "accept");
            assert_eq!(result["target"], main);
            let launch = claim["launch"].as_str().unwrap();
            let log = rig.path(&format!("logs/preflight/{launch}.log"));
            until(|| {
                fs::read_to_string(&log)
                    .unwrap()
                    .contains("receipt.verdict=accept")
                    .then_some(())
            });
        }
    }
}

#[test]
fn a_claim_is_released_if_its_clone_or_post_clone_checks_fail() {
    for (case, expected) in [
        ("missing-origin", "does not exist"),
        ("lane-bug", "does not exist"),
        ("no-main", "couldn't find remote ref refs/heads/main"),
        ("not-ready", "holds a report that never reached the API"),
        ("checkout", "checkout failed in the selected worktree"),
    ] {
        let rig = Rig::new();
        let origin = rig.path("mapped/origin.git");
        match case {
            "no-main" => {
                repository(&rig.path("mapped"), &[("source", "no main\n")]);
                sh(&origin, &["branch", "-m", "other"]);
            }
            "not-ready" => {
                repository(&rig.path("mapped"), &[(".cm/unsent.json", "{}")]);
            }
            "checkout" => {
                repository(&rig.path("mapped"), &[("source", "checkout fixture\n")]);
            }
            _ => {}
        }
        let lane_bug = case == "lane-bug";
        if lane_bug {
            rig.settings(&format!(
                "{}{}\n[repositories]\n",
                default_harnesses(),
                rig.lane_origin("build", &origin, "")
            ));
        } else {
            settings(&rig, &format!("\"a/x\" = {origin:?}"));
        }
        let state = rig.basic(vec![lane("build", &["bug"], 1, 0)]);
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let api_attempts = attempts.clone();
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/claims") {
                assert!(req.json().get("base").is_none());
                let target = (!lane_bug).then(|| target("bug", "a/x"));
                return (200, reply("bug", "bug", target, None).to_string());
            }
            if req.path.ends_with("/release") && req.json()["setup"] != true {
                api_attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            state.answer(req)
        });
        let runner = if case == "checkout" {
            let command = rig.git_wrapper(
                &api,
                r#"
for arg; do
    if [ "$arg" = checkout ]; then
        echo 'checkout failed in the selected worktree' >&2
        exit 1
    fi
done
"#,
            );
            rig.run_with(command, "60")
        } else {
            rig.run(&api, "60")
        };
        calls(&api, "/release", 1);
        runner.stop();
        let releases = requests(&api, "/release");
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].json()["setup"], true, "{case}");
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "{case}"
        );
        assert_eq!(requests(&api, "/starts").len(), 1);
        assert!(requests(&api, "/result").is_empty());
        assert!(requests(&api, "/asks").is_empty());
        let claims = requests(&api, "/claims");
        assert_eq!(claims.len(), 1);
        let clone = clone_path(&rig.path("trees/build"), &claims[0].json());
        assert!(!clone.join("packet-seen").exists());
        assert!(!clone.join(".cm/claim.json").exists());
        let reason = reason(&releases[0]);
        let destination = if lane_bug {
            "lane build"
        } else {
            "repository a/x"
        };
        assert!(reason.contains(expected), "{case}: {reason}");
        if case == "checkout" {
            // At this point the destination is already cloned and named by its launch path.
            assert!(reason.contains(clone.to_str().unwrap()), "{reason}");
            continue;
        }
        for required in [destination, origin.to_str().unwrap()] {
            assert!(reason.contains(required), "{case}: {reason}");
        }
    }
}

#[test]
fn unanswered_setup_releases_can_be_resent_without_replacing_a_prior_report() {
    for case in [
        "wrong-origin",
        "no-main",
        "failed-checkout",
        "prior-report",
        "unsafe-folder",
        "existing-launch-dir",
        "existing-launch-link",
        "no-clone",
    ] {
        let rig = Rig::new();
        let origin = rig.path("mapped/origin.git");
        let outside = rig.path("outside");
        let prior = "{\"kept\":\"prior report\"}";
        match case {
            "no-main" => {
                repository(&rig.path("mapped"), &[("source", "no main\n")]);
                sh(&origin, &["branch", "-m", "other"]);
            }
            "failed-checkout" => {
                repository(
                    &rig.path("mapped"),
                    &[
                        (".gitattributes", "source filter=fail\n"),
                        ("source", "data\n"),
                    ],
                );
            }
            "prior-report" => {
                repository(&rig.path("mapped"), &[(".cm/unsent.json", prior)]);
            }
            "unsafe-folder" => {
                let work = repository(&rig.path("mapped"), &[("source", "no main\n")]);
                fs::create_dir(&outside).unwrap();
                std::os::unix::fs::symlink(&outside, work.join(".cm")).unwrap();
                commit(&work, &[], "link .cm outside the clone");
                sh(&origin, &["branch", "-m", "other"]);
            }
            "existing-launch-dir" | "existing-launch-link" => {
                repository(&rig.path("mapped"), &[("source", "data\n")]);
            }
            _ => {}
        }
        settings(&rig, &format!("\"a/x\" = {origin:?}"));
        let state = rig.basic(vec![lane("build", &["work"], 1, 0)]);
        let trees = rig.path("trees/build");
        let protected = outside.clone();
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/claims") {
                let body = req.json();
                let clone = clone_path(&trees, &body);
                match case {
                    "existing-launch-dir" => {
                        fs::create_dir_all(&clone).unwrap();
                        fs::write(clone.join("existing"), "keep this folder").unwrap();
                    }
                    "existing-launch-link" => {
                        fs::create_dir_all(&trees).unwrap();
                        fs::create_dir(&protected).unwrap();
                        fs::write(protected.join("existing"), "keep this folder").unwrap();
                        std::os::unix::fs::symlink(&protected, &clone).unwrap();
                    }
                    _ => {}
                }
                let mut target = target("work", "a/x");
                if case == "wrong-origin" {
                    if body.get("base").is_none() {
                        return (409, problem("no_base", "a work card needs a base"));
                    }
                    assert_eq!(body["base"], state.base);
                    target["base"] = json!({"from": "client", "commit": state.base});
                }
                return (200, reply("work", "work", Some(target), None).to_string());
            }
            if req.path.ends_with("/release") {
                return if matches!(case, "wrong-origin" | "failed-checkout") {
                    (503, problem("store", "release is down"))
                } else {
                    (401, problem("token_expired", "the token has expired"))
                };
            }
            state.answer(req)
        });
        let mut command = rig.cmd(&api);
        if case == "failed-checkout" {
            command
                .env("LC_ALL", "C")
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "filter.fail.smudge")
                .env("GIT_CONFIG_VALUE_0", "false")
                .env("GIT_CONFIG_KEY_1", "filter.fail.required")
                .env("GIT_CONFIG_VALUE_1", "true");
        }
        let runner = rig.run_with(command, "60");
        let release = &calls(&api, "/release", 1)[0];
        assert_eq!(release.json()["setup"], true, "{case}");
        runner.stop();
        let claims = requests(&api, "/claims");
        let claim = claims.last().unwrap().json();
        let clone = clone_path(&rig.path("trees/build"), &claim);
        if case == "failed-checkout" {
            let reason = reason(release);
            assert!(reason.contains("repository a/x"), "{reason}");
            assert!(
                reason.contains("Clone succeeded, but checkout failed"),
                "{reason}"
            );
            assert_eq!(
                sh(&clone, &["rev-parse", "HEAD"]),
                sh(&origin, &["rev-parse", "HEAD"])
            );
        }
        let path = clone.join(".cm/unsent.json");
        let log_path = rig.path(&format!(
            "logs/build/{}.log",
            claim["launch"].as_str().unwrap()
        ));
        let end = match case {
            "prior-report" => ".cm/unsent.json:",
            "unsafe-folder" => ".cm is not a directory",
            "no-clone" | "existing-launch-dir" | "existing-launch-link" => "refused token_expired",
            _ => "unsent: release got no final answer",
        };
        let limit = Instant::now() + Duration::from_secs(8);
        loop {
            let log = fs::read_to_string(&log_path).unwrap();
            if log.lines().last().is_some_and(|line| line.contains(end)) {
                break;
            }
            assert!(Instant::now() < limit, "{case}: {log}");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!clone.join("packet-seen").exists());
        assert!(!clone.join(".cm/claim.json").exists());
        match case {
            "prior-report" => {
                assert_eq!(fs::read_to_string(&path).unwrap(), prior);
                continue;
            }
            "unsafe-folder" => {
                assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
                continue;
            }
            "no-clone" => {
                assert!(!clone.exists());
                continue;
            }
            "existing-launch-dir" | "existing-launch-link" => {
                assert!(!clone.join(".cm").exists());
                assert_eq!(
                    fs::read_to_string(clone.join("existing")).unwrap(),
                    "keep this folder"
                );
                continue;
            }
            _ => {}
        }
        let kept: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(kept["signer"], "lane");
        assert_eq!(kept["claim"], "claim-work");
        assert_eq!(kept["launch"], claim["launch"]);
        assert_eq!(kept["report"]["body"], release.json());
        let ready = rig.basic(Vec::new()).serve();
        let resent = rig
            .cmd(&ready)
            .args(["work", "--resend", "--worktree"])
            .arg(&clone)
            .output()
            .unwrap();
        assert!(resent.status.success(), "{case}: {:?}", text(&resent));
        let resent = requests(&ready, "/release");
        assert_eq!(resent.len(), 1);
        assert_eq!(resent[0].path, release.path);
        assert_eq!(resent[0].json(), release.json());
        assert!(!path.exists());
    }
}

#[test]
fn clone_and_fetch_diagnostics_omit_userinfo_from_logs_and_release_reports() {
    let mut leaks = Vec::new();
    for during_fetch in [false, true] {
        let rig = Rig::new();
        let marker = "SYNTHETIC_USERINFO";
        let origin = rig.path("origin.git");
        settings(&rig, &format!("\"a/x\" = {origin:?}"));
        let state = rig.basic(vec![lane("build", &["bug"], 1, 0)]);
        let api = StandIn::start(move |req, _| {
            if req.path.starts_with("/remote.git/") {
                return (401, String::new());
            }
            if req.path.ends_with("/claims") {
                assert!(req.json().get("base").is_none());
                return (
                    200,
                    reply("bug", "bug", Some(target("bug", "a/x")), None).to_string(),
                );
            }
            if during_fetch && req.path.ends_with("/release") {
                return (503, problem("store", "release is down"));
            }
            state.answer(req)
        });
        let url = format!("{}/remote.git", api.url);
        let mut command = if during_fetch {
            let mut command = rig.git_wrapper(
                &api,
                r#"
for arg; do
    if [ "$arg" = fetch ]; then
        exec "$CM_TEST_REAL_GIT" -c "url.$CM_TEST_URL.insteadOf=$CM_TEST_ORIGIN" "$@"
    fi
done
"#,
            );
            command
                .env("CM_TEST_URL", &url)
                .env("CM_TEST_ORIGIN", &origin)
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "credential.helper")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!("!f() {{ echo username={marker}; }}; f"),
                );
            command
        } else {
            let mut command = rig.cmd(&api);
            let rewritten = url.replacen("://", &format!("://{marker}@"), 1);
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("url.{rewritten}.insteadOf"))
                .env("GIT_CONFIG_VALUE_0", &origin);
            command
        };
        command
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_ASKPASS")
            .env_remove("SSH_ASKPASS");
        let runner = rig.run_with(command, "60");
        let release = &calls(&api, "/release", 1)[0];
        assert_eq!(release.json()["setup"], true);
        let saved = requests(&api, "/claims");
        let claim = saved[0].json();
        let clone = clone_path(&rig.path("trees/build"), &claim);
        let log_path = rig.path(&format!(
            "logs/build/{}.log",
            claim["launch"].as_str().unwrap()
        ));
        let end = if during_fetch {
            "unsent: release got no final answer"
        } else {
            "is given back with what stopped it"
        };
        let log = until(|| {
            let log = fs::read_to_string(&log_path).unwrap();
            log.contains(end).then_some(log)
        });
        let (stdout, stderr) = text(&runner.stop());
        let reason = reason(release);
        let (_, host) = api.url.split_once("://").unwrap();
        for (site, text) in [("release", &reason), ("worker log", &log)] {
            assert!(text.contains("repository a/x"), "{site}: {text}");
            assert!(text.contains("could not read Password"), "{site}: {text}");
            assert!(text.contains(host), "{site}: {text}");
        }
        let mut surfaces = vec![
            ("release", reason),
            ("worker log", log),
            ("runner stdout", stdout),
            ("runner stderr", stderr),
        ];
        if during_fetch {
            let saved = fs::read_to_string(clone.join(".cm/unsent.json")).unwrap();
            let kept: Value = serde_json::from_str(&saved).unwrap();
            assert_eq!(kept["report"]["body"], release.json());
            surfaces.push(("saved release", saved));
        }
        leaks.extend(
            surfaces
                .iter()
                .filter_map(|(site, text)| text.contains(marker).then_some((during_fetch, *site))),
        );
        assert!(!clone.join("packet-seen").exists());
    }
    assert!(leaks.is_empty(), "URL userinfo exposed in {leaks:?}");
}

#[test]
fn an_interrupted_loop_leaves_its_worker_to_retry_a_claim_before_cloning() {
    let rig = Rig::new();
    let origin = rig.path("origin.git");
    settings(&rig, &format!("\"a/x\" = {origin:?}"));
    let state = rig.basic(vec![lane("build", &["bug"], 1, 0)]);
    let (disconnect, first_reply) = mpsc::channel();
    let first = RefCell::new(None);
    let trees = rig.path("trees/build");
    let api = StandIn::start_with({
        let trees = trees.clone();
        move |req, _| {
            if req.path.ends_with("/claims") {
                let body = req.json();
                assert!(body.get("base").is_none());
                assert!(!clone_path(&trees, &body).exists());
                if let Some(retried) = &*first.borrow() {
                    assert_eq!(&body, retried);
                    let mut claimed = reply("bug", "bug", Some(target("bug", "a/x")), None);
                    claimed["repeated"] = json!(true);
                    return Reply::Answer(200, claimed.to_string());
                }
                first.replace(Some(body));
                first_reply.recv_timeout(WAIT).unwrap();
                return Reply::Disconnect;
            }
            state.answer(req).into()
        }
    });
    let runner = rig.run(&api, "60");
    let first_claim = calls(&api, "/claims", 1);
    // The single-threaded stand-in may have the runner's next duty queued behind this claim.
    runner.interrupt();
    disconnect.send(()).unwrap();
    runner.finish();
    calls(&api, "/asks", 1);
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 2);
    let claim = first_claim[0].json();
    assert_eq!(claim["launch"], starts[0].json()["launch"]);
    assert!(clone_path(&trees, &claim).join("packet-seen").is_file());
    assert!(requests(&api, "/release").is_empty());
}

#[test]
fn invalid_repository_origins_and_duplicate_names_prevent_starts() {
    for (entries, diagnostics) in [
        (
            "\"a/one\" = 'relative/path'",
            &["a/one", "absolute path"][..],
        ),
        (
            "\"a/one\" = '/somewhere'\n\"A/ONE\" = '/elsewhere'",
            &["a/one", "A/ONE", "same repository"],
        ),
        (
            "\"a/one\" = 'relative/path'\n\"a/two\" = 5\n\"A/TWO\" = ''",
            &[
                "a/one",
                "a/two",
                "A/TWO",
                "absolute path",
                "same repository",
            ],
        ),
        (
            "\"a/one\" = '/one'\n\"a/one\" = '/two'",
            &["a/one", "duplicate key"],
        ),
        (
            "\"a/one\" = '/one'\n\"a/two\" = 'relative'\n[references]\n\"A/one\" = 'copy'\n\"a/three\" = '/three'\n\"a/two\" = 5",
            &[
                "repositories entry \"a/two\"",
                "references entry \"A/one\": must be an absolute path",
                "references entry \"a/three\" has no [repositories] entry",
                "references entry \"a/two\": must be an absolute path",
            ],
        ),
    ] {
        let rig = Rig::new();
        settings(&rig, entries);
        let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let (_, stderr) = text(&runner.stop());
        assert!(stderr.contains("settings.toml"), "{stderr}");
        for diagnostic in diagnostics {
            assert!(stderr.contains(diagnostic), "{stderr}");
        }
        assert!(requests(&api, "/starts").is_empty());
    }
}

#[test]
fn repository_routing_refuses_inline_credentials_without_printing_them() {
    for case in [
        "unused-mapping",
        "selected-mapping",
        "fallback",
        "duplicate",
        "wrong-type",
    ] {
        let rig = Rig::new();
        let origin = rig.path("origin.git");
        let marker = "SYNTHETIC_USERINFO";
        let url = format!("http://{marker}@127.0.0.1:1/remote.git");
        let (entries, lane_config, expected) = match case {
            "unused-mapping" => (
                format!("\"a/x\" = {origin:?}\n\"a/y\" = {url:?}"),
                rig.lane_settings("build", ""),
                "repositories entry \"a/y\": origin must not contain inline credentials",
            ),
            "selected-mapping" => (
                format!("\"a/x\" = {url:?}"),
                rig.lane_settings("build", ""),
                "repositories entry \"a/x\": origin must not contain inline credentials",
            ),
            "fallback" => (
                format!("\"a/x\" = {origin:?}"),
                format!(
                    "\n[lanes.build]\norigin = {url:?}\nworktrees = 'trees/build'\nlogs = 'logs/build'\n"
                ),
                "lane \"build\": origin must not contain inline credentials",
            ),
            "duplicate" => (
                format!("\"a/x\" = {origin:?}\n\"a/x\" = {url:?}"),
                rig.lane_settings("build", ""),
                "duplicate key \"a/x\"",
            ),
            _ => (String::new(), String::new(), "invalid type, expected a map"),
        };
        if case == "wrong-type" {
            rig.settings(&format!("repositories = {url:?}"));
        } else {
            rig.settings(&format!(
                "{}{lane_config}\n[repositories]\n{entries}",
                default_harnesses()
            ));
        }
        let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let (stdout, stderr) = text(&runner.stop());
        assert!(!stdout.contains(marker), "{case}: {stdout}");
        assert!(!stderr.contains(marker), "{case}: printed URL userinfo");
        assert!(stderr.contains("settings.toml"), "{case}: {stderr}");
        assert!(stderr.contains(expected), "{case}: {stderr}");
        assert!(requests(&api, "/starts").is_empty(), "{case}");
        assert!(!rig.path("logs").exists(), "{case}");
    }
}
