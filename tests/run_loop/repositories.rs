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

/// A harness that keeps its packet and accepts.
pub(super) const ACCEPT: &str = r#"
set -e
cat > packet-seen
echo '{"type":"item.completed","item":{"id":"one","type":"command_execution","exit_code":0}}'
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json
"#;

/// Files `card` in the lane table's checkout and its origin, for `repo`, and gives its view.
pub(super) fn filed(rig: &Rig, card: &str, repo: &str) -> String {
    filed_in(&rig.path("cards/work"), card, repo)
}

fn filed_in(checkout: &Path, card: &str, repo: &str) -> String {
    let text = format!("+++\nrepo = '{repo}'\n+++\n");
    let pin = commit(
        checkout,
        &[(&format!("demo/{card}.md"), &text)],
        "file a card",
    );
    let role = json!({
        "kind":"work","pin":1,"moves":0,"commits":[pin],"relies_on":[],
        "file":{"reference":format!("cmrn:demo:card/{card}@{pin}"),"hash":sha256(&text)}
    });
    card_view(card, "build", "work", role).to_string()
}

/// A preflight lane whose harness accepts, with `entries` under `[repositories]`.
fn preflight_settings(rig: &Rig, entries: &str) {
    rig.configure(&[("preflight", "codex-exec", "model-a", "high")]);
    rig.settings(&format!(
        "{}{}\n[repositories]\n{entries}",
        default_harnesses(),
        rig.lane_settings("preflight", "")
    ));
    tool(&rig.path("bin"), "harness", ACCEPT);
}

/// The API's answers about preflight cards, `<card>~pre~1`, each claimed only with a base and
/// for the repository `target_of` it.
pub(super) fn preflights(
    req: &Request,
    target_of: impl Fn(&str) -> &'static str,
) -> Option<(u16, String)> {
    if let Some(card) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
        let subject = card.strip_suffix("~pre~1")?;
        let role = json!({"kind":"preflight","pin":1});
        let mut view = card_view(card, "preflight", "preflight", role);
        view["line"]["subject"] = json!(subject);
        return Some((200, view.to_string()));
    }
    if req.path.ends_with("/claims") {
        let body = req.json();
        let Some(base) = body.get("base") else {
            return Some((409, problem("no_base", "need a client base")));
        };
        let card = body["card"].as_str().unwrap();
        let mut target = target(card, target_of(card));
        target["base"] = json!({"from":"client","commit":base});
        let claim = reply(card, "preflight", Some(target), None);
        return Some((200, claim.to_string()));
    }
    judged(req)
}

fn judged(req: &Request) -> Option<(u16, String)> {
    let card = req.path.strip_suffix("/result")?.rsplit_once("claim-")?.1;
    let receipt = json!({"kind":"judged","card":card,"verdict":"accept"});
    let body = json!({"repeated":false,"receipt":receipt,"opened":[]});
    Some((200, body.to_string()))
}

fn setup_path(rig: &Rig, lane: &str, claim: &Value) -> PathBuf {
    let launch = claim["launch"].as_str().unwrap();
    rig.path(&format!("logs/{lane}/{launch}.setup.json"))
}

fn setup_of(rig: &Rig, lane: &str, claim: &Value) -> Value {
    serde_json::from_slice(&fs::read(setup_path(rig, lane, claim)).unwrap()).unwrap()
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
    let unmapped = "git@github.com:a/z.git";
    let unmapped_tip = sh(&rig.path("origin.git"), &["rev-parse", "main"]);
    rig.github("a/z", "origin.git");
    let cards_origin = rig.path("cards/origin.git");
    let cards_tip = sh(&cards_origin, &["rev-parse", "main"]);
    let [x_origin, y_origin, cards_origin] =
        [&x_origin, &y_origin, &cards_origin].map(|path| path.to_str().unwrap());
    for (origin, other_commit) in [(x_origin, &y_base), (y_origin, &x_base)] {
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
echo '{"type":"item.completed","item":{"id":"one","type":"command_execution","exit_code":0}}'
case "$(cat packet-seen)" in
    review|preflight) printf '{"verdict":"accept","findings":[],"blocked":null}' ;;
    bug) printf '{"result":"none"}' ;;
    work) printf '{"ask":"test worker finished"}' ;;
    *) exit 1 ;;
esac > .cm/result.json
"#,
    );
    let cases = [
        ("review-x", "review", Some("A/X"), x_origin, &x_base),
        ("review-y", "review", Some("a/y"), y_origin, &y_base),
        ("bug-y", "bug", Some("a/y"), y_origin, &y_tip),
        ("preflight-x", "preflight", Some("a/x"), x_origin, &x_tip),
        ("work-y", "work", Some("a/y"), y_origin, &y_base),
        ("unmapped", "bug", Some("A/z"), unmapped, &unmapped_tip),
        ("no-target", "bug", None, cards_origin, &cards_tip),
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
    let trees = rig.path("trees.noindex/build");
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
            sh(&clone, &["config", "remote.origin.url"]),
            origin,
            "{card}"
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
pub(super) fn review_view(card: &str, read: Value) -> Value {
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
fn a_replace_posts_the_registered_child_commit_for_review_in_the_card_files_repository() {
    const BUG: &str = "x~bug~1";
    const REVIEW: &str = "x~bug~1~review~1";
    let rig = Rig::new();
    let subject = repository(&rig.path("x"), &[("source", "in x\n")]);
    let cards = rig.path("cards/work");
    let work = filed(&rig, "x", "a/x");
    let registered = commit(&cards, &[("demo/new.md", "new\n")], "the successor");
    commit(&cards, &[("later", "later\n")], "advance the card files");
    let origin = rig.path("cards/origin.git");
    rig.settings(&format!(
        "{}{}\n[repositories]\n\"a/x\" = {:?}",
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
        echo '{"type":"item.completed","item":{"id":"one","type":"command_execution","exit_code":0}}'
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
            "/v1/epochs/demo/cards/x" => (200, work.clone()),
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
        .env("CHILD_FILE", cards.join("demo/new.md"))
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
    let trees = rig.path("trees.noindex/build");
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
fn a_replace_is_reviewed_from_the_lane_tables_checkout_and_a_resume_from_the_cards_repository() {
    let rig = Rig::new();
    let x = repository(&rig.path("x"), &[("source", "in x\n")]);
    let resumed = commit(&x, &[("source", "fixed\n")], "fix x");
    let replaced = commit(
        &rig.path("cards/work"),
        &[("demo/new.md", "new\n")],
        "the successor",
    );
    let x_origin = rig.path("x/origin.git");
    let cards_origin = rig.path("cards/origin.git");
    let absent = Command::new("git")
        .current_dir(&x_origin)
        .args(["cat-file", "-e", &replaced])
        .status()
        .unwrap();
    assert!(!absent.success(), "{replaced} is in the card's repository");
    rig.settings(&format!(
        "{}{}\n[repositories]\n\"a/x\" = {x_origin:?}",
        default_harnesses(),
        rig.lane_settings("build", "")
    ));
    tool(&rig.path("bin"), "harness", ACCEPT);
    // Both review a bug card on a card whose repository is a/x.
    let cases = [
        ("x~bug~1~review~1", "replace", cards_origin, replaced),
        ("y~bug~1~review~1", "resume", x_origin, resumed),
    ];
    let cards = cases.each_ref().map(|(card, ..)| *card);
    let state = rig.basic(vec![lane("build", &cards, cards.len() as u32, 0)]);
    let trees = rig.path("trees.noindex/build");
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
fn no_base_claims_again_and_releases_a_target_edited_to_another_repository() {
    for mode in ["named", "mapped", "different"] {
        let rig = Rig::new();
        let origin = rig.path("origin.git");
        let other = rig.path("different.git");
        let entries = match mode {
            "named" => String::new(),
            "mapped" => format!("\"A/X\" = {origin:?}"),
            _ => format!("\"A/X\" = {other:?}"),
        };
        settings(&rig, &entries);
        // The file and the claim's target can write one name in two ways. In the last case the
        // file named another repository until the claim.
        let (repo, cloned) = match mode {
            "named" => ("A/X", "git@github.com:a/x.git"),
            "mapped" => ("a/x", origin.to_str().unwrap()),
            _ => ("a/old", "git@github.com:a/old.git"),
        };
        if mode != "mapped" {
            rig.github(&repo.to_ascii_lowercase(), "origin.git");
        }
        let work = filed(&rig, "work", repo);
        let state = rig.basic(vec![lane("build", &["work"], 1, 0)]);
        let trees = rig.path("trees.noindex/build");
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
                if req.path == "/v1/epochs/demo/cards/work" {
                    return (200, work.clone());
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
        assert_eq!(sh(&clone, &["config", "remote.origin.url"]), cloned);
        assert_eq!(clone.join("packet-seen").exists(), !different);
        if different {
            assert!(requests(&api, "/asks").is_empty());
            let reason = reason(&report[0]);
            for required in ["a/x", cloned, other.to_str().unwrap()] {
                assert!(reason.contains(required), "{reason}");
            }
            let setup = setup_of(&rig, "build", &claims[1]);
            assert_eq!(setup["setup"], "failed", "{setup}");
            assert_eq!(setup["stage"], "after_claim", "{setup}");
        } else {
            assert!(requests(&api, "/release").is_empty());
            assert_eq!(sh(&clone, &["rev-parse", "HEAD"]), tip);
        }
    }
}

#[test]
fn a_claim_that_needs_a_base_gets_it_from_its_cards_own_repository_the_first_time() {
    let rig = Rig::new();
    let work = repository(&rig.path("tools"), &[("source", "tools\n")]);
    let tools = rig.path("tools/origin.git");
    let app = rig.path("origin.git");
    let cards = rig.path("cards/origin.git");
    // The pin's hash tells y's file from another epoch's file of the same name.
    commit(
        &rig.path("cards/work"),
        &[("archive/demo/y.md", "+++\nrepo = 'a/app'\n+++\n")],
        "another y",
    );
    let views = [("x", "a/cards"), ("y", "A/Tools"), ("z", "a/app")]
        .map(|(card, repo)| (card, filed(&rig, card, repo)));
    // The pinned file names the repository, and that repository's main now is the base.
    commit(
        &rig.path("cards/work"),
        &[("demo/y.md", "+++\nrepo = 'a/app'\n+++\n")],
        "edit y again",
    );
    commit(&work, &[("source", "newer tools\n")], "advance");
    preflight_settings(
        &rig,
        &format!("'a/cards' = {cards:?}\n'a/app' = {app:?}\n'a/tools' = {tools:?}"),
    );
    let state = rig.basic(vec![lane(
        "preflight",
        &["x~pre~1", "y~pre~1", "z~pre~1"],
        3,
        0,
    )]);
    let api = StandIn::start(move |req, _| {
        if let Some(card) = req.path.strip_prefix("/v1/epochs/demo/cards/")
            && let Some((_, view)) = views.iter().find(|(name, _)| *name == card)
        {
            return (200, view.clone());
        }
        preflights(req, |card| match card {
            "x~pre~1" => "a/cards",
            "y~pre~1" => "a/tools",
            _ => "a/app",
        })
        .unwrap_or_else(|| state.answer(req))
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
    assert_eq!(claims.len(), 6, "{claims:?}");
    for (pair, (card, origin)) in
        claims
            .chunks(2)
            .zip([("x~pre~1", &cards), ("y~pre~1", &tools), ("z~pre~1", &app)])
    {
        let [refused, claim] = pair else {
            panic!("{pair:?}")
        };
        assert!(refused.get("base").is_none());
        assert_eq!(refused["launch"], claim["launch"]);
        assert_eq!(claim["card"], card);
        let tip = sh(origin, &["rev-parse", "main"]);
        assert_eq!(claim["base"], tip, "{card}");
        let dir = clone_path(&rig.path("trees.noindex/preflight"), claim);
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
fn a_pinned_commit_the_checkout_lacks_is_fetched_and_nothing_else_there_changes() {
    let rig = Rig::new();
    repository(&rig.path("tools"), &[("source", "tools\n")]);
    let tools = rig.path("tools/origin.git");
    preflight_settings(&rig, &format!("'a/tools' = {tools:?}"));
    // Someone's work in the checkout, on a branch of their own.
    let checkout = rig.path("cards/work");
    sh(&checkout, &["config", "fetch.prune", "true"]);
    sh(&checkout, &["fetch", "-q", "origin"]);
    sh(&checkout, &["switch", "-q", "-c", "draft"]);
    fs::write(checkout.join("staged"), "staged\n").unwrap();
    sh(&checkout, &["add", "staged"]);
    fs::write(checkout.join("README"), "edited\n").unwrap();
    let _ = fs::remove_file(checkout.join(".git/FETCH_HEAD"));
    // Another checkout registers the card and advances main and another branch.
    let elsewhere = rig.path("elsewhere");
    let origin = rig.path("cards/origin.git");
    sh(
        &rig.path(""),
        &["clone", "-q", origin.to_str().unwrap(), "elsewhere"],
    );
    for (key, value) in [("user.name", "t"), ("user.email", "t@example.invalid")] {
        sh(&elsewhere, &["config", key, value]);
    }
    let y = filed_in(&elsewhere, "y", "a/tools");
    let pin = sh(&elsewhere, &["rev-parse", "HEAD"]);
    sh(&elsewhere, &["push", "-q", "origin", "HEAD:other"]);
    sh(&elsewhere, &["tag", "tagged"]);
    sh(&elsewhere, &["push", "-q", "origin", "tagged"]);
    let has = || {
        let args = ["cat-file", "-e", &pin];
        let mut git = Command::new("git");
        let git = git.current_dir(&checkout).args(args).status();
        git.unwrap().success()
    };
    assert!(!has());
    let look = || {
        let index = fs::read(checkout.join(".git/index")).unwrap();
        let seen = [
            &["for-each-ref"][..],
            &["symbolic-ref", "HEAD"],
            &["--no-optional-locks", "status", "--porcelain"],
            &["ls-files"],
        ]
        .map(|args| sh(&checkout, args));
        let readme = fs::read_to_string(checkout.join("README")).unwrap();
        (
            index,
            seen,
            readme,
            checkout.join(".git/FETCH_HEAD").exists(),
        )
    };
    let before = look();
    let state = rig.basic(vec![lane("preflight", &["y~pre~1"], 1, 0)]);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/v1/epochs/demo/cards/y" => (200, y.clone()),
        _ => preflights(req, |_| "a/tools").unwrap_or_else(|| state.answer(req)),
    });
    let runner = rig.run(&api, "60");
    eprintln!("waiting for the first preflight claim without a base");
    let first = calls(&api, "/claims", 1)[0].json();
    let trees = rig.path("trees.noindex/preflight");
    // Only the worker creates this directory, after reading the pin. Registration
    // can fetch the same commit into the shared checkout while the worker runs.
    eprintln!("waiting for the worker to read the pin and start cloning");
    until(|| trees.is_dir().then_some(()));
    let head = clone_path(&trees, &first).join(".git/HEAD");
    eprintln!("waiting for the preflight clone's HEAD");
    until(|| head.is_file().then_some(()));
    eprintln!("waiting for the second preflight claim with a base");
    calls(&api, "/claims", 2);
    eprintln!("waiting for the preflight result");
    calls(&api, "/result", 1);
    runner.stop();
    assert!(requests(&api, "/release").is_empty());
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 2);
    assert_eq!(claims[1].json()["base"], sh(&tools, &["rev-parse", "main"]));
    assert!(has());
    assert!(look() == before, "{:?}", look().1);
}

#[test]
fn no_claim_is_held_when_the_cards_file_does_not_name_its_repository() {
    for case in ["hash", "commit", "header", "no origin", "no subject"] {
        let rig = Rig::new();
        preflight_settings(&rig, "");
        let mut view: Value = serde_json::from_str(&filed(&rig, "y", "a/tools")).unwrap();
        let file = &mut view["detail"]["role"]["file"];
        let mut pin = sh(&rig.path("cards/work"), &["rev-parse", "HEAD"]);
        let why = match case {
            "hash" => {
                file["hash"] = json!("0".repeat(64));
                "hashes to"
            }
            "commit" => {
                pin = "1".repeat(40);
                file["reference"] = json!(format!("cmrn:demo:card/y@{pin}"));
                "not our ref"
            }
            "header" => {
                let text = "+++\ntitle = 'y'\n+++\n";
                pin = commit(&rig.path("cards/work"), &[("demo/y.md", text)], "no repo");
                *file =
                    json!({"reference": format!("cmrn:demo:card/y@{pin}"), "hash": sha256(text)});
                "names no repo"
            }
            "no origin" => "no remote is named origin",
            _ => "y~pre~1 is about no card",
        };
        let view = view.to_string();
        let state = rig.basic(vec![lane("preflight", &["y~pre~1"], 1, 0)]);
        let next = Cell::new(0);
        let config = rig.path("cards/work/.git/config");
        let api = StandIn::start(move |req, _| match req.path.as_str() {
            "/v1/epochs/demo/cards/y" => {
                // Only after the loop started, which needs the origin.
                if case == "no origin" {
                    let text = fs::read_to_string(&config).unwrap();
                    fs::write(&config, text.replace("\"origin\"", "\"gone\"")).unwrap();
                }
                (200, view.clone())
            }
            // The API leaves a start with no claim to be made again.
            DEMAND => {
                next.set(next.get() + 1);
                (200, state.demand.to_string())
            }
            "/v1/epochs/demo/cards/y~pre~1" if case == "no subject" => {
                let role = json!({"kind":"preflight","pin":1});
                let view = card_view("y~pre~1", "preflight", "preflight", role);
                (200, view.to_string())
            }
            _ => preflights(req, |_| "a/tools").unwrap_or_else(|| state.answer(req)),
        });
        // A failed setup is tried again.
        let runner = rig.run(&api, "1");
        calls(&api, "/starts", 2);
        let claim = calls(&api, "/claims", 1)[0].json();
        until(|| setup_path(&rig, "preflight", &claim).exists().then_some(()));
        runner.stop();
        for claim in requests(&api, "/claims") {
            assert!(claim.json().get("base").is_none(), "{case}");
        }
        assert!(requests(&api, "/release").is_empty(), "{case}");
        assert!(!clone_path(&rig.path("trees.noindex/preflight"), &claim).exists());
        let setup = setup_of(&rig, "preflight", &claim);
        assert_eq!(setup["setup"], "failed", "{case}: {setup}");
        assert_eq!(setup["stage"], "before_claim", "{case}: {setup}");
        let launch = claim["launch"].as_str().unwrap();
        let log = fs::read_to_string(rig.path(&format!("logs/preflight/{launch}.log"))).unwrap();
        for said in [setup["reason"].as_str().unwrap(), &log] {
            assert!(said.contains(why), "{case}: {said}");
            if case != "no subject" {
                assert!(said.contains(&format!("card/y@{pin}")), "{case}: {said}");
                let checkout = rig.path("cards/work").canonicalize().unwrap();
                assert!(said.contains(checkout.to_str().unwrap()), "{case}: {said}");
            }
        }
    }
}

#[test]
fn a_base_for_a_bug_cards_review_follows_what_the_review_reads() {
    let rig = Rig::new();
    let tools = repository(&rig.path("tools"), &[("source", "tools\n")]);
    let resumed = sh(&tools, &["rev-parse", "HEAD"]);
    let tools = rig.path("tools/origin.git");
    let y = filed(&rig, "y", "a/tools");
    let replaced = sh(&rig.path("cards/work"), &["rev-parse", "HEAD"]);
    settings(&rig, &format!("'a/tools' = {tools:?}"));
    tool(&rig.path("bin"), "harness", ACCEPT);
    let cases = [
        ("y~bug~1~review~1", "resume", tools, resumed),
        (
            "y~bug~2~review~1",
            "replace",
            rig.path("cards/origin.git"),
            replaced,
        ),
    ];
    let cards = cases.each_ref().map(|(card, ..)| *card);
    let state = rig.basic(vec![lane("build", &cards, 2, 0)]);
    let served = cases
        .each_ref()
        .map(|(card, result, _, commit)| (*card, *result, commit.clone()));
    let api = StandIn::start(move |req, _| {
        let about = |mut view: Value, subject: &str| {
            view["line"]["subject"] = json!(subject);
            (200, view.to_string())
        };
        if let Some(card) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
            if card == "y" {
                return (200, y.clone());
            }
            if let Some((_, result, _)) = served.iter().find(|(name, ..)| *name == card) {
                let bug = card.strip_suffix("~review~1").unwrap();
                return about(reviews_result(card, result), bug);
            }
            assert_eq!(card, "y~bug~1", "a replace needs no card's file");
            let role = json!({"kind":"bug","why":"ask"});
            return about(card_view(card, "build", "gate", role), "y");
        }
        if req.path.ends_with("/claims") {
            let body = req.json();
            if body.get("base").is_none() {
                return (409, problem("no_base", "need a client base"));
            }
            let card = body["card"].as_str().unwrap();
            let (_, _, commit) = served.iter().find(|(name, ..)| *name == card).unwrap();
            let claim = reply(card, "review", Some(target(card, "a/tools")), Some(commit));
            return (200, claim.to_string());
        }
        judged(req).unwrap_or_else(|| state.answer(req))
    });
    let runner = rig.run(&api, "60");
    until(|| {
        (requests(&api, "/result").len() + requests(&api, "/release").len() == 2).then_some(())
    });
    runner.stop();
    assert!(requests(&api, "/release").is_empty());
    let claims = requests(&api, "/claims");
    for (card, _, origin, commit) in cases {
        let claim = claims
            .iter()
            .map(Request::json)
            .find(|body| body["card"] == card && body.get("base").is_some())
            .unwrap();
        assert_eq!(claim["base"], sh(&origin, &["rev-parse", "main"]), "{card}");
        let clone = clone_path(&rig.path("trees.noindex/build"), &claim);
        assert_eq!(
            sh(&clone, &["remote", "get-url", "origin"]),
            origin.to_str().unwrap()
        );
        assert_eq!(sh(&clone, &["rev-parse", "HEAD"]), commit);
    }
}

#[test]
fn a_lane_table_outside_a_checkout_with_an_origin_is_refused_at_start() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
    let checkout = rig.path("cards/work");
    let plain = rig.path("lanes.toml");
    fs::copy(checkout.join("lanes.toml"), &plain).unwrap();
    let refused = |lanes: &str, why: &str| {
        for extra in [&[][..], &["--check"]] {
            let mut command = rig.cmd(&api);
            command
                .args(["run", "--loop", "--every", "1", "--key"])
                .arg(&rig.key)
                .args(["--lanes", lanes, "--settings", "settings.toml"])
                .args(extra)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            // A loop that starts after all never exits, so wait no longer than a runner may.
            let out = Runner(Some(command.spawn().unwrap())).output();
            let err = text(&out).1;
            assert!(!out.status.success(), "{extra:?}: {err}");
            let said = format!("the lane table {lanes} must be in a Git checkout");
            assert!(err.contains(&said) && err.contains(why), "{extra:?}: {err}");
        }
    };
    refused("lanes.toml", "not a git repository");
    for (url, why) in [
        ("../origin.git", "must be an absolute path"),
        (
            "https://user@example.invalid/cards.git",
            "inline credentials",
        ),
    ] {
        sh(&checkout, &["remote", "set-url", "origin", url]);
        refused(LANES, why);
    }
    // Of several URLs, a fetch uses the first.
    let second = rig.path("cards/origin.git");
    let second = second.to_str().unwrap();
    sh(&checkout, &["remote", "set-url", "--add", "origin", second]);
    refused(LANES, "inline credentials");
    sh(&checkout, &["remote", "remove", "origin"]);
    refused(LANES, "no remote is named origin");
    assert!(api.requests().is_empty());
}

#[test]
fn a_ledger_setting_is_refused_with_what_replaced_it() {
    let rig = Rig::new();
    let api = rig.basic(Vec::new()).serve();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let check = || {
        rig.cmd(&api)
            .args(["run", "--loop", "--check", "--every", "1", "--key"])
            .arg(&rig.key)
            .args(["--lanes", LANES, "--settings", "settings.toml"])
            .output()
            .unwrap()
    };
    let accepted = check();
    assert!(accepted.status.success(), "{:?}", text(&accepted));
    rig.settings(&format!("ledger = 'a/cards'\n{settings}"));
    let out = check();
    assert!(!out.status.success());
    let err = text(&out).1;
    assert!(
        err.contains(
            "settings.toml: line 1, column 1: `ledger` is gone: cm reads the card files from the Git checkout the lane table is in. Delete this line"
        ),
        "{err}"
    );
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
        // With no target it is cloned from the card files, whose checkout gives this origin.
        if lane_bug {
            let url = origin.to_str().unwrap();
            sh(
                &rig.path("cards/work"),
                &["remote", "set-url", "origin", url],
            );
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
        let clone = clone_path(&rig.path("trees.noindex/build"), &claims[0].json());
        assert!(!clone.join("packet-seen").exists());
        assert!(!clone.join(".cm/claim.json").exists());
        let reason = reason(&releases[0]);
        let destination = if lane_bug {
            "repository holding the card files"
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
fn a_target_the_table_lacks_is_never_cloned_from_another_repository() {
    let rig = Rig::new();
    settings(&rig, &format!("\"a/x\" = {:?}", rig.path("origin.git")));
    let state = rig.basic(vec![lane("build", &["bug"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let target = Some(target("bug", "a/y"));
            return (200, reply("bug", "bug", target, None).to_string());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    let release = calls(&api, "/release", 1).remove(0);
    runner.stop();
    assert_eq!(release.json()["setup"], true);
    let reason = reason(&release);
    let named = "could not prepare repository a/y from \"git@github.com:a/y.git\": git clone";
    assert!(reason.contains(named), "{reason}");
    let claim = requests(&api, "/claims")[0].json();
    let clone = clone_path(&rig.path("trees.noindex/build"), &claim);
    assert!(!clone.exists(), "{}", clone.display());
    let setup = setup_of(&rig, "build", &claim);
    assert_eq!(setup["setup"], "failed", "{setup}");
}

#[test]
fn settings_with_a_lanes_retired_keys_start_nothing_and_name_each_line() {
    let rig = Rig::new();
    let marker = "SYNTHETIC_USERINFO";
    let origin = format!("origin = 'https://{marker}@example.invalid/r'");
    rig.settings(
        &[
            default_harnesses(),
            rig.lane_settings("build", &origin),
            format!("[lanes.ship]\ncheckout = 'work'\nlogs = 'https://{marker}@example.invalid'\n"),
        ]
        .concat(),
    );
    let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let (stdout, stderr) = text(&runner.stop());
    for delete in [
        "Delete these lines: `origin` under [lanes.build], `checkout` under [lanes.ship]",
        "beside the settings file. Delete these lines: `logs` under [lanes.ship]",
    ] {
        assert!(stderr.contains(delete), "{stderr}");
    }
    assert!(!format!("{stdout}{stderr}").contains(marker), "{stderr}");
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn unanswered_setup_releases_can_be_resent_without_replacing_a_prior_report() {
    for case in [
        "wrong-origin",
        "unread-review",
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
        rig.github("a/old", "origin.git");
        let work = filed(&rig, "work", "a/old");
        let state = rig.basic(vec![lane("build", &["work"], 1, 0)]);
        let trees = rig.path("trees.noindex/build");
        let protected = outside.clone();
        let claimed = Cell::new(false);
        let api = StandIn::start(move |req, _| {
            if req.path == "/v1/epochs/demo/cards/work" {
                if case == "unread-review" && claimed.get() {
                    return (404, problem("no_card", "no such card"));
                }
                return (200, work.clone());
            }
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
                if matches!(case, "wrong-origin" | "unread-review") {
                    if body.get("base").is_none() {
                        return (409, problem("no_base", "a work card needs a base"));
                    }
                    assert_eq!(body["base"], state.base);
                    target["base"] = json!({"from": "client", "commit": state.base});
                }
                claimed.set(true);
                let review = (case == "unread-review").then_some(state.base.as_str());
                let kind = if review.is_some() { "review" } else { "work" };
                return (200, reply("work", kind, Some(target), review).to_string());
            }
            if req.path.ends_with("/release") {
                return if matches!(case, "wrong-origin" | "unread-review" | "failed-checkout") {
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
        let clone = clone_path(&rig.path("trees.noindex/build"), &claim);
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
        let clone = clone_path(&rig.path("trees.noindex/build"), &claim);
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
    let trees = rig.path("trees.noindex/build");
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
