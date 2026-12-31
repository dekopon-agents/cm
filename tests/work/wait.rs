//! A work result that gives back the claim until one fact holds.

use super::*;

const WAIT: &str = r#"echo change > src.txt
echo '{"type":"turn.completed","usage":{"input_tokens":5,"cached_input_tokens":2,"output_tokens":3}}'
printf '{"until":{"released":"lib"},"note":"Run the private check"}' > .cm/result.json"#;

fn usage() -> Value {
    json!({"input_tokens":5,"cached_input_tokens":2,"output_tokens":3})
}

fn wait() -> Value {
    json!({"until":{"released":"lib"},"note":"Run the private check","usage":usage()})
}

fn turn(dir: &Path, work: &Path, tokens: &Path, api: &StandIn, more: &[&str]) -> Output {
    let bin = forge(dir, OPENS_ONE);
    run(
        (&api.url, tokens),
        work,
        "lane-a",
        more,
        WAIT,
        &[("CM_PATIENCE_SECONDS", "0")],
        Some(&bin),
    )
}

#[test]
fn a_wait_pushes_only_the_branch_and_releases_once_with_usage() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let out = turn(dir.path(), &work, &tokens, &api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(!work.join(".cm/unsent.json").exists());
    let [release]: [Request; 1] = results(&api).try_into().unwrap();
    assert!(release.path.ends_with("/claim-1/release"));
    assert_eq!(release.json(), wait());
    let [record]: [Value; 1] = records(&tokens).try_into().unwrap();
    let runs: Vec<_> = api
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/runs"))
        .map(|r| r.json())
        .collect();
    let [run]: [Value; 1] = runs.try_into().unwrap();
    assert_eq!(record["delivery"]["id"], run["id"]);
    for key in ["input_tokens", "cached_input_tokens", "output_tokens"] {
        assert_eq!(record["usage"][key], usage()[key]);
        assert_eq!(run[key], usage()[key]);
    }
    let origin = dir.path().join("origin.git");
    let branch = "refs/heads/card/demo/card-1";
    assert_eq!(
        sh(&origin, &["show", &format!("{branch}:src.txt")]),
        "change"
    );
    assert_eq!(
        sh(&origin, &["rev-parse", branch]),
        sh(&work, &["rev-parse", "HEAD"])
    );
    assert_eq!(origin_main(&work), base);
    assert!(!sh(&origin, &["log", "-1", "--format=%B", branch]).contains("private check"));
    let log = std::fs::read_to_string(dir.path().join("gh.log")).unwrap();
    assert!(
        log.lines().all(|line| line.contains("--method GET")),
        "{log}"
    );
}

#[test]
fn a_failed_push_or_direct_work_gives_back_a_plain_release() {
    for direct in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
        let (args, cause) = if direct {
            (&["--direct"][..], "Only work on a card branch can wait")
        } else {
            tool(
                &dir.path().join("origin.git/hooks"),
                "pre-receive",
                "echo 'no pushes today' >&2; exit 1",
            );
            (&[][..], "no pushes today")
        };
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let out = turn(dir.path(), &work, &tokens, &api, args);
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(text(&out).1.contains(cause), "{:?}", text(&out));
        let [release]: [Request; 1] = results(&api).try_into().unwrap();
        assert!(release.path.ends_with("/release"));
        let body = release.json();
        assert!(body["reason"].as_str().unwrap().contains(cause), "{body}");
        assert_eq!(body, json!({"reason":body["reason"],"usage":usage()}));
        assert_eq!(origin_main(&work), base);
        assert_eq!(
            std::fs::read_to_string(work.join("src.txt")).unwrap(),
            "change\n"
        );
    }
}

#[test]
fn a_refused_wait_asks_with_the_refusal_and_usage() {
    for (status, code, sentence) in [
        (409, "already_met", "lib is already released"),
        (400, "bad_request", "unknown field until"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), move |req, _| {
            req.path
                .ends_with("/release")
                .then(|| (status, problem(code, sentence)))
        });
        let out = turn(dir.path(), &work, &tokens, &api, &[]);
        assert!(out.status.success(), "{:?}", text(&out));
        let [release, ask]: [Request; 2] = results(&api).try_into().unwrap();
        assert!(release.path.ends_with("/claim-1/release"));
        assert_eq!(release.json(), wait());
        assert!(ask.path.ends_with("/claim-1/asks"));
        let body = ask.json();
        assert_eq!(body["usage"], usage());
        let reason = body["reason"].as_str().unwrap();
        assert!(reason.contains(&format!("{code}: {sentence}")), "{reason}");
        assert!(reason.contains("Run the private check"), "{reason}");
        assert!(!work.join(".cm/unsent.json").exists());
    }
}

#[test]
fn an_unanswered_wait_is_resent_and_only_a_refusal_changes_it_to_an_ask() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let down = api(reply("work", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/release")
            .then(|| (503, problem("store", "down")))
    });
    let out = turn(dir.path(), &work, &tokens, &down, &[]);
    assert!(last_line(&out).starts_with("unsent:"), "{:?}", text(&out));
    let [release]: [Request; 1] = results(&down).try_into().unwrap();
    assert_eq!(release.json(), wait());
    let path = work.join(".cm/unsent.json");
    let saved = std::fs::read(&path).unwrap();
    let mut invalid: Value = serde_json::from_slice(&saved).unwrap();
    invalid["report"]["body"]["setup"] = json!(true);
    std::fs::write(&path, invalid.to_string()).unwrap();
    let out = resend(&down.url, &tokens, &work);
    assert!(text(&out).1.contains("no setup"), "{:?}", text(&out));
    assert_eq!(results(&down).len(), 1);
    std::fs::write(&path, &saved).unwrap();

    let taken = StandIn::start(|_, _| (403, problem("not_holder", "claim taken")));
    let out = resend(&taken.url, &tokens, &work);
    assert!(text(&out).1.contains("claim taken"), "{:?}", text(&out));
    assert_eq!(results(&taken).len(), 1);
    assert!(!path.exists());

    std::fs::write(&path, saved).unwrap();
    let refused = StandIn::start(|req, _| {
        if req.path.ends_with("/release") {
            (400, problem("bad_request", "unknown field until"))
        } else {
            (401, problem("token_expired", "renew"))
        }
    });
    let out = resend(&refused.url, &tokens, &work);
    assert!(last_line(&out).starts_with("unsent:"), "{:?}", text(&out));
    let [again, ask]: [Request; 2] = results(&refused).try_into().unwrap();
    assert_eq!(again.body, release.body);
    assert!(ask.path.ends_with("/asks"));
    assert!(
        ask.json()["reason"]
            .as_str()
            .unwrap()
            .contains("unknown field until")
    );
    let up = StandIn::start(|_, _| (200, receipt("asked")));
    let out = resend(&up.url, &tokens, &work);
    assert!(out.status.success(), "{:?}", text(&out));
    let [retried]: [Request; 1] = results(&up).try_into().unwrap();
    assert_eq!(retried.path, ask.path);
    assert_eq!(retried.body, ask.body);
    assert!(!path.exists());
}

#[test]
fn an_interrupted_wait_resends_the_same_release() {
    interrupted("/release", "released");
}

#[test]
fn an_interrupted_ask_resends_only_the_refusal_and_usage() {
    interrupted("/asks", "asked");
}

fn interrupted(route: &'static str, receipt_kind: &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), move |req, _| {
        (route == "/asks" && req.path.ends_with("/release"))
            .then(|| (409, problem("already_met", "lib is already released")))
    });
    // Stop the worker after the API sees the report but before it gets a receipt.
    let held = api.hold(1, move |req| req.path.ends_with(route));
    let bin = forge(dir.path(), OPENS_ONE);
    let mut child = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .args(["sh", "-c", WAIT])
        .spawn()
        .unwrap();
    let seen = wait_for(60, || results(&api).iter().any(|r| r.path.ends_with(route)));
    child.kill().unwrap();
    child.wait().unwrap();
    drop(held);
    assert!(seen, "no {route} request");
    let sent = results(&api);
    assert_eq!(sent[0].json(), wait());
    let last = sent.last().unwrap();
    assert_eq!(last.json()["usage"], usage());
    if route == "/asks" {
        assert!(
            last.json()["reason"]
                .as_str()
                .unwrap()
                .contains("already_met: lib is already released")
        );
    }

    let up = StandIn::start(move |_, _| (200, receipt(receipt_kind)));
    let out = resend(&up.url, &tokens, &work);
    assert!(out.status.success(), "{:?}", text(&out));
    let [retry]: [Request; 1] = results(&up).try_into().unwrap();
    assert_eq!(retry.path, last.path);
    assert_eq!(retry.body, last.body);
    assert!(!work.join(".cm/unsent.json").exists());
}

#[test]
fn a_claim_already_reported_does_not_get_an_ask() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |req, _| {
        req.path.ends_with("/release").then(|| {
            (
                409,
                problem("key_reused", "claim already reported otherwise"),
            )
        })
    });
    let out = turn(dir.path(), &work, &tokens, &api, &[]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("claim already reported otherwise"),
        "{:?}",
        text(&out)
    );
    assert_eq!(results(&api).len(), 1);
    assert!(!work.join(".cm/unsent.json").exists());
}

#[test]
fn a_cancelled_wait_leaves_the_branch_and_claim_alone() {
    cancelled_before_its_push("list", &[], WAIT);
}
