//! A push can pass without uploading its floor until a released client catches up.
use super::*;
use release_paths::{Did, main_line};

const WORKFLOW: &str = "floor_workflow = \"checks.yml\"";

fn push(id: u64, ended: Option<&str>, attempt: u32) -> Value {
    let mut run = run(id, "Tests", ended, attempt);
    run["event"] = json!("push");
    run["head_branch"] = json!("main");
    run["path"] = json!(".github/workflows/checks.yml");
    run
}

fn tested(forge: &Forge, commit: u32, ended: Option<&str>, attempt: u32) {
    let mut other = push(999, Some("success"), 1);
    other["path"] = json!(".github/workflows/other.yml");
    let run = push(u64::from(commit) + 800, ended, attempt);
    forge.ci(&sha(commit), &[other, run]);
}

fn rerun(id: u64) -> String {
    format!("run rerun {id} -R {REPO}")
}

fn document_at(forge: &Forge, commit: u32) {
    let mut doc: Value = serde_json::from_str(&api_document(&["/v1/new"])).unwrap();
    doc["info"] = json!({"version":"0.1.0"});
    forge.contents(REPO, SERVES, &sha(commit), &doc.to_string());
}

fn matching(rig: &Rig, forge: &Forge) {
    client_ready(rig, "0.5.0");
    let mut doc: Value = serde_json::from_str(&api_document(&["/v1/new"])).unwrap();
    doc["info"] = json!({"version":"0.5.0"});
    forge.contents(OTHER, DOCUMENT, "client-0.5.0", &doc.to_string());
}

/// One landing, with no release or deploy in flight. A matching client is ready.
fn waiting() -> (Rig, Forge, StandIn, String) {
    let rig = Rig::new();
    let forge = Forge::new(&rig);
    forge.released(&sha(10));
    forge.runs(&[]);
    forge.history("", &sha(9), main_line(&[(101, Did::Landed)], 10), None);
    forge.files(101, &["src/lib.rs"]);
    tested(&forge, 101, Some("success"), 1);
    document_at(&forge, 101);
    let ledger = repository(&rig.path("ledger"), &[("cards/README", "cards\n")]);
    let (api, _) = serve_deploy(&rig, live(&sha(42)));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(
        &settings
            .replace("enabled = true", "enabled = false")
            .replace(
                "every = 6",
                &format!(
                    "every = 1\npaths = [\"src/\"]\n{WORKFLOW}\nowner_cards = \"{}/cards\"",
                    ledger.display()
                ),
            )
            .replace("chart_tag_prefix = \"chart-\"", ""),
    );
    wait_for_client(&rig, &forge);
    let path = document_workflow(&rig);
    forge.answer(&path, json!({"workflow_runs":[]}));
    matching(&rig, &forge);
    (rig, forge, api, path)
}

fn landed(forge: &Forge) {
    forge.history(
        "",
        &sha(9),
        main_line(&[(102, Did::Landed), (101, Did::Landed)], 10),
        None,
    );
    forge.files(102, &["src/lib.rs"]);
    tested(forge, 102, Some("success"), 1);
    document_at(forge, 102);
}

fn question(rig: &Rig, api: &StandIn, commit: u32, reason: &str) {
    let filed = requests(api, "/register");
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0].json()["lane"], "disputes");
    let card = filed[0]
        .path
        .strip_suffix("/register")
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap();
    let file = sh(
        &rig.path("ledger/origin.git"),
        &["show", &format!("main:store/factory/cards/demo/{card}.md")],
    );
    for part in [
        "dekopon",
        &sha(commit),
        &format!("run {}", commit + 800),
        reason,
    ] {
        assert!(file.contains(part), "{part}: {file}");
    }
    assert!(!file.contains("999"), "{file}");
}

#[test]
fn the_first_green_push_above_the_source_runs_once_then_its_floor_cuts_the_release() {
    let (rig, forge, api, path) = waiting();
    forge.history(
        "",
        &sha(9),
        main_line(
            &[(103, Did::Plain), (102, Did::Plain), (101, Did::Landed)],
            10,
        ),
        None,
    );
    forge.ci(&sha(101), &[]);
    for n in [102, 103] {
        forge.files(n, &["docs/news"]);
        tested(&forge, n, Some("success"), 1);
    }
    // Even an extra route compatible with the older document requires a new client.
    client_ready(&rig, "0.4.0");
    let mut old: Value = serde_json::from_str(&api_document(&[])).unwrap();
    old["info"] = json!({"version":"0.4.0"});
    forge.contents(OTHER, DOCUMENT, "client-0.4.0", &old.to_string());
    forge.after().answer(
        &path,
        json!({"workflow_runs":[{"status":"completed","created_at":rfc3339(unix_now() - 540)}]}),
    );
    passes(&rig, &api, 2);
    passes(&rig, &api, 1);
    let fetch = format!("workflow run fetch.yml -R {OTHER} --ref main");
    assert_eq!(writes(&rig), [fetch.as_str()]);
    // Another success appeared on the source while the client was catching up.
    tested(&forge, 101, Some("success"), 1);
    matching(&rig, &forge);
    passes(&rig, &api, 3);
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig), [fetch.clone(), rerun(902)]);
    assert!(requests(&api, "/register").is_empty());
    tested(&forge, 102, Some("success"), 2);
    forge.floor(902, "patch");
    passes(&rig, &api, 1);
    assert_eq!(
        writes(&rig),
        [fetch, rerun(902), cut(&sha(101), "0.122.1", None)]
    );
    assert!(kept(&rig)["floor_wait"].is_null());
}

#[test]
fn a_second_run_without_a_floor_or_red_asks_once_across_restarts_and_landings() {
    for ended in ["success", "failure", "cancelled"] {
        let (rig, forge, api, _) = waiting();
        passes(&rig, &api, 1);
        tested(&forge, 101, None, 2);
        passes(&rig, &api, 2);
        assert!(requests(&api, "/register").is_empty());
        tested(&forge, 101, Some(ended), 2);
        passes(&rig, &api, 2);
        question(&rig, &api, 101, ended);
        landed(&forge);
        passes(&rig, &api, 2);
        tested(&forge, 102, Some("failure"), 2);
        passes(&rig, &api, 2);
        question(&rig, &api, 101, ended);
        assert_eq!(writes(&rig), [rerun(901), rerun(902)]);
    }
}

#[test]
fn a_newer_floor_on_restart_still_reports_the_earlier_retry() {
    for (ended, uploaded) in [("failure", false), ("success", false), ("success", true)] {
        let (rig, forge, api, _) = waiting();
        passes(&rig, &api, 1);
        assert_eq!(writes(&rig), [rerun(901)]);

        // Both runs finish before the loop sees either result.
        forge.answer(
            &format!("repos/{REPO}/actions/runs/901"),
            push(901, Some(ended), 2),
        );
        if uploaded {
            forge.floor(901, "minor");
        }
        landed(&forge);
        forge.floor(902, "patch");
        passes(&rig, &api, 1);
        assert_eq!(writes(&rig), [rerun(901), cut(&sha(102), "0.122.1", None)]);
        assert!(kept(&rig)["floor_wait"].is_null());
        passes(&rig, &api, 1);
        if uploaded {
            assert!(requests(&api, "/register").is_empty());
        } else {
            question(&rig, &api, 101, ended);
        }
    }
}

#[test]
fn a_failed_question_push_survives_a_restart_and_a_newer_floor() {
    let (rig, forge, api, _) = waiting();
    passes(&rig, &api, 1);
    tested(&forge, 101, Some("failure"), 2);
    let hook = rig.path("ledger/origin.git/hooks/pre-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    executable(&hook, "#!/bin/sh\nexit 1\n");
    let log = passes(&rig, &api, 1);
    has_line(&log, "was not filed, trying again next pass");
    assert!(requests(&api, "/register").is_empty());

    landed(&forge);
    forge.floor(902, "patch");
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig), [rerun(901), cut(&sha(102), "0.122.1", None)]);
    assert!(kept(&rig)["floor_wait"].is_null());
    assert!(requests(&api, "/register").is_empty());

    fs::remove_file(hook).unwrap();
    passes(&rig, &api, 2);
    passes(&rig, &api, 1);
    question(&rig, &api, 101, "failure");
}

#[test]
fn the_first_lookup_finds_the_floor_push_beyond_a_full_page_of_other_runs() {
    let mut runs = Vec::new();
    for id in 1000..1100 {
        let mut run = push(id, Some("success"), 1);
        run["event"] = json!("workflow_dispatch");
        runs.push(run);
    }
    for uploaded in [false, true] {
        let (rig, forge, api, _) = waiting();
        forge.ci(&sha(101), &runs);
        forge.answer(
            &format!(
                "repos/{REPO}/actions/workflows/checks.yml/runs?event=push&head_sha={}\
                 &branch=main&status=success&per_page=10",
                sha(101)
            ),
            json!({"workflow_runs":[push(901, Some("success"), 1)]}),
        );
        let mut expected = Vec::new();
        if !uploaded {
            let path = format!("repos/{REPO}/actions/runs/901");
            forge.answer(&path, push(901, Some("success"), 1));
            passes(&rig, &api, 2);
            expected.push(rerun(901));
            assert_eq!(writes(&rig), expected);
            forge.answer(&path, push(901, Some("success"), 2));
        }
        forge.floor(901, "patch");
        passes(&rig, &api, 1);
        expected.push(cut(&sha(101), "0.122.1", None));
        assert_eq!(writes(&rig), expected);
        assert!(requests(&api, "/register").is_empty());
    }
}

#[test]
fn the_selected_push_can_leave_the_listing_before_the_client_is_ready() {
    let (rig, forge, api, _) = waiting();
    client_released(&rig, &forge, "0.4.0", &["/v1/gone"]);
    passes(&rig, &api, 1);
    matching(&rig, &forge);
    forge.ci(&sha(101), &[push(903, Some("success"), 1)]);
    let path = format!("repos/{REPO}/actions/runs/901");
    forge.answer(&path, push(901, Some("success"), 1));
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig).last(), Some(&rerun(901)));
    forge.answer(&path, push(901, Some("success"), 2));
    forge.floor(901, "patch");
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig).last(), Some(&cut(&sha(101), "0.122.1", None)));
}

#[test]
fn check_names_a_misspelled_retry_in_the_floor_wait() {
    let (rig, _forge, api, _) = waiting();
    passes(&rig, &api, 1);
    let mut rows = journal(&rig, "release");
    let wait = &mut rows["dekopon"]["floor_wait"];
    wait["rety"] = wait["retry"].take();
    write_journal(&rig, "release", &json!({"releases":rows}));
    let out = rig
        .run_with_args(rig.cmd(&api), "60", &["--check"])
        .output();
    assert!(!out.status.success());
    let why = text(&out).1;
    assert!(why.contains("unknown field `rety`"), "{why}");
}

#[test]
fn an_hour_of_different_documents_names_the_route_and_run_once() {
    let (rig, forge, api, path) = waiting();
    client_released(&rig, &forge, "0.4.0", &["/v1/gone"]);
    forge.answer(
        &path,
        json!({"workflow_runs":[{"status":"in_progress","created_at":rfc3339(unix_now())}]}),
    );
    passes(&rig, &api, 1);
    let age = |minutes: u64| {
        let mut rows = journal(&rig, "release");
        rows["dekopon"]["floor_wait"]["since"] = json!(unix_now() - minutes * 60);
        write_journal(&rig, "release", &json!({"releases":rows}));
    };
    age(59);
    passes(&rig, &api, 1);
    assert!(requests(&api, "/register").is_empty());
    age(61);
    landed(&forge);
    passes(&rig, &api, 2);
    passes(&rig, &api, 1);
    question(&rig, &api, 102, "GET /v1/gone");
    assert!(writes(&rig).is_empty());
    matching(&rig, &forge);
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig), [rerun(902)]);
}

#[test]
fn only_a_configured_green_push_to_main_starts_a_wait() {
    let (rig, forge, api, _) = waiting();
    for end in [None, Some("failure"), Some("cancelled")] {
        tested(&forge, 101, end, 1);
        passes(&rig, &api, 1);
    }
    let mut runs = Vec::new();
    for (field, value) in [
        ("event", "workflow_dispatch"),
        ("event", "pull_request"),
        ("head_branch", "side"),
        ("path", ".github/workflows/test.yml"),
    ] {
        let mut run = push(800 + runs.len() as u64, Some("success"), 1);
        run[field] = json!(value);
        runs.push(run);
    }
    forge.ci(&sha(101), &runs);
    passes(&rig, &api, 2);
    tested(&forge, 101, Some("success"), 1);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace(WORKFLOW, ""));
    passes(&rig, &api, 1);
    assert!(kept(&rig)["floor_wait"].is_null());
    assert!(requests(&api, "/register").is_empty());
    assert!(writes(&rig).is_empty());
}

#[test]
fn floor_workflow_reports_its_settings_conflicts_together() {
    let rig = Rig::new();
    configure_with(&rig, 1, "floor_workflow = \"\"\nbump = \"patch\"");
    let api = serve(&rig, vec![]);
    let why = boot_error(&rig, &api);
    for part in [
        "file name",
        "needs paths",
        "needs [release.dekopon.deploy.client]",
        "remove bump",
    ] {
        assert!(why.contains(part), "{why}");
    }
}

#[test]
fn an_unanswered_rerun_is_not_repeated_and_a_landing_cannot_hide_its_failure() {
    let (rig, forge, api, _) = waiting();
    let error = forge.0.join("write-error");
    fs::write(&error, "HTTP 502: no answer").unwrap();
    let log = passes(&rig, &api, 2);
    assert!(log.contains("no answer"), "{log}");
    fs::remove_file(error).unwrap();
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig), [rerun(901)]);
    landed(&forge);
    forge.answer(
        &format!("repos/{REPO}/actions/runs/901"),
        push(901, Some("failure"), 2),
    );
    passes(&rig, &api, 2);
    question(&rig, &api, 101, "failure");
    assert_eq!(writes(&rig), [rerun(901), rerun(902)]);
}

#[test]
fn an_unreadable_document_waits_and_a_rate_limit_does_not_spend_the_retry() {
    let (rig, forge, api, _) = waiting();
    forge.contents(OTHER, DOCUMENT, "client-0.5.0", "broken");
    let log = passes(&rig, &api, 1);
    assert!(log.contains("is not JSON"), "{log}");
    assert!(writes(&rig).is_empty());
    matching(&rig, &forge);
    let error = forge.0.join("write-error");
    fs::write(&error, "HTTP 429: rate limited").unwrap();
    let log = passes(&rig, &api, 1);
    assert!(log.contains("rate limited"), "{log}");
    let refused = writes(&rig).len();
    assert!(refused > 0);
    fs::remove_file(error).unwrap();
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig), vec![rerun(901); refused + 1]);
    assert!(requests(&api, "/register").is_empty());
}
