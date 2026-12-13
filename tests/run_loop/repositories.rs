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

fn clone_path(trees: &Path, request: &Value) -> PathBuf {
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
    review|preflight) printf '{"verdict":"accept","findings":[]}' ;;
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

#[test]
fn no_base_retries_the_same_launch_and_releases_a_base_from_the_wrong_origin() {
    for mode in ["empty", "same", "different"] {
        let rig = Rig::new();
        let fallback = rig.path("origin.git");
        let other = "https://user:SYNTHETIC?tail@example.invalid/different.git";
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
            assert!(!reason.contains("SYNTHETIC"));
            for required in [
                "a/x",
                fallback.to_str().unwrap(),
                "https://example.invalid/different.git",
            ] {
                assert!(reason.contains(required), "{reason}");
            }
        } else {
            assert!(requests(&api, "/release").is_empty());
            assert_eq!(sh(&clone, &["rev-parse", "HEAD"]), tip);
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
    for case in ["rewrite", "fetch", "mapped", "kept"] {
        let keep = matches!(case, "fetch" | "kept");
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
            if keep && req.path.ends_with("/release") {
                if case == "kept" {
                    return (401, problem("token_expired", "the token has expired"));
                }
                return (503, problem("store", "release is down"));
            }
            state.answer(req)
        });
        let url = format!("{}/remote.git", api.url);
        let mapped = url.replacen("://", &format!("://{marker}@"), 1);
        let mut command = if case == "fetch" {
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
        } else if case == "rewrite" {
            let mut command = rig.cmd(&api);
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("url.{mapped}.insteadOf"))
                .env("GIT_CONFIG_VALUE_0", &origin);
            command
        } else {
            settings(&rig, &format!("\"a/x\" = {mapped:?}"));
            if keep {
                // Git normally removes the destination after a 401. Leave a fresh
                // directory so the worker can retain an unanswered release.
                rig.git_wrapper(
                    &api,
                    r#"
for arg; do
    if [ "$arg" = clone ]; then
        "$CM_TEST_REAL_GIT" "$@"
        status=$?
        for dest; do :; done
        mkdir -p "$dest"
        exit "$status"
    fi
done
"#,
                )
            } else {
                rig.cmd(&api)
            }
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
        let end = if keep {
            "unsent: release got no final answer"
        } else {
            "is given back with what stopped it"
        };
        let log = until(|| {
            let log = fs::read_to_string(&log_path).unwrap();
            log.contains(end).then_some(log)
        });
        let (stdout, stderr) = text(&runner.stop());
        assert!(!requests(&api, "/remote.git/info/refs").is_empty());
        let reason = reason(release);
        if matches!(case, "mapped" | "kept") {
            assert_eq!(requests(&api, "/release").len(), 1);
            let destination = format!("repository a/x from {url:?}");
            assert!(reason.contains(&destination) && log.contains(&destination));
        }
        let (_, host) = api.url.split_once("://").unwrap();
        for (site, text) in [("release", &reason), ("worker log", &log)] {
            assert!(text.contains("repository a/x"), "{site}: {text}");
            assert!(text.contains("could not read Password"), "{site}: {text}");
            assert!(text.contains(host), "{site}: {text}");
        }
        let mut surfaces = vec![
            ("release", release.json().to_string()),
            ("worker log", log),
            (
                "setup record",
                fs::read_to_string(log_path.with_extension("setup.json")).unwrap(),
            ),
            ("runner stdout", stdout),
            ("runner stderr", stderr),
        ];
        if keep {
            let saved = fs::read_to_string(clone.join(".cm/unsent.json")).unwrap();
            let kept: Value = serde_json::from_str(&saved).unwrap();
            assert_eq!(kept["report"]["body"], release.json());
            surfaces.push(("saved release", saved));
        }
        leaks.extend(
            surfaces
                .iter()
                .filter_map(|(site, text)| text.contains(marker).then_some((case, *site))),
        );
        assert!(!clone.join("packet-seen").exists());
    }
    assert!(leaks.is_empty(), "URL userinfo exposed in {leaks:?}");
}

#[test]
fn malformed_clone_origins_stay_redacted_in_setup_failures() {
    let mut leaks = Vec::new();
    for (case, mapped, origin) in [
        ("lookup", true, "git://demo:SYNTHETIC@127.0.0.1/remote.git"),
        (
            "space",
            false,
            "http:////demo:SYNTHETIC TEST@127.0.0.1/remote.git",
        ),
        (
            "query",
            true,
            "http://demo:SYNTHETIC?tail@127.0.0.1/remote.git",
        ),
        (
            "fragment",
            false,
            "http://demo:SYNTHETIC#tail@127.0.0.1/remote.git",
        ),
    ] {
        let rig = Rig::new();
        if mapped {
            settings(&rig, &format!("\"a/x\" = {origin:?}"));
        } else {
            rig.settings(&format!(
                "{}{}\n[repositories]\n",
                default_harnesses(),
                rig.lane_origin("build", Path::new(origin), "")
            ));
        }
        let state = rig.basic(vec![lane("build", &["bug"], 1, 0)]);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/claims") {
                return (
                    200,
                    reply("bug", "bug", Some(target("bug", "a/x")), None).to_string(),
                );
            }
            if req.path.ends_with("/release") {
                return (401, problem("token_expired", "the token has expired"));
            }
            state.answer(req)
        });
        // Reproduce Git's scheme-less lookup error without a DNS request. Leave a
        // directory after either kind of failure so the release can be retained.
        let command = rig.git_wrapper(
            &api,
            r#"
for arg; do
    if [ "$arg" = clone ]; then
        for dest; do :; done
        for url; do
            case "$url" in
                git://*)
                    host=${url#git://}
                    echo "fatal: unable to look up ${host%%/*}" >&2
                    mkdir -p "$dest"
                    exit 128 ;;
            esac
        done
        "$CM_TEST_REAL_GIT" "$@"
        status=$?
        mkdir -p "$dest"
        exit "$status"
    fi
done
"#,
        );
        let runner = rig.run_with(command, "60");
        let release = &calls(&api, "/release", 1)[0];
        let claim = requests(&api, "/claims")[0].json();
        let clone = clone_path(&rig.path("trees/build"), &claim);
        let launch = claim["launch"].as_str().unwrap();
        let path = rig.path(&format!("logs/build/{launch}.log"));
        let log = until(|| {
            let log = fs::read_to_string(&path).unwrap();
            log.contains("unsent: release got no final answer")
                .then_some(log)
        });
        let (stdout, stderr) = text(&runner.stop());
        assert!(reason(release).contains("repository a/x"));
        assert!(reason(release).contains("127.0.0.1/remote.git"));
        if case == "lookup" {
            assert!(reason(release).contains("unable to look up"));
        }
        assert!(!clone.join("packet-seen").exists());
        for (site, text) in [
            ("release", release.json().to_string()),
            ("log", log),
            (
                "setup",
                fs::read_to_string(path.with_extension("setup.json")).unwrap(),
            ),
            (
                "saved",
                fs::read_to_string(clone.join(".cm/unsent.json")).unwrap(),
            ),
            ("stdout", stdout),
            ("stderr", stderr),
        ] {
            if text.contains("SYNTHETIC") || text.contains("demo:") {
                leaks.push((case, site));
            }
        }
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
    ] {
        let rig = Rig::new();
        settings(&rig, entries);
        let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, EVENTS, 1);
        let (_, stderr) = text(&runner.stop());
        assert!(stderr.contains("settings.toml"), "{stderr}");
        for diagnostic in diagnostics {
            assert!(stderr.contains(diagnostic), "{stderr}");
        }
        assert!(requests(&api, "/starts").is_empty());
    }
}

#[test]
fn origin_userinfo_stays_out_of_worker_arguments() {
    let rig = Rig::new();
    let origin = rig.path("origin.git");
    let marker = "SYNTHETIC_USERINFO";
    let fallback = format!("http://user:{marker}@example.invalid/fallback.git");
    // Exercise a transfer larger than the socket buffer.
    let unused = format!("http://user@example.invalid/{}.git", "x".repeat(512 * 1024));
    rig.settings(&format!(
        "{}{}\n[repositories]\n\"a/x\" = {origin:?}\n\"a/y\" = {unused:?}",
        default_harnesses(),
        rig.lane_origin("build", Path::new(&fallback), "")
    ));
    tool(
        &rig.path("bin"),
        "harness",
        &format!("ps -ww -p \"$PPID\" -o command= > worker-args\n{HARNESS}"),
    );
    let state = rig.basic(vec![lane("build", &["bug"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            assert!(req.json().get("base").is_none());
            return (
                200,
                reply("bug", "bug", Some(target("bug", "a/x")), None).to_string(),
            );
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let (stdout, stderr) = text(&runner.stop());
    let claim = requests(&api, "/claims")[0].json();
    let clone = clone_path(&rig.path("trees/build"), &claim);
    assert_eq!(
        sh(&clone, &["remote", "get-url", "origin"]),
        origin.to_str().unwrap()
    );
    assert_eq!(
        fs::read_to_string(clone.join("packet-seen")).unwrap(),
        "bug\n"
    );
    let args = fs::read_to_string(clone.join("worker-args")).unwrap();
    assert!(args.contains(" work ") && args.contains(" --clone-origins "));
    assert!(args.contains(claim["launch"].as_str().unwrap()));
    for value in [
        origin.to_str().unwrap(),
        "example.invalid",
        &fallback,
        marker,
    ] {
        assert!(!args.contains(value), "origin in worker arguments");
    }
    assert!(!stdout.contains(marker) && !stderr.contains(marker));
}

#[test]
fn a_worker_exiting_before_reading_origins_does_not_stop_the_loop() {
    let rig = Rig::new();
    settings(&rig, "");
    // Clap rejects this card before the worker reads even a small, buffered input.
    let api = rig.basic(vec![lane("build", &["bad/id"], 1, 0)]).serve();
    let runner = rig.run(&api, "1");
    let start = calls(&api, "/starts", 1)[0].json();
    calls(&api, DEMAND, 2);
    let (stdout, stderr) = text(&runner.stop());
    let launch = start["launch"].as_str().unwrap();
    let log = fs::read_to_string(rig.path(&format!("logs/build/{launch}.log"))).unwrap();
    assert!(log.contains("not an id"), "{log}");
    assert!(
        stderr.lines().any(|line| line.contains(launch)
            && line.contains("cm work")
            && line.contains("before acknowledging clone origins")),
        "{stderr}"
    );
    assert!(!stdout.contains(launch));
    assert!(requests(&api, "/claims").is_empty());
}

#[test]
fn incomplete_or_invalid_origins_get_no_acknowledgment_or_claim() {
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let rig = Rig::new();
    let api = rig.basic(Vec::new()).serve();
    let marker = "SYNTHETIC_USERINFO";
    for input in [
        format!(r#"{{"fallback":"http://{marker}@example.invalid/x","repositories":"#),
        format!(r#"{{"fallback":"/one","repositories":"http://{marker}@example.invalid/x"}}"#),
    ] {
        let (mut runner, worker) = UnixStream::pair().unwrap();
        runner.write_all(input.as_bytes()).unwrap();
        runner.shutdown(Shutdown::Write).unwrap();
        let out = rig
            .cmd(&api)
            .args([
                "work",
                "--clone-origins",
                "--worktree",
                "tree",
                "--lane",
                "build",
                "--launch",
                "test",
                "--card",
                "bug",
                "--",
                "harness",
            ])
            .stdin(OwnedFd::from(worker))
            .output()
            .unwrap();
        let (_, stderr) = text(&out);
        assert!(!out.status.success());
        assert!(stderr.contains("cannot read clone origins from stdin"));
        assert!(!stderr.contains(marker));
        assert_eq!(runner.read(&mut [0]).unwrap(), 0);
        assert!(requests(&api, "/claims").is_empty());
    }
}

#[test]
fn settings_errors_do_not_quote_origin_values() {
    let marker = "SYNTHETIC_USERINFO";
    let url = format!("http://{marker}@example.invalid/remote.git");
    for (settings, expected) in [
        (
            format!("[repositories]\n\"a/x\" = '/one'\n\"a/x\" = {url:?}"),
            "duplicate key \"a/x\"",
        ),
        (
            format!("repositories = {url:?}"),
            "invalid type, expected a map",
        ),
    ] {
        let rig = Rig::new();
        rig.settings(&settings);
        let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let (stdout, stderr) = text(&runner.stop());
        assert!(!stdout.contains(marker) && !stderr.contains(marker));
        assert!(stderr.contains(expected), "{stderr}");
        assert!(requests(&api, "/starts").is_empty());
    }
}
