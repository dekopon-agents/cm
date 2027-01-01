//! `cm` against a stand-in API inside the test: no private service is needed.

#![allow(clippy::disallowed_methods)]

mod common;

use common::*;
use serde_json::json;

#[test]
fn work_and_claim_no_longer_accept_reap() {
    for action in ["work", "claim"] {
        let out = cm_command()
            .args([action, "--reap", "target"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            text(&out).1.contains("unexpected argument '--reap'"),
            "{:?}",
            text(&out)
        );
    }
}

#[test]
fn making_a_repository_starts_no_git_maintenance() {
    const TRACED: &str = "CM_TEST_TRACED_REPOSITORY";
    if let Some(dir) = std::env::var_os(TRACED) {
        repository(std::path::Path::new(&dir), &[("a.txt", "a\n")]);
        return;
    }
    // This test again in a child, so the trace is on for that repository's Git alone.
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("trace");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "making_a_repository_starts_no_git_maintenance"])
        .env(TRACED, dir.path().join("made"))
        .env("GIT_TRACE", &trace)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let trace = std::fs::read_to_string(trace).unwrap();
    assert!(trace.contains("git commit"), "{trace}");
    assert!(trace.contains("git push"), "{trace}");
    assert!(!trace.contains("git maintenance"), "{trace}");
}

#[test]
fn a_repository_that_fails_to_be_made_does_not_fail_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let failing = dir.path().join("failing");
    // `a` is written as a file, so the folder `a` cannot be made.
    let failed = std::thread::spawn(move || repository(&failing, &[("a", ""), ("a/b", "")])).join();
    assert!(failed.is_err());
    let work = repository(&dir.path().join("next"), &[("next.txt", "next\n")]);
    assert_eq!(
        std::fs::read_to_string(work.join("next.txt")).unwrap(),
        "next\n"
    );
}

#[test]
fn version_names_the_build_commit() {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let revision = if source.join(".git").exists() {
        format!(
            "commit {}",
            sh(source, &["--git-dir=.git", "rev-parse", "HEAD"])
        )
    } else {
        "no commit".to_owned()
    };
    let outside_checkout = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_cm"))
        .current_dir(outside_checkout.path())
        .arg("--version")
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        stdout,
        format!("cm {} ({revision})\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn an_answer_with_one_extra_key_is_an_error_naming_it() {
    let api = StandIn::start(|_, _| {
        (
            200,
            r#"{"version":"0.1.0","schema":1,"open":[],"min_client":"0.20.0","added":true}"#
                .to_owned(),
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let out = cm(&api.url, dir.path(), &["health"]);
    let (_, err) = text(&out);
    assert!(!out.status.success());
    assert!(
        err.contains("get_health") && err.contains("$.added"),
        "{err}"
    );
}

#[test]
fn an_extra_key_inside_a_union_is_named_with_its_path() {
    let reply = json!({"kind": "claimed", "repeated": false, "claim": "c1", "card": "card-1", "card_kind": "work",
        "generation": 1, "pins": [{"reference": "cmrn:demo:card/card-1@0000000000000000000000000000000000000000",
        "hash": "00", "extra": 1}]});
    let api = StandIn::start(move |_, _| (200, reply.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "work", Some("lane-a"));
    let out = cm(
        &api.url,
        dir.path(),
        &[
            "--epoch", "demo", "claim", "--lane", "lane-a", "--launch", "l1",
        ],
    );
    let (_, err) = text(&out);
    assert!(err.contains("$.pins[0].extra"), "{err}");
}

#[test]
fn every_call_says_its_version_and_never_prints_the_token() {
    let api = StandIn::start(|_, _| {
        (200, json!({"cards": [], "lanes": [], "costs": cost_lines(), "forces": 0, "preflight_rejections": 0}).to_string())
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "board", "--json"],
    );
    let (stdout, err) = text(&out);
    assert!(out.status.success(), "{err}");
    let secret = std::fs::read_to_string(dir.path().join("demo/@read.jwt")).unwrap();
    assert!(!stdout.contains(secret.trim()) && !err.contains(secret.trim()));
    let seen = &api.requests()[0];
    assert_eq!(seen.header("cm-version"), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(
        seen.header("authorization"),
        Some(format!("Bearer {}", secret.trim()).as_str())
    );
    assert_eq!(seen.path, "/v1/epochs/demo/board?setup=true");
    assert_eq!(stdout.lines().count(), 1);
    let board: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(board["forces"], 0);
}

#[test]
fn writes_send_the_first_usable_session() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "plan", None);
    let api = StandIn::start(|_, _| {
        let reply = json!({"opened": [], "repeated": false,
            "receipt": {"kind": "card_noted", "card": "card-1", "actor": "writer", "at": 120}});
        (200, reply.to_string())
    });
    let longest = "~".repeat(128);
    for (claude, codex, expected) in [
        (Some("c-1"), None, Some("c-1")),
        (None, Some("t-2"), Some("t-2")),
        (Some("c-1"), Some("t-2"), Some("c-1")),
        (None, None, None),
        (Some(""), Some(""), None),
        (Some(""), Some("t-2"), Some("t-2")),
        (Some("!"), None, Some("!")),
        (None, Some(longest.as_str()), Some(longest.as_str())),
        (Some(&"x".repeat(129)), None, None),
        (Some("two words"), None, None),
        (None, Some("two\nlines"), None),
        (Some("café"), None, None),
        (Some("bad\tid"), Some("t-2"), Some("t-2")),
    ] {
        let mut command = cm_command();
        if let Some(id) = claude {
            command.env("CLAUDE_CODE_SESSION_ID", id);
        }
        if let Some(id) = codex {
            command.env("CODEX_THREAD_ID", id);
        }
        let out = command
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", dir.path())
            .args([
                "--epoch", "demo", "card", "note", "--card", "card-1", "--note", "words",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "{:?}",
            text(&out)
        );
        let requests = api.requests();
        let sent = requests.last().unwrap();
        assert_eq!(sent.method, "POST");
        assert_eq!(sent.header("accept-encoding"), Some("gzip"));
        assert_eq!(sent.header("content-encoding"), None);
        assert_eq!(sent.header("cm-session"), expected, "{claude:?}, {codex:?}");
    }
}

#[test]
fn events_since_sends_only_the_inclusive_cutoff_and_prints_the_page() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let clock = dir.path().join("clock");
    std::fs::write(&clock, "300000").unwrap();
    let page = json!({"lineage":"l-1", "page":"all", "entries":[
        {"seq":7, "at":294600, "actor":"writer", "verb":"edit"}
    ]});
    for (span, cutoff) in [("90m", 294600), ("8h", 271200), ("3d", 40800), ("4d", 0)] {
        let body = page.to_string();
        let api = StandIn::start(move |_, _| (200, body.clone()));
        let mut command = cm_command();
        command
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", dir.path())
            .env("CM_TEST_BLOCKED_CLOCK", &clock)
            .args(["--epoch", "demo", "events", "--since", span]);
        let json = span == "90m";
        if json {
            command.arg("--json");
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "{span}: {:?}", text(&out));
        if json {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
                page
            );
        } else {
            assert_eq!(text(&out).0, "7 294600 writer edit\nlineage l-1 (all)\n");
        }
        let requests = api.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests[0].path,
            format!("/v1/epochs/demo/events?since={cutoff}")
        );
    }
}

#[test]
fn events_requires_an_explicit_range_before_reading() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let api = StandIn::start(|req, _| no_history(req).unwrap());
    let events = |args: &[&str]| {
        cm(
            &api.url,
            dir.path(),
            &[&["--epoch", "demo", "events"][..], args].concat(),
        )
    };
    let help = events(&["--help"]);
    assert!(help.status.success());
    assert!(text(&help).0.starts_with("cm events --since 8h"));
    for args in [&[][..], &["--json"], &["--lineage", "l-1"]] {
        let out = events(args);
        let (stdout, err) = text(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(stdout.is_empty());
        for hint in [
            "--since 8h",
            "--all",
            "whole log",
            "--after",
            "--lineage",
            "Tail",
        ] {
            assert!(err.contains(hint), "{args:?}: {err}");
        }
    }
    for span in [
        "0h",
        "8",
        "-1h",
        "8w",
        "1s",
        "1.5h",
        "+8h",
        "9223372036854775807d",
    ] {
        let out = events(&["--since", span]);
        let err = text(&out).1;
        assert_eq!(out.status.code(), Some(2), "{span}: {err}");
        assert!(err.contains("--since") && err.contains(span), "{err}");
    }
    for args in [
        &["--since", "8h", "--after", "5"][..],
        &["--since", "8h", "--all"],
        &["--since", "8h", "--lineage", "l-1"],
        &["--all", "--after", "5", "--lineage", "l-1"],
        &["--all", "--lineage", "l-1"],
        &["--after", "5"],
    ] {
        let out = events(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {:?}", text(&out));
    }
    assert!(api.requests().is_empty());
}

#[test]
fn events_all_and_tail_keep_the_original_queries() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let api = StandIn::start(|req, _| no_history(req).unwrap());
    for args in [&["--all"][..], &["--after", "5", "--lineage", "l-1"]] {
        let out = cm(
            &api.url,
            dir.path(),
            &[&["--epoch", "demo", "events"][..], args].concat(),
        );
        assert!(out.status.success(), "{args:?}: {:?}", text(&out));
    }
    let requests = api.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(events_read));
    assert_eq!(requests[0].path, "/v1/epochs/demo/events");
    assert_eq!(
        requests[1].path,
        "/v1/epochs/demo/events?after=5&lineage=l-1"
    );
}

#[test]
fn gzip_and_plain_events_print_the_same_large_page() {
    let entries: Vec<_> = (1..=10_000)
        .map(|seq| json!({"seq":seq, "at":60, "actor":"writer", "verb":"edit"}))
        .collect();
    let page = json!({"lineage":"l-1", "page":"all", "entries":entries});
    let body = page.to_string();
    let api = StandIn::start_with(move |_, n| match n {
        0 => Reply::Answer(200, body.clone()),
        _ => Reply::Gzip(200, gzip(&body)),
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let events = || {
        cm(
            &api.url,
            dir.path(),
            &["--epoch", "demo", "events", "--all", "--json"],
        )
    };
    let plain = events();
    let compressed = events();
    for out in [&plain, &compressed] {
        assert!(out.status.success(), "{}", text(out).1);
    }
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&plain.stdout).unwrap(),
        page
    );
    assert!(plain.stdout == compressed.stdout);
    for request in api.requests() {
        assert!(events_read(&request));
        assert_eq!(request.header("accept-encoding"), Some("gzip"));
    }
}

#[test]
fn offering_gzip_preserves_empty_answers_and_json_refusals() {
    let refusal = problem("no_such_card", "no such card");
    let api = StandIn::start_with(move |_, n| match n {
        0 => Reply::Answer(204, String::new()),
        1 => Reply::Answer(404, refusal.clone()),
        _ => Reply::Gzip(404, gzip(&refusal)),
    });
    let dir = tempfile::tempdir().unwrap();
    let health = || cm(&api.url, dir.path(), &["health"]);
    let empty = health();
    assert!(!empty.status.success());
    assert!(
        text(&empty)
            .1
            .contains("get_health answered outside the document: status 204")
    );
    let plain = health();
    let compressed = health();
    assert!(!plain.status.success());
    assert!(
        text(&plain)
            .1
            .contains("refused no_such_card: no such card")
    );
    assert_eq!(compressed.status, plain.status);
    assert_eq!(text(&compressed), text(&plain));
    for request in api.requests() {
        assert_eq!(request.header("accept-encoding"), Some("gzip"));
    }
}

#[test]
fn events_reports_a_cut_gzip_stream_as_a_failed_read_without_retrying() {
    let body = gzip(r#"{"lineage":"l-1","page":"all","entries":[]}"#);
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    // With only the footer missing, the JSON itself is already complete.
    for length in [body.len() / 2, body.len() - 8] {
        let short = body[..length].to_vec();
        let api = StandIn::start_with(move |_, _| Reply::<String>::Gzip(200, short.clone()));
        let out = cm(
            &api.url,
            dir.path(),
            &["--epoch", "demo", "events", "--all"],
        );
        assert!(!out.status.success());
        let (stdout, err) = text(&out);
        assert!(err.contains("the API did not answer"), "{err}");
        assert!(stdout.is_empty());
        assert_eq!(api.requests().len(), 1);
    }
}

#[test]
fn events_distinguishes_sessions_for_one_actor() {
    let page = json!({"lineage":"l-1", "page":"all", "entries":[
        {"seq":1, "at":60, "actor":"writer", "verb":"create", "session":"c-1"},
        {"seq":2, "at":60, "actor":"writer", "verb":"edit", "session":"t-2"},
        {"seq":3, "at":60, "actor":"writer", "verb":"edit"}
    ]});
    let reply = page.to_string();
    let api = StandIn::start(move |_, _| (200, reply.clone()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let mut command = cm_command();
    command
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", dir.path())
        .env("CODEX_THREAD_ID", "t-3")
        .args(["--epoch", "demo", "events", "--all"]);
    let out = command.output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        "1 60 writer create session c-1\n2 60 writer edit session t-2\n\
         3 60 writer edit\nlineage l-1 (all)\n"
    );
    let out = command.arg("--json").output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        page
    );
    for request in api.requests() {
        assert!(events_read(&request));
        assert_eq!(request.header("cm-session"), Some("t-3"));
    }
}

#[test]
fn redirects_keep_the_session_within_the_api() {
    let elsewhere = StandIn::start(|_, _| (200, HEALTH));
    let to = elsewhere.url.clone();
    let api = StandIn::start_with(move |_, n| match n {
        0 => Reply::<String>::Redirect(307, "/moved".to_owned()),
        _ => Reply::Redirect(307, to.clone()),
    });
    let out = cm_command()
        .env("CM_API", &api.url)
        .env("CLAUDE_CODE_SESSION_ID", "c-1")
        .arg("health")
        .output()
        .unwrap();
    assert!(elsewhere.requests().is_empty());
    assert!(
        !out.status.success() && text(&out).1.contains("status 307"),
        "{:?}",
        text(&out)
    );
    let sent = api.requests();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].header("cm-session"), Some("c-1"));
}

fn cost_lines() -> serde_json::Value {
    let line =
        json!({"input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0, "unknown": 0});
    json!({"work": line, "gate": line, "preflight": line, "triage": line, "waste": line})
}

#[test]
fn the_board_shows_the_lanes_setup_release_count() {
    let api = StandIn::start(|req, _| {
        assert_eq!(req.path, "/v1/epochs/demo/board?setup=true");
        (
            200,
            json!({
                "cards": [{"card":"question", "lane":"disputes", "state":"planned", "stale":[], "waits_on":[]}],
                "oldest_disputes": {"card":"question", "age":120},
                "costs": cost_lines(), "forces": 0, "preflight_rejections": 0,
                "lanes": [
                    {"lane": "build", "paused": false, "setup_releases": 10},
                    {"lane": "review", "paused": false, "setup_releases": 0},
                    {"lane": "disputes", "paused": false}
                ]
            })
            .to_string(),
        )
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(&api.url, dir.path(), &["--epoch", "demo", "board"]);
    let (stdout, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert!(
        stdout
            .lines()
            .any(|line| line == "build: 10 setup releases")
    );
    assert!(
        stdout.starts_with("question disputes planned\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("review:") && !stdout.contains("disputes:"));
    assert!(stdout.contains("0 paused"), "{stdout}");
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "board", "--json"],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let board: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        board["oldest_disputes"],
        json!({"card":"question", "age":120})
    );
}

#[test]
fn board_serves_no_page() {
    let dir = tempfile::tempdir().unwrap();
    let args = ["--epoch", "demo", "board", "--web"];
    let out = cm("http://127.0.0.1:9", dir.path(), &args);
    assert_eq!(out.status.code(), Some(2));
    let (stdout, err) = text(&out);
    assert!(err.contains("unexpected argument '--web'"), "{err}");
    assert_eq!(stdout, "");
}

#[test]
fn upgrade_required_prints_the_exact_upgrade_line() {
    let refusal = json!({"code": "upgrade_required", "sentence": "this cm is older than 0.20.3: run `cm upgrade 0.20.3`", "min_client": "0.20.3"});
    let api = StandIn::start(move |_, _| (426, refusal.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(&api.url, dir.path(), &["--epoch", "demo", "board"]);
    let (_, err) = text(&out);
    assert!(!out.status.success());
    assert!(err.lines().any(|l| l == "cm upgrade 0.20.3"), "{err}");
}

#[test]
fn a_refusal_names_its_code_and_a_missing_token_names_its_file() {
    let api = StandIn::start(|_, _| (404, problem("no_such_card", "no card card-9 in demo")));
    let dir = tempfile::tempdir().unwrap();
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "card", "show", "--card", "card-9"],
    );
    assert!(text(&out).1.contains("demo/@read.jwt"), "{:?}", text(&out));
    token(dir.path(), "demo", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "card", "show", "--card", "card-9"],
    );
    assert!(
        text(&out).1.contains("refused no_such_card"),
        "{:?}",
        text(&out)
    );
}

#[test]
fn the_api_address_comes_from_the_config_unless_cm_api_is_set() {
    let configured = StandIn::start(|_, _| (404, problem("no_such_card", "no card")));
    let given = StandIn::start(|_, _| (404, problem("no_such_card", "no card")));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    std::fs::create_dir_all(dir.path().join("cm")).unwrap();
    let show = |api: Option<&str>| {
        let mut command = cm_command();
        command
            .env_remove("CM_API")
            .env("CM_TOKEN_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .args(["--epoch", "demo", "card", "show", "--card", "card-9"]);
        if let Some(api) = api {
            command.env("CM_API", api);
        }
        text(&command.output().unwrap()).1
    };
    let missing = show(None);
    assert!(
        missing.contains("set CM_API or api in the user's cm config"),
        "{missing}"
    );
    std::fs::write(
        dir.path().join("cm/config.toml"),
        format!("api = {:?}\n", format!("{}/", configured.url)),
    )
    .unwrap();
    assert!(show(None).contains("refused no_such_card"));
    assert_eq!(configured.requests().len(), 1);
    assert!(show(Some(&given.url)).contains("refused no_such_card"));
    assert_eq!(given.requests().len(), 1);
    assert_eq!(configured.requests().len(), 1);
}

/// Each address is tried with a stand-in as the proxy for every host, so a request to any of
/// them, sent in the clear or as a `CONNECT`, is one the proxy keeps. A loopback `http://`
/// address is the exception: the proxy could be another machine, so only the API is sent it.
#[test]
fn an_address_that_would_carry_a_token_in_the_clear_is_refused_before_anything_is_sent() {
    let answer = |_: &Request, _| Reply::Answer(404, problem("no_such_card", "no card"));
    let proxy = StandIn::start_with(answer);
    let v4 = StandIn::start_with(answer);
    let v6 = StandIn::start_at("[::1]:0", answer);
    let port = v4.url.rsplit(':').next().unwrap();
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let config = dir.path().join("cm/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let command = |args: &[&str]| {
        let mut command = cm_command();
        for unset in ["CM_API", "NO_PROXY", "no_proxy", "REQUEST_METHOD"] {
            command.env_remove(unset);
        }
        for variable in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            command.env(variable, &proxy.url);
        }
        command
            .env("CM_TOKEN_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .args(args);
        command
    };
    let show = ["--epoch", "demo", "card", "show", "--card", "card-9"];
    // What `address` came to from CM_API, then from the config: how it ended, stderr, and
    // the methods sent to the proxy, then to the API on either loopback address.
    let sent = || {
        [&proxy, &v4, &v6].map(|at| {
            let seen = std::mem::take(&mut *at.seen.lock().unwrap());
            seen.into_iter().map(|r| r.method).collect::<Vec<_>>()
        })
    };
    let tried = |address: &str| {
        std::fs::write(&config, "").unwrap();
        let given = command(&show).env("CM_API", address).output().unwrap();
        let given = (given.status.success(), text(&given).1, sent());
        std::fs::write(&config, format!("api = {address:?}\n")).unwrap();
        let configured = command(&show).output().unwrap();
        let configured = (configured.status.success(), text(&configured).1, sent());
        [
            ("CM_API", given),
            ("api in the user's cm config", configured),
        ]
    };

    let in_the_clear = r#"has the scheme "http":"#;
    for (address, why) in [
        ("http://cm.example.test", in_the_clear),
        ("HTTP://cm.example.test/", in_the_clear),
        (&format!("http://localhost:{port}"), in_the_clear),
        ("http://127.0.0.1.example.test", in_the_clear),
        ("http://127.0.0.1@cm.example.test", in_the_clear),
        ("http://128.0.0.1", in_the_clear),
        ("http://0.0.0.0", in_the_clear),
        ("http://[::2]", in_the_clear),
        ("ftp://127.0.0.1", r#"has the scheme "ftp":"#),
        (
            "cm.example.test:443",
            r#"has the scheme "cm.example.test":"#,
        ),
        ("cm.example.test", "has no scheme:"),
        ("", "has no scheme:"),
        ("https://", r#"has the scheme "https" and cannot be read"#),
        ("http://", r#"has the scheme "http" and cannot be read"#),
    ] {
        for (source, (succeeded, err, sent)) in tried(address) {
            assert!(!succeeded, "{address:?} from {source}: {err}");
            assert!(
                sent.iter().all(Vec::is_empty),
                "{address:?} from {source}: {sent:?}"
            );
            let start = format!("cm: the API's address, from {source}, {why}");
            assert!(err.starts_with(&start), "{address:?}: {err}");
            assert!(err.contains("Use https://<host>"), "{address:?}: {err}");
        }
    }
    for (address, to) in [
        (&*v4.url, [&[][..], &["GET"], &[]]),
        (&format!("{}/", v6.url), [&[], &[], &["GET"]]),
        ("https://cm.example.test", [&["CONNECT"], &[], &[]]),
    ] {
        for (source, (_, err, sent)) in tried(address) {
            assert!(!err.contains("nothing was sent"), "{address:?}: {err}");
            assert_eq!(sent, to, "{address:?} from {source}: {err}");
        }
    }

    // The commands that read the address with no token get it too.
    for args in [&["health"][..], &["upgrade"]] {
        let out = command(args)
            .env("CM_API", "http://cm.example.test")
            .output()
            .unwrap();
        let err = text(&out).1;
        assert!(!out.status.success(), "{args:?}");
        assert!(err.contains(in_the_clear), "{args:?}: {err}");
    }
    assert!(sent().iter().all(Vec::is_empty));
}

#[test]
fn a_command_on_a_route_with_no_epoch_still_needs_one() {
    let api = StandIn::start(|_, _| (200, "{}".to_owned()));
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("CM_EPOCH")
        .arg("copy")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        text(&out)
            .1
            .contains("--epoch, CM_EPOCH or an epoch in the user's cm config")
    );
    assert!(api.requests().is_empty());
}

#[test]
fn tokens_mint_into_their_folder_and_renew_only_what_ends_soon() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    let key = tokens.join("k.pem");
    let run = |args: &[&str]| {
        let out = cm_command()
            .env("CM_API", "http://127.0.0.1:1")
            .env("CM_TOKEN_DIR", tokens)
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1")
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "none-such")
            .args(args)
            .output()
            .unwrap();
        assert!(!text(&out).1.contains("OTLP"));
        out
    };
    let out = run(&["key", "new", "--out", key.to_str().unwrap()]);
    assert_eq!(text(&out).0.trim().len(), 43);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        !run(&["key", "new", "--out", key.to_str().unwrap()])
            .status
            .success()
    );
    let k = key.to_str().unwrap();
    assert!(
        run(&[
            "--epoch",
            "demo",
            "token",
            "mint",
            "--key",
            k,
            "--template",
            "supervisor",
            "--for",
            "-1h"
        ])
        .status
        .success()
    );
    assert!(
        run(&[
            "--epoch",
            "demo",
            "token",
            "mint",
            "--key",
            k,
            "--template",
            "reader",
            "--for",
            "30d"
        ])
        .status
        .success()
    );
    assert!(
        run(&[
            "--epoch",
            "demo",
            "token",
            "mint",
            "--key",
            k,
            "--template",
            "builder",
            "--lane",
            "lane-a",
            "--for",
            "1h"
        ])
        .status
        .success()
    );
    assert!(
        !run(&[
            "--epoch",
            "demo",
            "token",
            "mint",
            "--key",
            k,
            "--template",
            "builder",
            "--for",
            "1h"
        ])
        .status
        .success()
    );
    assert_eq!(
        std::fs::metadata(tokens.join("demo"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let read_before = std::fs::read_to_string(tokens.join("demo/@read.jwt")).unwrap();
    let out = run(&[
        "--epoch", "demo", "--json", "token", "renew", "--key", k, "--within", "6h",
    ]);
    let renewed: serde_json::Value = serde_json::from_str(&text(&out).0).unwrap();
    let names: Vec<String> = renewed["renewed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            std::path::Path::new(p.as_str().unwrap())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(names, ["@supervisor.jwt"]);
    assert_eq!(
        std::fs::read_to_string(tokens.join("demo/@read.jwt")).unwrap(),
        read_before
    );
    assert!(!tokens.join("demo/@run.jwt").exists());
    assert!(
        run(&[
            "--epoch",
            "demo",
            "token",
            "mint",
            "--key",
            k,
            "--template",
            "owner",
            "--for",
            "30m"
        ])
        .status
        .success()
    );
    let admin_before = std::fs::read(tokens.join("demo/@admin.jwt")).unwrap();
    let out = run(&[
        "--epoch", "demo", "token", "renew", "--key", k, "--within", "6h",
    ]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        std::fs::read(tokens.join("demo/@admin.jwt")).unwrap(),
        admin_before
    );
}

/// The `exp` a token file carries, read from its body.
fn expiry(path: &std::path::Path) -> u64 {
    use base64::Engine;
    let token = std::fs::read_to_string(path).unwrap();
    let body = token.trim().split('.').nth(1).unwrap();
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&body).unwrap()["exp"]
        .as_u64()
        .unwrap()
}

/// An admin token left in the folder, ended or due, is neither renewed nor deleted, and
/// keeps no other due token from renewing.
#[test]
fn renew_leaves_an_admin_token_as_it_is_and_renews_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    let key = tokens.join("k.pem");
    let run = |args: &[&str]| cm("http://127.0.0.1:1", tokens, args);
    assert!(
        run(&["key", "new", "--out", key.to_str().unwrap()])
            .status
            .success()
    );
    let k = key.to_str().unwrap();
    let mint = |epoch: &str, scope: &[&str], lifetime: &str| {
        let mut args = vec!["--epoch", epoch, "token", "mint", "--key", k, "--template"];
        args.extend(scope);
        args.extend(["--for", lifetime]);
        let out = run(&args);
        assert!(out.status.success(), "{:?}", text(&out));
    };
    let renew = |epoch: &str| {
        let out = run(&[
            "--epoch", epoch, "--json", "token", "renew", "--key", k, "--within", "6h",
        ]);
        assert!(out.status.success(), "{:?}", text(&out));
        let renewed: serde_json::Value = serde_json::from_str(&text(&out).0).unwrap();
        renewed["renewed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    // A due runner token beside an ended admin token.
    mint("demo", &["loop"], "1h");
    mint("demo", &["owner"], "-1h");
    let work = tokens.join("demo/@run.jwt");
    let admin = tokens.join("demo/@admin.jwt");
    let (work_before, admin_before) = (
        std::fs::read(&work).unwrap(),
        std::fs::read(&admin).unwrap(),
    );
    assert!(expiry(&work) <= now + 3600 + 60);
    assert_eq!(renew("demo"), [work.to_str().unwrap()]);
    assert_ne!(std::fs::read(&work).unwrap(), work_before);
    assert!(expiry(&work) > now + 6 * 3600, "{}", expiry(&work));
    assert_eq!(std::fs::read(&admin).unwrap(), admin_before);

    // A due admin token alone.
    mint("solo", &["owner"], "1h");
    let admin = tokens.join("solo/@admin.jwt");
    let admin_before = std::fs::read(&admin).unwrap();
    assert!(renew("solo").is_empty());
    assert_eq!(std::fs::read(&admin).unwrap(), admin_before);
    let files: Vec<_> = std::fs::read_dir(tokens.join("solo"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(files, ["@admin.jwt"]);
}

const LANES: &str = r#"
[files]
"template/frame" = "recipes/frame.md"
"rule/rubric" = "recipes/rubric.toml"

[[lanes]]
worker = "model"
kit = { harness = "codex", model = "model-a", effort = "high", recipe = { template = "frame", rules = ["rubric"], skills = [] } }
limits = { capacity = 1, lease = 3600, attempts = 3 }
lane = { name = "lane-a", asks = 2, preflight = false, after = [], adopts = false }
"#;

#[test]
fn epoch_apply_registers_accepts_the_first_revision_only_and_a_rerun_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            ("epochs/demo.toml", LANES),
            ("recipes/frame.md", "{{card}}\n"),
            ("recipes/rubric.toml", "rows\n"),
        ],
    );
    let tokens = dir.path().join("tokens");
    for scope in ["plan", "admin"] {
        token(&tokens, "demo", scope, None);
    }
    let marked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = marked.clone();
    let api = StandIn::start(move |req, _| {
        let path = req.path.as_str();
        if req.method == "PUT" && path.starts_with("/v1/revisions/") {
            let body = req.json();
            let mark = match flag.load(std::sync::atomic::Ordering::SeqCst) {
                true => json!("0123456789abcdef0123456789abcdef"),
                false => serde_json::Value::Null,
            };
            let name = path.trim_start_matches("/v1/revisions/");
            let mut reply = json!({"reference": format!("cmrn::{name}@{}", body["commit"].as_str().unwrap()), "hash": body["hash"]});
            if !mark.is_null() {
                reply["mark"] = mark;
            }
            (200, reply.to_string())
        } else if path.ends_with("/accept") {
            let body = req.json();
            (200, json!({"reference": "x", "hash": body["hash"], "mark": "0123456789abcdef0123456789abcdef"}).to_string())
        } else {
            (
                200,
                json!({"epoch": "demo", "lanes": ["lane-a"]}).to_string(),
            )
        }
    });
    let table = work.join("epochs/demo.toml");
    let apply = || {
        cm(
            &api.url,
            &tokens,
            &["--epoch", "demo", "epoch", "apply", table.to_str().unwrap()],
        )
    };
    let out = apply();
    assert!(out.status.success(), "{:?}", text(&out));
    let first = api.requests();
    let routes: Vec<String> = first
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        routes,
        [
            "PUT /v1/revisions/rule/rubric",
            "POST /v1/revisions/rule/rubric/accept",
            "PUT /v1/revisions/template/frame",
            "POST /v1/revisions/template/frame/accept",
            "PUT /v1/epochs/demo",
        ]
    );
    let accept = first[1].json();
    assert_eq!(accept.get("replaces"), None);
    let applied = first[4].json();
    assert_eq!(
        applied["lanes"][0]["lane"]["preflight"],
        serde_json::Value::Null
    );
    commit(&work, &[("notes.md", "later\n")], "an unrelated change");
    marked.store(true, std::sync::atomic::Ordering::SeqCst);
    let out = apply();
    assert!(out.status.success(), "{:?}", text(&out));
    let second: Vec<_> = api.requests().into_iter().skip(first.len()).collect();
    let routes: Vec<String> = second
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        routes,
        [
            "PUT /v1/revisions/rule/rubric",
            "PUT /v1/revisions/template/frame",
            "PUT /v1/epochs/demo"
        ]
    );
    assert_eq!(
        second[0].json()["commit"],
        first[0].json()["commit"],
        "a rerun registers the same revision"
    );
}

#[test]
fn an_accept_after_a_lost_reply_resends_the_body_it_first_sent() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("recipes/frame.md", "{{card}}\n")]);
    let at = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "admin", None);
    let api = StandIn::start(|req, n| {
        match n {
        0 => (503, problem("store", "the store is busy")),
        _ => (200, json!({"reference": format!("cmrn::template/frame@{}", req.json()["commit"].as_str().unwrap_or_default()), "hash": req.json()["hash"], "mark": "0123456789abcdef0123456789abcdef"}).to_string()),
    }
    });
    let file = work.join("recipes/frame.md");
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "revision",
            "accept",
            "--kind",
            "template",
            "--id",
            "frame",
            "--file",
            file.to_str().unwrap(),
            "--at",
            &at,
            "--replaces",
            "fedcba9876543210fedcba9876543210",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.requests();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].body, seen[1].body);
    assert_eq!(
        seen[0].json()["replaces"],
        "fedcba9876543210fedcba9876543210"
    );
}

#[test]
fn a_file_is_registered_only_from_a_commit_on_origin_main() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("cards/card-1.md", "one\n")]);
    std::fs::write(work.join("cards/card-1.md"), "two\n").unwrap();
    sh(&work, &["commit", "-q", "-am", "unpushed"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "plan", None);
    token(&tokens, "demo", "read", None);
    let created = json!({"repeated": false, "receipt": {"kind": "created", "card": "card-1"},
        "opened": []});
    let api = StandIn::start(move |_, _| (200, created.to_string()));
    let file = work.join("cards/card-1.md");
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "card",
            "create",
            "--new-line",
            "--lane",
            "lane-a",
            "--file",
            file.to_str().unwrap(),
            "--at",
            "HEAD",
        ],
    );
    assert!(
        text(&out).1.contains("not on origin/main"),
        "{:?}",
        text(&out)
    );
    assert!(api.writes().is_empty());
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "card",
            "create",
            "--new-line",
            "--lane",
            "lane-a",
            "--file",
            file.to_str().unwrap(),
            "--at",
            "HEAD~1",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0.trim(),
        "opened=[] receipt.card=card-1 receipt.kind=created repeated=false"
    );
    let sent = creations(&api)[0].clone();
    assert_eq!(sent.path, "/v1/epochs/demo/cards/card-1");
    assert_eq!(sent.json()["file"]["text"], "one\n");
    assert_eq!(sent.json()["file"]["path"], "cards/card-1.md");
}

/// The API's answer to a card it created, now or, `repeated`, by the same request before.
fn created_reply(repeated: bool) -> String {
    json!({"repeated": repeated, "receipt": {"kind": "created", "card": "card"}, "opened": []})
        .to_string()
}

/// A scratch checkout on main with a bare origin, a plan token and an API that creates any
/// card, for `cm card create` without `--at`.
struct Publish {
    dir: tempfile::TempDir,
    work: std::path::PathBuf,
    tokens: std::path::PathBuf,
    api: StandIn,
}

impl Publish {
    fn new() -> Self {
        Self::with(StandIn::start(|_, _| (200, created_reply(false))))
    }

    /// As `new`, against `api`.
    fn with(api: StandIn) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), &[("cards/card-1.md", "one\n")]);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "plan", None);
        token(&tokens, "demo", "read", None);
        Self {
            dir,
            work,
            tokens,
            api,
        }
    }

    /// The card creations sent.
    fn created(&self) -> Vec<Request> {
        creations(&self.api)
    }

    fn origin_main(&self) -> String {
        sh(&self.dir.path().join("origin.git"), &["rev-parse", "main"])
    }

    /// `cm card create` of `path` in the checkout, without `--at`, with `bin` first on PATH.
    fn create(&self, path: &str, bin: Option<&std::path::Path>) -> std::process::Output {
        let file = self.work.join(path);
        let args = [
            "--epoch",
            "demo",
            "card",
            "create",
            "--new-line",
            "--lane",
            "lane-a",
            "--file",
            file.to_str().unwrap(),
        ];
        match bin {
            Some(bin) => cm_with_path(&self.api.url, &self.tokens, bin, &args),
            None => cm(&self.api.url, &self.tokens, &args),
        }
    }

    /// `create`, with `more` after its arguments.
    fn create_with(&self, path: &str, more: &[&str]) -> std::process::Output {
        let file = self.work.join(path);
        let mut args = vec!["--epoch", "demo", "card", "create", "--new-line"];
        args.extend(["--lane", "lane-a"]);
        args.extend(["--file", file.to_str().unwrap()]);
        args.extend(more);
        cm(&self.api.url, &self.tokens, &args)
    }

    /// Origin's main moved on by one commit, from a second clone.
    fn move_main(&self) -> String {
        let side = self.side();
        sh(&side, &["commit", "-q", "--allow-empty", "-m", "moved"]);
        sh(&side, &["push", "-q", "origin", "HEAD:main"]);
        self.origin_main()
    }

    /// A second clone of origin, to move origin's main from.
    fn side(&self) -> std::path::PathBuf {
        let side = self.dir.path().join("side");
        let origin = self.dir.path().join("origin.git");
        sh(
            self.dir.path(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                side.to_str().unwrap(),
            ],
        );
        sh(&side, &["config", "user.email", "t@example.invalid"]);
        sh(&side, &["config", "user.name", "t"]);
        side
    }

    /// `name` in the checkout, holding `mine`, untracked and ignored.
    fn ignored(&self, name: &str, mine: &str) {
        std::fs::write(self.work.join(".git/info/exclude"), format!("{name}\n")).unwrap();
        std::fs::write(self.work.join(name), mine).unwrap();
    }

    /// A git on PATH that, for the first `moves` pushes, first pushes another commit to
    /// origin's main from a second clone, so each of those pushes finds main moved. The
    /// commit adds `adds` with `upstream` in it, if given.
    fn moving_git(&self, moves: u32, adds: Option<&str>) -> std::path::PathBuf {
        let add = adds.map_or(String::new(), |name| {
            format!("printf 'upstream\\n' > '{name}' && '{{real}}' add '{name}' &&")
        });
        self.moving_git_with(moves, &add)
    }

    /// As `moving_git`, each commit made of what `add` stages: shell that ends in `&&`, with
    /// `{real}` for Git.
    fn moving_git_with(&self, moves: u32, add: &str) -> std::path::PathBuf {
        let side = self.side();
        let real = std::process::Command::new("which")
            .arg("git")
            .output()
            .unwrap();
        let real = String::from_utf8(real.stdout).unwrap().trim().to_owned();
        let bin = self.dir.path().join("bin");
        let pushes = self.dir.path().join("pushes");
        tool(
            &bin,
            "git",
            &format!(
                r#"case " $* " in
*" push "*)
    echo push >> '{pushes}'
    if [ "$(wc -l < '{pushes}')" -le {moves} ]; then
        (cd '{side}' && unset GIT_GRAFT_FILE GIT_NO_REPLACE_OBJECTS &&
            '{real}' pull -q --ff-only origin main && {add}
            '{real}' commit -q --allow-empty -m moved &&
            '{real}' push -q origin HEAD:main) >&2 || exit 99
    fi ;;
esac
exec '{real}' "$@""#,
                pushes = pushes.display(),
                side = side.display(),
                add = add.replace("{real}", &real),
            ),
        );
        bin
    }

    fn pushes(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("pushes"))
            .map_or(0, |pushes| pushes.lines().count())
    }
}

#[test]
fn a_new_card_file_is_committed_alone_pushed_and_registered_at_the_pushed_commit() {
    let rig = Publish::new();
    let before = rig.origin_main();
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    std::fs::write(rig.work.join("staged.txt"), "staged\n").unwrap();
    std::fs::write(rig.work.join("loose.txt"), "loose\n").unwrap();
    sh(&rig.work, &["add", "staged.txt"]);
    let out = rig.create("cards/card-2.md", None);
    assert!(out.status.success(), "{:?}", text(&out));
    let pushed = rig.origin_main();
    assert_ne!(pushed, before);
    assert_eq!(sh(&rig.work, &["rev-parse", &format!("{pushed}^")]), before);
    assert_eq!(
        sh(
            &rig.work,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", &pushed]
        ),
        "cards/card-2.md"
    );
    let sent = rig.created();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/cards/card-2");
    let file = &sent[0].json()["file"];
    assert_eq!(file["commit"], pushed.as_str());
    assert_eq!(file["path"], "cards/card-2.md");
    assert_eq!(file["text"], "two\n");
    // The checkout's main followed the push, and what it had staged stays staged, uncommitted.
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), pushed);
    assert_eq!(
        sh(&rig.work, &["status", "--porcelain"]),
        "A  staged.txt\n?? loose.txt"
    );
}

#[test]
fn a_card_file_main_holds_unchanged_registers_where_it_last_changed_and_pushes_nothing() {
    let rig = Publish::new();
    let added = rig.origin_main();
    let tip = rig.move_main();
    assert_ne!(tip, added);
    let out = rig.create("cards/card-1.md", None);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.origin_main(), tip);
    let file = &rig.created()[0].json()["file"];
    assert_eq!(file["commit"], added.as_str());
    assert_eq!(file["text"], "one\n");
}

/// The stand-in keeps the first creation and answers as the API does: the same request again
/// is the same card, and a different one is `key_reused`.
#[test]
fn a_creation_whose_reply_was_lost_runs_again_as_the_same_card() {
    let first = std::sync::Mutex::new(None);
    let rig = Publish::with(StandIn::start_with(move |req, _| {
        let mut first = first.lock().unwrap();
        match first.as_ref() {
            None => {
                *first = Some(req.json());
                Reply::Disconnect
            }
            Some(held) if *held == req.json() => (200, created_reply(true)).into(),
            Some(_) => {
                let why = "this key has already been used for a different request";
                (409, problem("key_reused", why)).into()
            }
        }
    }));
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    let out = rig.create("cards/card-2.md", None);
    assert!(!out.status.success(), "{:?}", text(&out));
    let added = rig.origin_main();
    let tip = rig.move_main();
    let out = rig.create("cards/card-2.md", None);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("repeated=true"), "{:?}", text(&out));
    assert_eq!(rig.origin_main(), tip);
    for sent in rig.created() {
        assert_eq!(sent.json()["file"]["commit"], added.as_str());
    }
}

#[test]
fn explicit_filing_help_reserves_the_first_push_and_corrections() {
    for command in [&["decide"][..], &["child"], &["card", "create"]] {
        for flag in ["-h", "--help"] {
            let args = [command, &[flag]].concat();
            let out = cm_command().args(&args).output().unwrap();
            let help = text(&out).0;
            assert!(out.status.success(), "{args:?}");
            assert!(help.contains("first commit and every correction"), "{help}");
            assert!(
                help.contains("--trailer 'Cm-Registration: explicit'"),
                "{help}"
            );
        }
    }
}

#[test]
fn a_file_corrected_after_the_api_refused_it_is_told_how_to_register() {
    let rig = Publish::with(StandIn::start(|_, _| {
        (409, problem("no_header", "the file has no header"))
    }));
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    let out = rig.create("cards/card-2.md", None);
    assert!(text(&out).1.contains("no header"), "{:?}", text(&out));
    let pushed = rig.origin_main();
    std::fs::write(rig.work.join("cards/card-2.md"), "corrected\n").unwrap();
    let out = rig.create("cards/card-2.md", None);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains(
            "main already holds this path with other content. If no card was registered from \
             it, commit your version with --trailer 'Cm-Registration: explicit', push and register it with `--at`"
        ),
        "{:?}",
        text(&out)
    );
    assert_eq!(rig.origin_main(), pushed);
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), pushed);
    assert_eq!(
        sh(&rig.work, &["status", "--porcelain"]),
        "M cards/card-2.md"
    );
    assert_eq!(rig.created().len(), 1);
    // The way on it names: committed, pushed and registered at that commit.
    let fixed = commit(
        &rig.work,
        &[],
        "correct the card\n\nCm-Registration: explicit",
    );
    rig.create_with("cards/card-2.md", &["--at", &fixed]);
    let sent = rig.created().pop().unwrap().json();
    assert_eq!(sent["file"]["commit"], fixed.as_str());
    assert_eq!(sent["file"]["text"], "corrected\n");
}

#[test]
fn a_new_card_registers_without_a_word_of_the_planned_card_of_its_repository() {
    let header = |title: &str| format!("+++\ntitle = \"{title}\"\nrepo = \"o/r\"\n+++\n\nWork.\n");
    let rig = Publish::with(StandIn::start(|_, _| (200, created_reply(false))));
    commit(
        &rig.work,
        &[("cards/other.md", &header("The other card"))],
        "add other",
    );
    std::fs::write(rig.work.join("cards/new.md"), header("The new card")).unwrap();
    let draft = rig.create("cards/new.md", None);
    let pushed = rig.origin_main();
    assert_eq!(
        sh(&rig.work, &["log", "-1", "--format=%B", &pushed]),
        "Add cards/new.md\n\nCm-Registration: explicit"
    );
    let at = commit(
        &rig.work,
        &[("cards/later.md", &header("A later card"))],
        "add later",
    );
    let named = rig.create_with("cards/later.md", &["--at", &at]);
    for out in [draft, named] {
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{stderr}");
        assert_eq!(
            stdout.trim(),
            "opened=[] receipt.card=card receipt.kind=created repeated=false"
        );
        assert_eq!(stderr, "");
    }
    let commits: Vec<_> = rig
        .created()
        .iter()
        .map(|sent| sent.json()["file"]["commit"].clone())
        .collect();
    assert_eq!(commits, [pushed.as_str(), at.as_str()]);
    // A card that starts a line reads nothing of the API.
    assert!(rig.api.requests().iter().all(|r| r.method == "PUT"));
}

#[test]
fn card_create_takes_no_alone() {
    let rig = Publish::new();
    let before = rig.origin_main();
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    let out = rig.create_with("cards/card-2.md", &["--alone", "x=y"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        text(&out).1.contains("unexpected argument '--alone'"),
        "{:?}",
        text(&out)
    );
    assert!(rig.api.requests().is_empty());
    assert_eq!(rig.origin_main(), before);
}

#[test]
fn without_a_read_token_nothing_is_pushed_or_registered() {
    let rig = Publish::new();
    std::fs::remove_file(rig.tokens.join("demo/@read.jwt")).unwrap();
    let before = rig.origin_main();
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    // The line of the card it follows is read first.
    let file = rig.work.join("cards/card-2.md");
    let args = [
        "--epoch",
        "demo",
        "card",
        "create",
        "--follows",
        "card-1",
        "--lane",
        "lane-a",
        "--file",
        file.to_str().unwrap(),
    ];
    let out = cm(&rig.api.url, &rig.tokens, &args);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("read.jwt"), "{:?}", text(&out));
    assert!(rig.api.requests().is_empty());
    assert_eq!(rig.origin_main(), before);
}

#[test]
fn a_new_card_whose_header_cannot_be_read_is_refused_changing_nothing() {
    for (broken, why) in [
        (
            "+++\ntitle = \n+++\nbody\n",
            "cards/card-2.md: its header: ",
        ),
        (
            "+++\ntitle = \"T\"\n",
            "cards/card-2.md: its +++ header never closes",
        ),
    ] {
        let rig = Publish::new();
        let before = rig.origin_main();
        std::fs::write(rig.work.join("cards/card-2.md"), broken).unwrap();
        let out = rig.create("cards/card-2.md", None);
        let (_, err) = text(&out);
        assert!(!out.status.success(), "{broken:?}: {err}");
        assert!(err.contains(why), "{err}");
        assert!(err.contains("nothing was pushed or registered"), "{err}");
        assert!(rig.api.writes().is_empty(), "{broken:?}");
        assert_eq!(rig.origin_main(), before);
    }
}

#[test]
fn a_header_that_names_another_card_is_refused_changing_nothing() {
    let rig = Publish::new();
    let named = |name: &str| format!("+++\nname = \"{name}\"\n+++\nbody\n");
    let path = "cards/card-2.md";
    let before = rig.origin_main();
    // The wrong card, the wrong epoch, no card's name, and the file's own when --card differs.
    let cases: [(&str, &[&str], &str); 4] = [
        ("cmrn:demo:card/card-3", &[], "card-2"),
        ("cmrn:prior:card/card-2", &[], "card-2"),
        ("card-2", &[], "card-2"),
        ("cmrn:demo:card/card-2", &["--card", "card-4"], "card-4"),
    ];
    for (name, more, card) in cases {
        std::fs::write(rig.work.join(path), named(name)).unwrap();
        let out = rig.create_with(path, more);
        let (_, err) = text(&out);
        assert!(!out.status.success(), "{name}: {err}");
        assert!(
            err.contains(&format!(
                "{path}: its header names {name}, and this card is cmrn:demo:card/{card}: \
                 nothing was pushed or registered"
            )),
            "{err}"
        );
        assert_eq!(rig.origin_main(), before);
    }
    // From a commit main holds, the same.
    let at = commit(
        &rig.work,
        &[(path, &named("cmrn:demo:card/card-3"))],
        "add card-2",
    );
    let out = rig.create_with(path, &["--at", &at]);
    assert!(
        text(&out).1.contains("its header names"),
        "{:?}",
        text(&out)
    );
    assert!(rig.created().is_empty());
    // Its own name, in any case, registers.
    std::fs::write(
        rig.work.join("cards/card-5.md"),
        named("cmrn:Demo:card/Card-5"),
    )
    .unwrap();
    let out = rig.create("cards/card-5.md", None);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.created().len(), 1);
}

/// The refusal of an Importance that is no level, as `cm card create` and `cm child` print it.
fn no_level(path: &str, word: &str) -> String {
    format!(
        "{path}: its Importance is \"{word}\", and the levels are `must hold`, `should work`, \
         `cheap guard`, `curiosity` (no Importance line means `should work`, and only the owner \
         gives `must hold`): nothing was pushed or registered"
    )
}

const LEVELS: [&str; 4] = ["must hold", "should work", "cheap guard", "curiosity"];

#[test]
fn a_new_card_whose_importance_is_no_level_is_refused_changing_nothing() {
    let rig = Publish::new();
    let path = "cards/card-2.md";
    let file = |id: &str, word: &str| format!("{}\nImportance: {word}.\n", child_file(id));
    for word in ["must work", "nice to have"] {
        let before = rig.origin_main();
        rig.write(path, &file("card-2", word));
        let out = rig.create(path, None);
        assert!(!out.status.success());
        assert!(text(&out).1.contains(&no_level(path, word)), "{out:?}");
        assert_eq!(rig.origin_main(), before);
    }
    // With another card's name, both are said at once.
    rig.write(path, &file("card-3", "must work"));
    let (_, err) = text(&rig.create(path, None));
    assert!(
        err.contains("and this card is cmrn:demo:card/card-2; its Importance is"),
        "{err}"
    );
    // From a commit main holds, the same.
    let at = commit(&rig.work, &[(path, &file("card-2", "must work"))], "add");
    let out = rig.create_with(path, &["--at", &at]);
    assert!(
        text(&out).1.contains(&no_level(path, "must work")),
        "{out:?}"
    );
    assert!(rig.api.requests().is_empty());
    for (n, word) in LEVELS.iter().enumerate() {
        let id = format!("level-{n}");
        let path = format!("cards/{id}.md");
        rig.write(&path, &file(&id, word));
        let out = rig.create(&path, None);
        assert!(out.status.success(), "{out:?}");
    }
    assert_eq!(rig.created().len(), LEVELS.len());
}

#[test]
fn a_new_card_file_is_refused_off_main_or_ahead_of_origin() {
    let rig = Publish::new();
    let before = rig.origin_main();
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    sh(&rig.work, &["checkout", "-q", "-b", "side"]);
    let out = rig.create("cards/card-2.md", None);
    assert!(
        text(&out).1.contains("side checked out, not main"),
        "{:?}",
        text(&out)
    );
    sh(&rig.work, &["checkout", "-q", "--detach"]);
    let out = rig.create("cards/card-2.md", None);
    assert!(text(&out).1.contains("detached HEAD"), "{:?}", text(&out));
    sh(&rig.work, &["checkout", "-q", "main"]);
    sh(
        &rig.work,
        &["commit", "-q", "--allow-empty", "-m", "unpushed"],
    );
    let out = rig.create("cards/card-2.md", None);
    assert!(text(&out).1.contains("lacks"), "{:?}", text(&out));
    assert_eq!(rig.origin_main(), before);
    assert!(rig.created().is_empty());
}

#[test]
fn a_main_that_moved_is_pulled_and_the_push_tried_once_more() {
    let rig = Publish::new();
    let bin = rig.moving_git(1, None);
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    let out = rig.create("cards/card-2.md", Some(&bin));
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.pushes(), 2);
    let pushed = rig.origin_main();
    let moved = sh(&rig.work, &["rev-parse", &format!("{pushed}^")]);
    assert_eq!(
        sh(&rig.work, &["log", "-1", "--format=%s", &moved]),
        "moved"
    );
    assert_eq!(
        sh(
            &rig.work,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", &pushed]
        ),
        "cards/card-2.md"
    );
    assert_eq!(rig.created()[0].json()["file"]["commit"], pushed.as_str());
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), pushed);
    assert_eq!(sh(&rig.work, &["status", "--porcelain"]), "");
}

#[test]
fn a_pull_before_the_retry_keeps_an_ignored_file_main_gained() {
    let rig = Publish::new();
    let before = rig.origin_main();
    let bin = rig.moving_git(1, Some("draft.md"));
    rig.ignored("draft.md", "mine\n");
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    let out = rig.create("cards/card-2.md", Some(&bin));
    assert!(!out.status.success());
    assert!(text(&out).1.contains("draft.md"), "{:?}", text(&out));
    assert_eq!(
        std::fs::read_to_string(rig.work.join("draft.md")).unwrap(),
        "mine\n"
    );
    assert_eq!(rig.pushes(), 1);
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), before);
    assert!(rig.created().is_empty());
}

#[test]
fn main_following_the_push_keeps_an_ignored_file_main_gained() {
    let rig = Publish::new();
    let before = rig.origin_main();
    let side = rig.side();
    std::fs::write(side.join("draft.md"), "upstream\n").unwrap();
    sh(&side, &["add", "draft.md"]);
    sh(&side, &["commit", "-q", "-m", "draft"]);
    sh(&side, &["push", "-q", "origin", "HEAD:main"]);
    rig.ignored("draft.md", "mine\n");
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    let out = rig.create("cards/card-2.md", None);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("did not follow"), "{:?}", text(&out));
    assert_eq!(
        std::fs::read_to_string(rig.work.join("draft.md")).unwrap(),
        "mine\n"
    );
    let pushed = rig.origin_main();
    assert_eq!(rig.created()[0].json()["file"]["commit"], pushed.as_str());
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), before);
}

#[test]
fn a_new_card_file_without_a_plan_token_pushes_nothing() {
    let rig = Publish::new();
    let before = rig.origin_main();
    std::fs::remove_dir_all(&rig.tokens).unwrap();
    std::fs::create_dir(&rig.tokens).unwrap();
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    let out = rig.create("cards/card-2.md", None);
    assert!(!out.status.success());
    assert_eq!(rig.origin_main(), before);
    assert!(rig.created().is_empty());
}

#[test]
fn a_main_that_moves_on_both_pushes_registers_nothing() {
    let rig = Publish::new();
    let bin = rig.moving_git(2, None);
    std::fs::write(rig.work.join("cards/card-2.md"), "two\n").unwrap();
    let out = rig.create("cards/card-2.md", Some(&bin));
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("moved during both pushes"),
        "{:?}",
        text(&out)
    );
    assert_eq!(rig.pushes(), 2);
    let origin = rig.dir.path().join("origin.git");
    assert_eq!(
        sh(&origin, &["log", "--format=%s", "-3", "main"]),
        "moved\nmoved\nstart"
    );
    assert!(rig.created().is_empty());
}

/// The file of the work card `id` of `demo`.
fn child_file(id: &str) -> String {
    format!(
        "+++\nname = \"cmrn:demo:card/{id}\"\ntitle = \"T\"\nclasses = [\"change\"]\nrepo = \"o/r\"\nrelies_on = []\n+++\n\nWork.\n"
    )
}

/// `cm child` under triage's claim, without `--at`.
impl Publish {
    /// As `new`, with triage's work token, and `cards/demo/` and `AGENTS.md` on origin's main.
    fn for_child(api: StandIn) -> Self {
        let rig = Self::with(api);
        token(&rig.tokens, "demo", "work", Some("triage"));
        let first = child_file("card-1");
        commit(
            &rig.work,
            &[("cards/demo/card-1.md", &first), ("AGENTS.md", "rules\n")],
            "cards",
        );
        rig
    }

    fn new_child() -> Self {
        Self::for_child(StandIn::start(|req, _| match no_history(req) {
            Some(answer) => answer,
            None => (200, created_reply(false)),
        }))
    }

    /// `cm child` of `file` onto `lane-a`, with `bin` first on PATH and `more` arguments.
    fn child(
        &self,
        file: &std::path::Path,
        bin: Option<&std::path::Path>,
        more: &[&str],
    ) -> std::process::Output {
        let mut args = vec!["--epoch", "demo", "child", "--lane", "triage"];
        args.extend(["--claim", "claim-1", "--on", "lane-a", "--new-line"]);
        args.extend(["--file", file.to_str().unwrap()]);
        args.extend(more);
        match bin {
            Some(bin) => cm_with_path(&self.api.url, &self.tokens, bin, &args),
            None => cm(&self.api.url, &self.tokens, &args),
        }
    }

    /// `path` in the checkout, holding `text`.
    fn write(&self, path: &str, text: &str) -> std::path::PathBuf {
        let file = self.work.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        file
    }

    /// Nothing was pushed since origin's main was `before`, and nothing registered.
    fn untouched(&self, before: &str) {
        assert_eq!(self.origin_main(), before);
        assert!(self.api.writes().is_empty());
    }
}

/// From the clone on main, a detached worktree and a second clone on main, each with other
/// changes staged, loose and committed.
#[test]
fn a_child_file_is_put_alone_on_main_and_registered_there_from_any_checkout() {
    let rig = Publish::new_child();
    let detached = rig.dir.path().join("detached");
    sh(
        &rig.work,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            detached.to_str().unwrap(),
        ],
    );
    let second = rig.side();
    for (n, checkout) in [&rig.work, &detached, &second].into_iter().enumerate() {
        let before = rig.origin_main();
        let id = format!("new-{n}");
        let path = format!("cards/demo/{id}.md");
        let put = |path: &str, text: &str| {
            std::fs::create_dir_all(checkout.join(path).parent().unwrap()).unwrap();
            std::fs::write(checkout.join(path), text).unwrap();
        };
        put("committed.txt", "committed\n");
        sh(checkout, &["add", "committed.txt"]);
        sh(checkout, &["commit", "-q", "-m", "local"]);
        put("AGENTS.md", "changed\n");
        put(".claude/settings.json", "{}\n");
        sh(checkout, &["add", ".claude/settings.json"]);
        put(&path, &child_file(&id));
        let state = || {
            (
                sh(checkout, &["rev-parse", "HEAD"]),
                sh(checkout, &["status", "--porcelain"]),
            )
        };
        let stood = state();

        let out = rig.child(&checkout.join(&path), None, &["--front"]);

        assert!(out.status.success(), "{:?}", text(&out));
        let origin = rig.dir.path().join("origin.git");
        let pushed = rig.origin_main();
        let parent = sh(&origin, &["rev-parse", &format!("{pushed}^")]);
        assert_eq!(parent, before);
        assert_eq!(
            sh(
                &origin,
                &["diff-tree", "--name-status", "-r", &parent, &pushed]
            ),
            format!("A\t{path}")
        );
        assert_eq!(state(), stood);
        let sent = rig.api.writes().pop().unwrap();
        assert_eq!(
            sent.path,
            format!("/v1/epochs/demo/claims/claim-1/children/{id}")
        );
        let sent = sent.json();
        assert_eq!(sent["file"]["commit"], pushed.as_str());
        assert_eq!(sent["file"]["path"], path.as_str());
        assert_eq!(sent["file"]["text"], child_file(&id).as_str());
        assert_eq!(sent["front"], true);
    }
    assert_eq!(rig.api.writes().len(), 3);
}

/// As a triage worker runs it: the claim and its epoch are the worktree's, whose `HEAD` is
/// detached, and `--file` is in it.
#[test]
fn a_child_file_is_published_under_the_claim_its_detached_worktree_holds() {
    let rig = Publish::new_child();
    sh(&rig.work, &["checkout", "-q", "--detach"]);
    let tip = rig.origin_main();
    let claim = json!({"epoch": "demo", "lane": "triage", "launch": "launch-1", "reap": [],
        "tip": tip, "direct": false, "card": "card-1~bug~1", "claim": "claim-1",
        "card_kind": "bug", "generation": 1, "lease_until": null, "target": null,
        "judges": null, "pins": []});
    rig.write(".cm/claim.json", &claim.to_string());
    let child = |path: &str, id: &str| {
        let file = rig.write(path, &child_file(id));
        let mut args = vec!["child", "--worktree", rig.work.to_str().unwrap()];
        args.extend(["--launch", "launch-1", "--on", "lane-a", "--front"]);
        args.push("--new-line");
        args.extend(["--file", file.to_str().unwrap()]);
        cm(&rig.api.url, &rig.tokens, &args)
    };
    let out = child("cards/rain/new.md", "new");
    assert!(
        text(&out).1.contains("<cards folder>/demo/new.md"),
        "{:?}",
        text(&out)
    );
    rig.untouched(&tip);
    let out = child("cards/demo/new.md", "new");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), tip);
    let sent = rig.api.writes();
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/children/new");
    assert_eq!(sent[0].json()["file"]["commit"], rig.origin_main().as_str());
}

#[test]
fn a_child_file_that_is_not_the_cards_own_pushes_nothing() {
    let rig = Publish::new_child();
    let before = rig.origin_main();
    let whole = child_file("new");
    let without = |field: &str| {
        let kept = whole.lines().filter(|l| !l.starts_with(field));
        kept.map(|l| format!("{l}\n")).collect::<String>()
    };
    let elsewhere = "this card's file is <cards folder>/demo/";
    let no_folder = "origin's main holds no such folder";
    let rows: &[(&str, &str, &[&str], &[&str])] = &[
        (
            ".claude/settings.json",
            "{}\n",
            &[],
            &[elsewhere, "it opens with no +++ header"],
        ),
        ("cards/new.md", &whole, &[], &[elsewhere]),
        ("new.md", &whole, &[], &[elsewhere]),
        ("cards/rain/new.md", &whole, &[], &[elsewhere]),
        ("cards/xdemo/new.md", &whole, &[], &[elsewhere]),
        ("cards/demo/new.txt", &whole, &[], &[elsewhere]),
        (
            "cards/demo/new.md",
            &whole,
            &["--card", "other"],
            &[elsewhere, "names cmrn:demo:card/new"],
        ),
        ("drafts/demo/new.md", &whole, &[], &[no_folder]),
        (
            "demo/new.md",
            &without("title"),
            &[],
            &[no_folder, "lacks title"],
        ),
        (
            "cards/demo/new.md",
            &child_file("other"),
            &[],
            &["names cmrn:demo:card/other"],
        ),
        (
            "cards/demo/new.md",
            &without("name"),
            &[],
            &["its header lacks name:"],
        ),
        (
            "cards/demo/new.md",
            &without("title"),
            &[],
            &["its header lacks title:"],
        ),
        (
            "cards/demo/new.md",
            &without("classes"),
            &[],
            &["its header lacks classes:"],
        ),
        (
            "cards/demo/new.md",
            &without("repo"),
            &[],
            &["its header lacks repo:"],
        ),
        (
            "cards/demo/new.md",
            &without("relies_on"),
            &[],
            &["its header lacks relies_on:"],
        ),
        (
            "cards/demo/new.md",
            "+++\nname = \"new\"\n+++\n",
            &[],
            &["lacks title, classes, repo, relies_on; its header names new"],
        ),
        (
            "cards/demo/new.md",
            "+++\ntitle = 5\n+++\n",
            &[],
            &["invalid type"],
        ),
        ("cards/demo/new.md", "+++\n", &[], &["never closes"]),
    ];
    for (path, body, more, whys) in rows {
        let file = rig.write(path, body);
        let out = rig.child(&file, None, more);
        let (_, stderr) = text(&out);
        assert!(!out.status.success(), "{path}");
        for why in whys.iter().chain(&["nothing was pushed or registered"]) {
            assert!(stderr.contains(why), "{path}, {why}: {stderr}");
        }
        rig.untouched(&before);
    }
    // A link is no card file, though what it names is one.
    let link = rig.work.join("cards/demo/link.md");
    std::os::unix::fs::symlink(rig.write("link-to.md", &child_file("link")), &link).unwrap();
    let out = rig.child(&link, None, &[]);
    assert!(
        text(&out).1.contains("is not a regular file"),
        "{:?}",
        text(&out)
    );
    rig.untouched(&before);
}

#[test]
fn a_child_push_is_made_again_when_main_moved_and_only_once() {
    for (moves, lands) in [(1, true), (2, false)] {
        let rig = Publish::new_child();
        let bin = rig.moving_git(moves, None);
        let file = rig.write("cards/demo/new.md", &child_file("new"));
        let out = rig.child(&file, Some(&bin), &[]);
        assert_eq!(out.status.success(), lands, "{:?}", text(&out));
        assert_eq!(rig.pushes(), 2);
        let subjects = sh(
            &rig.dir.path().join("origin.git"),
            &["log", "--format=%s", "-2", "main"],
        );
        if lands {
            assert_eq!(subjects, "Add cards/demo/new.md\nmoved");
            let sent = rig.api.writes()[0].json();
            assert_eq!(sent["file"]["commit"], rig.origin_main().as_str());
        } else {
            assert_eq!(subjects, "moved\nmoved");
            let (_, stderr) = text(&out);
            assert!(stderr.contains("moved during both pushes"), "{stderr}");
            assert!(stderr.contains("run it again"), "{stderr}");
            assert!(rig.api.writes().is_empty());
        }
    }
}

#[test]
fn a_child_push_made_again_does_not_bring_back_a_folder_main_dropped() {
    let rig = Publish::new_child();
    let bin = rig.moving_git_with(1, "'{real}' rm -q -r cards/demo &&");
    let file = rig.write("cards/demo/new.md", &child_file("new"));
    let out = rig.child(&file, Some(&bin), &[]);
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(stderr.contains("no longer holds the folder"), "{stderr}");
    assert_eq!(rig.pushes(), 1);
    let origin = rig.dir.path().join("origin.git");
    assert_eq!(sh(&origin, &["log", "--format=%s", "-1", "main"]), "moved");
    assert!(rig.api.writes().is_empty());
}

#[test]
fn a_child_whose_push_fails_or_whose_lane_has_no_token_is_not_registered() {
    let rig = Publish::new_child();
    let before = rig.origin_main();
    let file = rig.write("cards/demo/new.md", &child_file("new"));
    let hook = rig.dir.path().join("origin.git/hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    executable(&hook, "#!/bin/sh\nexit 1\n");
    let out = rig.child(&file, None, &[]);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("may have landed"), "{:?}", text(&out));
    rig.untouched(&before);

    std::fs::remove_file(&hook).unwrap();
    std::fs::remove_dir_all(&rig.tokens).unwrap();
    token(&rig.tokens, "demo", "read", None);
    let out = rig.child(&file, None, &[]);
    assert!(!out.status.success());
    rig.untouched(&before);
}

#[test]
fn a_child_whose_importance_is_no_level_is_refused_changing_nothing() {
    let rig = Publish::new_child();
    let path = "cards/demo/new.md";
    let file = |id: &str, word: &str| format!("{}\nImportance: {word}.\n", child_file(id));
    for word in ["must work", "nice to have"] {
        let before = rig.origin_main();
        let draft = rig.write(path, &file("new", word));
        let out = rig.child(&draft, None, &[]);
        assert!(!out.status.success());
        assert!(text(&out).1.contains(&no_level(path, word)), "{out:?}");
        rig.untouched(&before);
    }
    // From a commit main holds, the same.
    let at = commit(&rig.work, &[(path, &file("new", "must work"))], "add");
    let out = rig.child(&rig.work.join(path), None, &["--at", &at]);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains(&no_level(path, "must work")),
        "{out:?}"
    );
    assert!(rig.api.requests().is_empty());
    for (n, word) in LEVELS.iter().enumerate() {
        let id = format!("level-{n}");
        let draft = rig.write(&format!("cards/demo/{id}.md"), &file(&id, word));
        let out = rig.child(&draft, None, &[]);
        assert!(out.status.success(), "{out:?}");
    }
    assert_eq!(rig.api.writes().len(), LEVELS.len());
}

/// The way on it names registers the file as pushed; a corrected one needs a new id.
#[test]
fn a_child_pushed_but_not_registered_is_told_its_commit_and_what_to_do() {
    let refusals = std::sync::Mutex::new(1);
    let rig = Publish::for_child(StandIn::start(move |req, _| {
        if let Some(answer) = no_history(req) {
            return answer;
        }
        let mut left = refusals.lock().unwrap();
        match *left {
            0 => (200, created_reply(false)),
            _ => {
                *left -= 1;
                (409, problem("epoch_closed", "the epoch is closed"))
            }
        }
    }));
    let file = rig.write("cards/demo/new.md", &child_file("new"));
    let out = rig.child(&file, None, &[]);
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    let pushed = rig.origin_main();
    assert!(stderr.contains("the epoch is closed"), "{stderr}");
    let last = stderr.trim().lines().last().unwrap();
    for said in [
        format!("origin's main holds cards/demo/new.md at {pushed}"),
        format!("run this again with --at {pushed}"),
        "write the corrected card under a new id".to_owned(),
    ] {
        assert!(last.contains(&said), "{said}: {stderr}");
    }
    let out = rig.child(&file, None, &["--at", &pushed]);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = rig.api.writes();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].json(), sent[1].json());

    std::fs::write(&file, format!("{}Corrected.\n", child_file("new"))).unwrap();
    let out = rig.child(&file, None, &[]);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("Write this card under a new id"),
        "{:?}",
        text(&out)
    );
    assert_eq!(rig.origin_main(), pushed);
    assert_eq!(rig.api.writes().len(), 2);
}

/// `--at` reads the file at the commit as it always did: no folder or header is asked for,
/// only that an Importance is a level.
#[test]
fn a_child_registered_at_a_commit_pushes_nothing_and_needs_no_epoch_folder() {
    let rig = Publish::new_child();
    let before = rig.origin_main();
    std::fs::write(rig.work.join("cards/card-1.md"), "on disk\n").unwrap();
    let out = rig.child(&rig.work.join("cards/card-1.md"), None, &["--at", "HEAD"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.origin_main(), before);
    let sent = rig.api.writes()[0].json();
    assert_eq!(sent["file"]["commit"], before.as_str());
    assert_eq!(sent["file"]["text"], "one\n");
}

#[test]
fn a_gate_claim_lays_out_its_worktree_and_a_report_for_another_launch_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[(".gitignore", "/target/\n"), ("src.txt", "a\n")],
    );
    let judged = commit(&work, &[("src.txt", "b\n")], "the change under review");
    commit(&work, &[("src.txt", "c\n")], "later");
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("review"));
    let reply = json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "card-1~review~1",
        "card_kind": "review", "target": {"repository": "o/r", "branch": "card/demo/card-1"},
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Review the change.\n", "pins": [],
        "judges": {"kind": "commit", "commit": judged}});
    let api = StandIn::start(move |req, _| {
        match req.path.ends_with("/claims") {
        true => (200, reply.to_string()),
        false => (200, json!({"repeated": false, "receipt": {"kind": "judged", "card": "card-1~review~1", "verdict": "accept"}, "opened": []}).to_string()),
    }
    });
    std::fs::create_dir_all(work.join("target/debug")).unwrap();
    let w = work.to_str().unwrap();
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "claim",
            "--lane",
            "review",
            "--launch",
            "launch-1",
            "--card",
            "card-1",
            "--worktree",
            w,
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), judged);
    assert_eq!(
        std::fs::read_to_string(work.join(".cm/packet.md")).unwrap(),
        "Review the change.\n"
    );
    let claim: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(work.join(".cm/claim.json")).unwrap())
            .unwrap();
    assert_eq!(
        (claim["claim"].as_str(), claim["card_kind"].as_str()),
        (Some("claim-1"), Some("review"))
    );
    assert!(claim.get("reap").is_none());
    let mut legacy = claim;
    legacy["reap"] = json!(["target"]);
    std::fs::write(work.join(".cm/claim.json"), legacy.to_string()).unwrap();
    assert!(work.join(".cm/result.schema.json").exists());
    assert_eq!(sh(&work, &["status", "--porcelain"]), "");
    let sent = api.requests()[0].json();
    assert_eq!(sent["launch"], "launch-1");
    let out = cm(
        &api.url,
        &tokens,
        &[
            "verdict",
            "--worktree",
            w,
            "--launch",
            "launch-2",
            "--verdict",
            "accept",
        ],
    );
    assert!(
        text(&out).1.lines().any(|l| l.starts_with("stale: ")),
        "{:?}",
        text(&out)
    );
    assert_eq!(api.requests().len(), 1);
    let out = cm(
        &api.url,
        &tokens,
        &[
            "verdict",
            "--worktree",
            w,
            "--launch",
            "launch-1",
            "--verdict",
            "fix",
            "--finding",
            "row-1=the test is missing",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let posted = api.requests()[1].clone();
    assert_eq!(posted.path, "/v1/epochs/demo/claims/claim-1/result");
    assert_eq!(posted.json()["kind"], "verdict");
    assert_eq!(posted.json()["findings"][0]["row"], "row-1");
    assert!(work.join("target/debug").exists());
}

#[test]
fn a_conflict_verdict_is_only_sent_for_ship() {
    let dir = tempfile::tempdir().unwrap();
    let api = StandIn::start(|_, _| {
        (200, json!({"repeated": false, "receipt": {"kind": "judged", "card": "card-1~ship~1", "verdict": "conflict"}, "opened": []}).to_string())
    });
    let tokens = dir.path();
    for lane in ["review", "ship"] {
        token(tokens, "demo", "work", Some(lane));
        let out = cm(
            &api.url,
            tokens,
            &[
                "--epoch", "demo", "verdict", "conflict", "--lane", lane, "--claim", "claim-1",
            ],
        );
        if lane == "ship" {
            assert!(out.status.success(), "{:?}", text(&out));
        } else {
            assert!(!out.status.success());
            assert!(
                text(&out)
                    .1
                    .contains("only a ship claim can give a conflict verdict")
            );
            assert!(api.requests().is_empty());
        }
    }
    let sent = api.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/result");
    assert_eq!(sent[0].json()["verdict"], "conflict");
}

#[test]
fn nothing_claimable_exits_zero_and_says_so() {
    let api = StandIn::start(|_, _| (409, problem("nothing_claimable", "nothing on lane-a")));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "work", Some("lane-a"));
    let mut args = vec![
        "--epoch", "demo", "claim", "--lane", "lane-a", "--launch", "l1",
    ];
    let out = cm(&api.url, dir.path(), &args);
    assert!(out.status.success());
    assert_eq!(text(&out).0, "nothing claimable on lane-a\n");

    args.extend(["--card", "two"]);
    let out = cm(&api.url, dir.path(), &args);
    assert!(out.status.success());
    assert_eq!(
        text(&out).0,
        "nothing claimable for two or its descendants on lane-a\n"
    );

    args.push("--json");
    let out = cm(&api.url, dir.path(), &args);
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        json!({"claimed": null, "launch": "l1"})
    );
    let seen = api.requests();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[1].json()["card"], "two");
    assert_eq!(seen[1].json()["launch"], "l1");
}

#[test]
fn a_hand_claim_records_its_start_under_the_work_token_first() {
    let api = StandIn::start(|req, _| match req.path.ends_with("/starts") {
        true => (
            200,
            json!({"lane": "lane-a", "launch": req.json()["launch"]}).to_string(),
        ),
        false => (409, problem("nothing_claimable", "nothing")),
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "work", Some("lane-a"));
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "claim", "--lane", "lane-a"],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.requests();
    assert_eq!(seen[0].path, "/v1/epochs/demo/lanes/lane-a/starts");
    assert_eq!(seen[1].json()["launch"], seen[0].json()["launch"]);
}

#[test]
fn epoch_apply_refuses_a_model_alias_before_it_sends_anything() {
    let dir = tempfile::tempdir().unwrap();
    let table = LANES.replace(
        r#"harness = "codex", model = "model-a""#,
        r#"harness = "claude-print", model = "opus""#,
    );
    let work = repository(
        dir.path(),
        &[
            ("epochs/demo.toml", table.as_str()),
            ("recipes/frame.md", "{{card}}\n"),
            ("recipes/rubric.toml", "rows\n"),
        ],
    );
    let tokens = dir.path().join("tokens");
    for scope in ["plan", "admin"] {
        token(&tokens, "demo", scope, None);
    }
    let api = StandIn::start(|_, _| (500, String::new()));
    let table = work.join("epochs/demo.toml");
    let out = cm(
        &api.url,
        &tokens,
        &["--epoch", "demo", "epoch", "apply", table.to_str().unwrap()],
    );
    assert!(!out.status.success());
    let stderr = text(&out).1;
    assert!(
        stderr.contains("lane row 1 (lane-a): model opus is not a full Claude model ID"),
        "{stderr}"
    );
    assert!(api.requests().is_empty(), "{stderr}");
}

#[test]
fn epoch_apply_sends_the_committed_table_and_never_a_local_edit() {
    let dir = tempfile::tempdir().unwrap();
    let committed = LANES.replace(
        "after = []",
        r#"after = [[{ name = "review", lane = "review" }]]"#,
    );
    let work = repository(
        dir.path(),
        &[
            ("epochs/demo.toml", committed.as_str()),
            ("recipes/frame.md", "{{card}}\n"),
            ("recipes/rubric.toml", "rows\n"),
        ],
    );
    std::fs::write(work.join("epochs/demo.toml"), LANES).unwrap();
    let tokens = dir.path().join("tokens");
    for scope in ["plan", "admin"] {
        token(&tokens, "demo", scope, None);
    }
    let api = StandIn::start(|req, _| {
        let path = req.path.as_str();
        if req.method == "PUT" && path.starts_with("/v1/revisions/") {
            let name = path.trim_start_matches("/v1/revisions/");
            (200, json!({"reference": format!("cmrn::{name}@{}", req.json()["commit"].as_str().unwrap_or_default()), "hash": req.json()["hash"], "mark": "0123456789abcdef0123456789abcdef"}).to_string())
        } else {
            (
                200,
                json!({"epoch": "demo", "lanes": ["lane-a"]}).to_string(),
            )
        }
    });
    let table = work.join("epochs/demo.toml");
    let out = cm(
        &api.url,
        &tokens,
        &["--epoch", "demo", "epoch", "apply", table.to_str().unwrap()],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let applied = api.requests().last().unwrap().json();
    assert_eq!(
        applied["lanes"][0]["lane"]["after"][0][0]["lane"], "review",
        "the table HEAD holds, with its review"
    );
}

#[test]
fn epoch_apply_prints_why_the_api_keeps_a_lane_or_refuses_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            ("epochs/demo.toml", LANES),
            ("recipes/frame.md", "{{card}}\n"),
            ("recipes/rubric.toml", "rows\n"),
        ],
    );
    let tokens = dir.path().join("tokens");
    for scope in ["plan", "admin"] {
        token(&tokens, "demo", scope, None);
    }
    let table = work.join("epochs/demo.toml");
    for code in ["lane_holds_cards", "lane_was_dropped"] {
        let api = StandIn::start(
            move |req, _| match req.path.strip_prefix("/v1/revisions/") {
                Some(name) => {
                    let body = req.json();
                    let commit = body["commit"].as_str().unwrap();
                    let reply = json!({"reference": format!("cmrn::{name}@{commit}"),
                    "hash": body["hash"], "mark": "0123456789abcdef0123456789abcdef"});
                    (200, reply.to_string())
                }
                None => (409, problem(code, "lane-b is refused")),
            },
        );
        let args = ["--epoch", "demo", "epoch", "apply", table.to_str().unwrap()];
        let out = cm(&api.url, &tokens, &args);
        assert!(!out.status.success());
        let stderr = text(&out).1;
        assert!(
            stderr.contains(&format!("refused {code}: lane-b is refused")),
            "{stderr}"
        );
    }
}

#[test]
fn a_worktree_claim_without_its_card_is_refused_before_any_call() {
    let api = StandIn::start(|_, _| (409, problem("nothing_claimable", "nothing")));
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src.txt", "a\n")]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    for launch in [&["--launch", "l1"][..], &[][..]] {
        let mut args = vec![
            "--epoch",
            "demo",
            "claim",
            "--lane",
            "lane-a",
            "--worktree",
            work.to_str().unwrap(),
        ];
        args.extend_from_slice(launch);
        let out = cm(&api.url, &tokens, &args);
        assert!(!out.status.success());
        assert!(text(&out).1.contains("--card"), "{:?}", text(&out));
    }
    assert!(api.requests().is_empty());
}

#[test]
fn a_gateway_page_or_an_empty_5xx_is_sent_again_like_any_5xx() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("recipes/frame.md", "{{card}}\n")]);
    let at = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "admin", None);
    let api = StandIn::start(|req, n| {
        match n {
        0 => (502, "<html><body>Bad Gateway</body></html>".to_owned()),
        1 => (503, String::new()),
        _ => (200, json!({"reference": format!("cmrn::template/frame@{}", req.json()["commit"].as_str().unwrap_or_default()), "hash": req.json()["hash"], "mark": "0123456789abcdef0123456789abcdef"}).to_string()),
    }
    });
    let file = work.join("recipes/frame.md");
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "revision",
            "accept",
            "--kind",
            "template",
            "--id",
            "frame",
            "--file",
            file.to_str().unwrap(),
            "--at",
            &at,
            "--first",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.requests();
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|r| r.body == seen[0].body));
    assert!(text(&out).1.contains("502"), "{:?}", text(&out));
}

/// A gate card claimed into a fresh worktree with a `target/` there.
fn gate_claimed(dir: &std::path::Path) -> (StandIn, std::path::PathBuf, std::path::PathBuf) {
    let work = repository(dir, &[(".gitignore", "/target/\n"), ("src.txt", "a\n")]);
    let judged = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.join("tokens");
    token(&tokens, "demo", "work", Some("review"));
    let reply = json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "card-1~review~1",
        "card_kind": "review", "target": {"repository": "o/r", "branch": "card/demo/card-1"},
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Review it.\n", "pins": [],
        "judges": {"kind": "commit", "commit": judged}});
    let api = StandIn::start(move |req, _| {
        match req.path.ends_with("/claims") {
        true => (200, reply.to_string()),
        false => (200, json!({"repeated": false, "receipt": {"kind": "judged", "card": "card-1~review~1", "verdict": "accept"}, "opened": []}).to_string()),
    }
    });
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "claim",
            "--lane",
            "review",
            "--launch",
            "launch-1",
            "--card",
            "card-1",
            "--worktree",
            work.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    std::fs::create_dir_all(work.join("target/debug")).unwrap();
    (api, work, tokens)
}

#[test]
fn the_runner_releases_a_worktree_claim_with_its_own_token() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens) = gate_claimed(dir.path());
    std::fs::remove_file(tokens.join("demo/review.jwt")).unwrap();
    token(&tokens, "demo", "run", None);
    let w = work.to_str().unwrap();
    let release = |launch: &str| {
        cm(
            &api.url,
            &tokens,
            &[
                "release",
                "--worktree",
                w,
                "--launch",
                launch,
                "--run",
                "--reason",
                "the runner gives back what it started",
            ],
        )
    };
    let out = release("launch-2");
    assert!(text(&out).1.starts_with("stale:"), "{:?}", text(&out));
    assert_eq!(api.requests().len(), 1);
    let out = release("launch-1");
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = api.requests()[1].clone();
    assert_eq!(sent.path, "/v1/epochs/demo/claims/claim-1/release");
    let run = std::fs::read_to_string(tokens.join("demo/@run.jwt")).unwrap();
    assert_eq!(
        sent.header("authorization"),
        Some(format!("Bearer {}", run.trim()).as_str())
    );
}

/// A stand-in that hands out work card `card-1` at `base` and takes any report.
fn work_api(base: &str) -> StandIn {
    work_api_answering(base, "card/demo/card-1", None)
}

/// A claim reply for work card `card-1` of epoch `demo`, spelt as the server spells it: its
/// pin `cmrn:demo:card/card-1@<base>`, and its target `o/r` on `branch` from `base`.
fn work_reply(base: &str, branch: &str) -> serde_json::Value {
    json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "card-1",
        "card_kind": "work", "target": {"repository": "o/r", "branch": branch,
            "base": {"from": "client", "commit": base}},
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Do the work.\n",
        "pins": [{"reference": format!("cmrn:demo:card/card-1@{base}"), "hash": "00"}]})
}

/// As `work_api`, with the claim's target branch `branch`, and every registration answered
/// `refused` when given.
fn work_api_answering(base: &str, branch: &str, refused: Option<(u16, String)>) -> StandIn {
    work_api_replying(work_reply(base, branch), refused)
}

/// A stand-in that answers every claim with `reply`, every registration with `refused` when
/// given, registrations and reports as the service does, and takes any other report.
fn work_api_replying(reply: serde_json::Value, refused: Option<(u16, String)>) -> StandIn {
    let store = std::sync::Mutex::new(Store::default());
    StandIn::start(move |req, _| {
        if let (true, Some((status, body))) = (req.path.starts_with("/v1/revisions/"), &refused) {
            return (*status, body.clone());
        }
        if let Some(answer) = store.lock().unwrap().answer(req) {
            return answer;
        }
        match req.path.ends_with("/claims") {
            true => (200, reply.to_string()),
            false => (200, json!({"repeated": false, "receipt": {"kind": "submitted", "card": "card-1", "submission": 1}, "opened": []}).to_string()),
        }
    })
}

fn claim_work(
    api: &StandIn,
    tokens: &std::path::Path,
    work: &std::path::Path,
    more: &[&str],
) -> std::process::Output {
    let mut args = vec![
        "--epoch",
        "demo",
        "claim",
        "--lane",
        "lane-a",
        "--launch",
        "launch-1",
        "--card",
        "card-1",
        "--worktree",
        work.to_str().unwrap(),
    ];
    args.extend_from_slice(more);
    cm(&api.url, tokens, &args)
}

#[test]
fn a_reused_worktree_keeps_the_card_branch_and_its_unpushed_commits() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[(".gitignore", "/target/\n"), ("src.txt", "a\n")],
    );
    let base = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["checkout", "-q", "-b", "card/demo/card-1"]);
    std::fs::write(work.join("src.txt"), "earlier work\n").unwrap();
    sh(
        &work,
        &["commit", "-q", "-am", "earlier work, never pushed"],
    );
    let earlier = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["checkout", "-q", "--detach", "main"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&work, &["branch", "--show-current"]), "card/demo/card-1");
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), earlier);

    sh(&work, &["checkout", "-q", "--detach", &base]);
    std::fs::write(work.join("src.txt"), "someone else's work\n").unwrap();
    sh(&work, &["commit", "-q", "-am", "pushed elsewhere"]);
    sh(
        &work,
        &["push", "-q", "origin", "HEAD:refs/heads/card/demo/card-1"],
    );
    sh(&work, &["checkout", "-q", "--detach", "main"]);
    let mut reply = work_reply(&base, "card/demo/card-1");
    reply["claim"] = json!("claim-2");
    let later = work_api_replying(reply, None);
    let out = claim_work(&later, &tokens, &work, &[]);
    assert!(
        !out.status.success(),
        "a branch that cannot fast-forward is not reset"
    );
    assert!(
        text(&out).1.contains("claim claim-2 of launch launch-1"),
        "{:?}",
        text(&out)
    );
    assert_eq!(sh(&work, &["rev-parse", "card/demo/card-1"]), earlier);
    assert!(
        later
            .requests()
            .last()
            .unwrap()
            .path
            .ends_with("/claims/claim-2/release")
    );
}

#[test]
fn a_layout_failure_gives_the_claim_back_and_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            DIRECT_GRANT,
            (".gitignore", "/target/\n"),
            ("src.txt", "a\n"),
        ],
    );
    let base = sh(&work, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(work.join(".cm/packet.md")).unwrap();
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("claim claim-1 of launch launch-1"),
        "{:?}",
        text(&out)
    );
    let seen = api.requests();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].path, "/v1/epochs/demo/claims/claim-1/release");
}

#[test]
fn a_worktree_submits_a_named_commit_only_once_origin_main_holds_it() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            DIRECT_GRANT,
            (".gitignore", "/target/\n"),
            ("src.txt", "a\n"),
        ],
    );
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    std::fs::write(work.join("src.txt"), "local only\n").unwrap();
    sh(&work, &["commit", "-q", "-am", "local only"]);
    let local = sh(&work, &["rev-parse", "HEAD"]);
    let w = work.to_str().unwrap();
    let submit = |commit: &str| {
        cm(
            &api.url,
            &tokens,
            &[
                "submit",
                "--worktree",
                w,
                "--launch",
                "launch-1",
                "--commit",
                commit,
            ],
        )
    };
    let out = submit(&local);
    assert!(
        text(&out).1.contains("not on origin/main"),
        "{:?}",
        text(&out)
    );
    assert_eq!(api.requests().len(), 1);
    sh(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let out = submit(&local);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = api.requests()[1].json();
    assert_eq!(sent["revision"]["commit"], local.as_str());
}

/// A gate claim of `card-1` that judges `judged`, into `worktree`, with `env` added.
fn gate_claim(
    dir: &std::path::Path,
    judged: &str,
    worktree: &std::path::Path,
    env: &[(&str, &str)],
) -> (StandIn, std::process::Output) {
    let tokens = dir.join("tokens");
    token(&tokens, "demo", "work", Some("review"));
    let reply = json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "card-1~review~1",
        "card_kind": "review", "target": {"repository": "o/r", "branch": "card/demo/card-1"},
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Review it.\n", "pins": [],
        "judges": {"kind": "commit", "commit": judged}});
    let api = StandIn::start(move |req, _| {
        match req.path.ends_with("/claims") {
        true => (200, reply.to_string()),
        false => (
            200,
            json!({"repeated": false, "receipt": {"kind": "released", "card": "card-1~review~1"}, "opened": []})
                .to_string(),
        ),
    }
    });
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", &tokens)
        .envs(env.iter().copied())
        .args([
            "--epoch",
            "demo",
            "claim",
            "--lane",
            "review",
            "--launch",
            "launch-1",
            "--card",
            "card-1",
            "--worktree",
            worktree.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    (api, out)
}

/// Case table 5, Ar7: a judged commit from the reply is an object id before Git sees it,
/// so text chosen by a submitter never reaches `git fetch` as an option.
#[test]
fn a_judged_commit_that_is_not_an_object_id_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[(".gitignore", "/target/\n"), ("src.txt", "a\n")],
    );
    let head = sh(&work, &["rev-parse", "HEAD"]);
    std::fs::write(work.join("src.txt"), "uncommitted\n").unwrap();
    let made = dir.path().join("made");
    let judged = format!("--upload-pack=touch {};", made.display());
    let (_api, out) = gate_claim(dir.path(), &judged, &work, &[]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(!made.exists(), "the reply's text ran as a command");
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(work.join("src.txt")).unwrap(),
        "uncommitted\n"
    );
}

/// Ar10: a worktree is a checkout's top, so a folder inside another checkout is refused
/// before the claim is sent, and that checkout's uncommitted work survives.
#[test]
fn a_worktree_inside_another_checkout_is_refused_before_the_claim() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[(".gitignore", "/target/\n"), ("src.txt", "a\n")],
    );
    let judged = sh(&work, &["rev-parse", "HEAD"]);
    std::fs::write(work.join("src.txt"), "uncommitted\n").unwrap();
    let inside = work.join("scratch/wt");
    std::fs::create_dir_all(&inside).unwrap();
    let (api, out) = gate_claim(dir.path(), &judged, &inside, &[]);
    assert_eq!(
        std::fs::read_to_string(work.join("src.txt")).unwrap(),
        "uncommitted\n"
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("checkout's top"), "{:?}", text(&out));
    assert!(api.requests().is_empty());
}

/// En2: a caller's `GIT_LITERAL_PATHSPECS` changes no Git cm starts, so a worktree claim
/// still lays out.
#[test]
fn a_callers_literal_pathspecs_does_not_refuse_a_claim() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[(".gitignore", "/target/\n"), ("src.txt", "a\n")],
    );
    let judged = sh(&work, &["rev-parse", "HEAD"]);
    let (api, out) = gate_claim(
        dir.path(),
        &judged,
        &work,
        &[("GIT_LITERAL_PATHSPECS", "1")],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(work.join(".cm/claim.json").exists());
    assert_eq!(api.requests().len(), 1);
}

/// Re9: the pull request reported is the one whose head is the commit cm pushed, in the
/// repository it pushed to; a fork's of the same branch name is never the card's.
#[test]
fn the_pull_request_reported_is_the_one_whose_head_was_pushed_here() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[(".gitignore", "/target/\n"), ("src.txt", "a\n")],
    );
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    std::fs::write(work.join("src.txt"), "the card's work\n").unwrap();
    let bin = dir.path().join("bin");
    tool(
        &bin,
        "gh",
        &format!(
            r#"{REST}
h=$(git rev-parse HEAD)
case $call in
list)
  echo "[$(from='{{"full_name":"fork/r"}}'; pull 9 "$h" OPEN),"
  echo "$(pull 8 0123456789abcdef0123456789abcdef01234567 OPEN),$(pull 1 "$h" OPEN)]" ;;
read|edit) [ "$number" = 1 ] && pull 1 "$h" OPEN ;;
*) exit 1 ;;
esac"#
        ),
    );
    let out = cm_with_path(
        &api.url,
        &tokens,
        &bin,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "the card's work",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(
        !text(&out).1.contains("could not update"),
        "{:?}",
        text(&out)
    );
    let sent = api.requests().last().unwrap().json();
    assert_eq!(
        sent["revision"]["pull"],
        "https://forge.example.invalid/o/r/pull/1"
    );
}

/// A direct card claimed into a fresh worktree whose main holds `rules/r.md`, the card's
/// work committed on it with `files`. Returns the stand-in, the worktree, the tokens and
/// main's tip.
fn direct_claimed(
    dir: &std::path::Path,
    files: &[(&str, &str)],
) -> (StandIn, std::path::PathBuf, std::path::PathBuf, String) {
    let work = repository(
        dir,
        &[
            DIRECT_GRANT,
            (".gitignore", "/target/\n"),
            ("src.txt", "a\n"),
            ("rules/r.md", "a rule\n"),
        ],
    );
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    for (path, body) in files {
        std::fs::write(work.join(path), body).unwrap();
    }
    sh(&work, &["add", "--all"]);
    sh(
        &work,
        &["commit", "-q", "--allow-empty", "-m", "the card's work"],
    );
    (api, work, tokens, base)
}

fn origin_main(work: &std::path::Path) -> String {
    sh(
        &work.join("../origin.git"),
        &["rev-parse", "refs/heads/main"],
    )
}

#[test]
fn a_submit_with_an_empty_adoption_path_stops_before_commit() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, base) = direct_claimed(dir.path(), &[]);
    let head = sh(&work, &["rev-parse", "HEAD"]);
    std::fs::write(work.join("src.txt"), "pending work\n").unwrap();

    let out = cm(
        &api.url,
        &tokens,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "Update a rule",
            "--adopt",
            "rule/r=",
        ],
    );

    assert!(!out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), head, "{:?}", text(&out));
    assert!(text(&out).1.contains("--adopt rule/r=: <kind>/<id>=<path>"));
    assert_eq!(origin_main(&work), base);
    assert_eq!(api.requests().len(), 1);
}

/// Case table 6, Su7 and Su8 (G2): every `--adopt` is split, and its file read, before the
/// push, so a typo leaves main as it was.
#[test]
fn a_bad_adopt_is_refused_before_anything_is_pushed() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, base) = direct_claimed(dir.path(), &[("src.txt", "work\n")]);
    let w = work.to_str().unwrap();
    for bad in [
        "rule/r",
        "rr=rules/r.md",
        "rule/r=rules/nope.md",
        "rule/r=rules",
    ] {
        let out = cm(
            &api.url,
            &tokens,
            &[
                "submit",
                "--worktree",
                w,
                "--launch",
                "launch-1",
                "--summary",
                "s",
                "--adopt",
                bad,
            ],
        );
        assert!(!out.status.success(), "{bad}: {:?}", text(&out));
        assert_eq!(origin_main(&work), base, "{bad}: main moved");
    }
    let out = cm(
        &api.url,
        &tokens,
        &[
            "submit",
            "--worktree",
            w,
            "--launch",
            "launch-1",
            "--summary",
            "\nbody",
        ],
    );
    assert!(!out.status.success(), "an empty title: {:?}", text(&out));
    assert_eq!(origin_main(&work), base, "an empty title: main moved");
    assert_eq!(api.requests().len(), 1);
}

/// Su6 (G4): `--commit` with `--adopt` registers the file at that commit and names it,
/// and `--adopt` without a worktree is refused.
#[test]
fn a_named_commit_registers_what_it_adopts() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, base) = direct_claimed(dir.path(), &[]);
    sh(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let pushed = sh(&work, &["rev-parse", "HEAD"]);
    let out = cm(
        &api.url,
        &tokens,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--commit",
            &pushed,
            "--adopt",
            "rule/r=rules/r.md",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = api.requests().last().unwrap().json();
    assert_eq!(sent["revision"]["commit"], pushed.as_str());
    assert_eq!(
        sent["adopts"][0]["reference"],
        format!("cmrn::rule/r@{pushed}")
    );
    let seen = api.requests().len();
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "submit",
            "--lane",
            "lane-a",
            "--claim",
            "claim-1",
            "--commit",
            &base,
            "--adopt",
            "rule/r=rules/r.md",
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert_eq!(api.requests().len(), seen);
}

/// Rb7, Rb8, Rb10 (G1): a submit refuses while a Git operation is in progress, or while a
/// direct card's HEAD is on a branch, and publishes nothing.
#[test]
fn a_submit_refuses_while_a_git_operation_is_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, base) = direct_claimed(dir.path(), &[("src.txt", "card\n")]);
    let card = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["checkout", "-q", "-b", "side", &base]);
    std::fs::write(work.join("src.txt"), "side\n").unwrap();
    sh(&work, &["commit", "-q", "-am", "side, not the card's"]);
    std::fs::write(work.join("other.txt"), "side two\n").unwrap();
    sh(&work, &["add", "--all"]);
    sh(&work, &["commit", "-q", "-m", "side two"]);
    sh(&work, &["checkout", "-q", "--detach", &card]);
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(&work)
            .args(args)
            .output()
            .unwrap()
    };
    let resolve = || {
        std::fs::write(work.join("src.txt"), "resolved\n").unwrap();
        sh(&work, &["add", "src.txt"]);
    };
    let w = work.to_str().unwrap();
    let submit = || {
        cm(
            &api.url,
            &tokens,
            &[
                "submit",
                "--worktree",
                w,
                "--launch",
                "launch-1",
                "--summary",
                "s",
            ],
        )
    };
    type State<'a> = (&'a str, &'a dyn Fn(), &'a [&'a str], &'a str);
    let states: [State; 4] = [
        (
            "a merge, resolved and staged",
            &|| {
                git(&["merge", "-q", "side~1"]);
                resolve();
            },
            &["merge", "--abort"],
            "MERGE_HEAD",
        ),
        (
            "a cherry-pick of two, resolved and staged",
            &|| {
                git(&["cherry-pick", "side~1", "side"]);
                resolve();
            },
            &["cherry-pick", "--abort"],
            "CHERRY_PICK_HEAD",
        ),
        (
            "a bisect",
            &|| {
                git(&["bisect", "start"]);
            },
            &["bisect", "reset"],
            "BISECT_LOG",
        ),
        (
            "a direct card on a branch",
            &|| {
                git(&["checkout", "-q", "-b", "mine"]);
            },
            &["checkout", "-q", "--detach"],
            "on the branch mine",
        ),
    ];
    for (what, start, end, want) in states {
        start();
        let out = submit();
        assert!(!out.status.success(), "{what}: {:?}", text(&out));
        let said = text(&out).1;
        assert!(said.contains(want), "{what}: {said}");
        assert_eq!(origin_main(&work), base, "{what}: main moved");
        git(end);
        sh(&work, &["checkout", "-q", "--force", "--detach", &card]);
    }
    assert_eq!(api.requests().len(), 1);
}

/// To10 and To14 (G6): a Git folder is in no work tree, so it is refused before the claim,
/// and a submodule's checkout, which its Git folder names, keeps its edit.
#[test]
fn a_git_folder_given_as_the_worktree_is_refused_before_the_claim() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src.txt", "a\n")]);
    let judged = sh(&work, &["rev-parse", "HEAD"]);
    let (api, out) = gate_claim(dir.path(), &judged, &work.join(".git"), &[]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("no work tree"), "{:?}", text(&out));
    assert!(api.requests().is_empty());

    let module = dir.path().join("module");
    std::fs::create_dir_all(&module).unwrap();
    let module = repository(&module, &[("m.txt", "m\n")]);
    let url = module.to_str().unwrap();
    sh(
        &work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            url,
            "sub",
        ],
    );
    sh(&work, &["commit", "-q", "-m", "a submodule"]);
    std::fs::write(work.join("sub/m.txt"), "uncommitted\n").unwrap();
    std::fs::write(work.join("sub/untracked.txt"), "mine\n").unwrap();
    let judged = sh(&work.join("sub"), &["rev-parse", "HEAD"]);
    let modules = work.join(".git/modules/sub");
    let (api, out) = gate_claim(dir.path(), &judged, &modules, &[]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(api.requests().is_empty());
    assert_eq!(
        std::fs::read_to_string(work.join("sub/m.txt")).unwrap(),
        "uncommitted\n"
    );
    assert!(work.join("sub/untracked.txt").exists());
}

/// Oi2 (G8): a judged id that is a tag object's is refused before the forced checkout, so
/// the worktree's edit and untracked file survive.
#[test]
fn a_judged_tag_is_refused_before_the_worktree_is_reset() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src.txt", "a\n")]);
    sh(&work, &["tag", "-a", "judged", "-m", "a tag"]);
    sh(&work, &["push", "-q", "origin", "judged"]);
    let tag = sh(&work, &["rev-parse", "judged"]);
    assert_ne!(tag, sh(&work, &["rev-parse", "HEAD"]));
    std::fs::write(work.join("src.txt"), "uncommitted\n").unwrap();
    std::fs::write(work.join("untracked.txt"), "mine\n").unwrap();
    let (_api, out) = gate_claim(dir.path(), &tag, &work, &[]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("not a commit"), "{:?}", text(&out));
    assert_eq!(
        std::fs::read_to_string(work.join("src.txt")).unwrap(),
        "uncommitted\n"
    );
    assert!(work.join("untracked.txt").exists());
}

/// Pu2, Pu3, Pu7, Pu10 and V4 to V6 (G5): the list and the create name origin's repository; the pull request is accepted only from a read that says it is open;
/// and two push URLs name no one repository.
#[test]
fn every_forge_call_names_origin_and_only_an_open_pull_request_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src.txt", "a\n")]);
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let upstream = dir.path().join("upstream.git");
    sh(
        dir.path(),
        &["init", "-q", "--bare", upstream.to_str().unwrap()],
    );
    sh(
        &work,
        &["remote", "add", "upstream", upstream.to_str().unwrap()],
    );
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    std::fs::write(work.join("src.txt"), "the card's work\n").unwrap();
    let origin = dir.path().join("origin.git");
    let bin = dir.path().join("bin");
    tool(
        &bin,
        "gh",
        &format!(
            r#"{REST}
case "$2" in "repos/$(basename '{root}')/origin/pulls"*) ;; *) echo "not origin: $*" >&2; exit 1 ;; esac
h=$(git rev-parse HEAD)
case $call in
list) if [ -e '{listed}' ]; then echo "[$(pull 2 "$h" OPEN)]"; else echo '[]'; fi ;;
open) pull 1 "$h" OPEN ;;
read) pull "$number" "$h" "$(cat '{state}')" ;;
edit) echo "$*" >> '{edits}' ;;
*) exit 1 ;;
esac"#,
            root = dir.path().display(),
            state = dir.path().join("state").display(),
            listed = dir.path().join("listed").display(),
            edits = dir.path().join("edits").display(),
        ),
    );
    let w = work.to_str().unwrap();
    let submit = |state: &str| {
        std::fs::write(dir.path().join("state"), state).unwrap();
        cm_with_path(
            &api.url,
            &tokens,
            &bin,
            &[
                "submit",
                "--worktree",
                w,
                "--launch",
                "launch-1",
                "--summary",
                "s",
            ],
        )
    };
    let out = submit("OPEN");
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = api.requests().last().unwrap().json();
    assert_eq!(
        sent["revision"]["pull"],
        "https://forge.example.invalid/o/r/pull/1"
    );
    let seen = api.requests().len();
    for (state, said) in [("CLOSED", "CLOSED, not open"), ("MERGED", "--commit")] {
        let out = submit(state);
        assert!(!out.status.success(), "{state}: {:?}", text(&out));
        assert!(text(&out).1.contains(said), "{state}: {:?}", text(&out));
    }
    std::fs::write(dir.path().join("listed"), "").unwrap();
    let out = submit("CLOSED");
    assert!(
        !out.status.success(),
        "listed, then closed: {:?}",
        text(&out)
    );
    std::fs::remove_file(dir.path().join("listed")).unwrap();
    assert!(
        !dir.path().join("edits").exists(),
        "edited a new or closed pull request"
    );
    let second = dir.path().join("second.git");
    sh(
        dir.path(),
        &["init", "-q", "--bare", second.to_str().unwrap()],
    );
    for url in [&origin, &second] {
        let url = url.to_str().unwrap();
        sh(
            &work,
            &["remote", "set-url", "--add", "--push", "origin", url],
        );
    }
    std::fs::write(work.join("src.txt"), "more of the card's work\n").unwrap();
    let branch = sh(&origin, &["rev-parse", "refs/heads/card/demo/card-1"]);
    let out = submit("OPEN");
    assert!(!out.status.success(), "{:?}", text(&out));
    assert_eq!(
        sh(&origin, &["rev-parse", "refs/heads/card/demo/card-1"]),
        branch,
        "origin's card branch moved before the refusal"
    );
    assert_eq!(
        sh(&second, &["for-each-ref", "refs/heads/"]),
        "",
        "the second repository took the card's branch"
    );
    assert!(text(&out).1.contains("2 push URLs"), "{:?}", text(&out));
    assert_eq!(api.requests().len(), seen);
}

/// Case table 7, In1 to In6, In9, Hd11 (K1, K3): everything a submit is given is read, and
/// every adopted file read, before anything is pushed or registered. R7-5: two adoptions
/// whose ids differ only in ASCII case are one name to the API, so the pair is refused here.
#[test]
fn everything_a_submit_is_given_is_read_before_anything_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, base) = direct_claimed(dir.path(), &[("src.txt", "work\n")]);
    let w = work.to_str().unwrap();
    let submit = |more: &[&str]| {
        let mut args = vec!["submit", "--worktree", w, "--launch", "launch-1"];
        args.extend_from_slice(more);
        cm(&api.url, &tokens, &args)
    };
    let good = "rule/r=rules/r.md";
    let plain: [&[&str]; 6] = [
        &["--summary", "s", "--adopt", good, "--usage", "1/2"],
        &[
            "--summary",
            "s",
            "--adopt",
            "rule/R=rules/r.md",
            "--adopt",
            good,
        ],
        &[
            "--summary",
            "s",
            "--adopt",
            good,
            "--adopt",
            "idea/s=rules/r.md",
        ],
        &[
            "--summary",
            "s",
            "--adopt",
            good,
            "--adopt",
            "rule/=rules/r.md",
        ],
        &["--summary", "s", "--adopt", "rule/a b=rules/r.md"],
        &[
            "--summary",
            "s",
            "--adopt",
            good,
            "--adopt",
            "rule/r=src.txt",
        ],
    ];
    for args in plain {
        let out = submit(args);
        assert!(!out.status.success(), "{args:?}: {:?}", text(&out));
        assert_eq!(origin_main(&work), base, "{args:?}: main moved");
    }
    assert_eq!(api.requests().len(), 1, "a request was sent");
    sh(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let pushed = sh(&work, &["rev-parse", "HEAD"]);
    let named: [&[&str]; 3] = [
        &["--commit", &pushed, "--adopt", good, "--usage", "x"],
        &[
            "--commit",
            &pushed,
            "--adopt",
            good,
            "--adopt",
            "rule/s=rules/nope.md",
        ],
        &["--commit", &base, "--adopt", good],
    ];
    for args in named {
        let out = submit(args);
        assert!(!out.status.success(), "{args:?}: {:?}", text(&out));
        assert_eq!(api.requests().len(), 1, "{args:?}: a request was sent");
    }
}

/// In11 (K2): a gate claim's `--commit --adopt` is refused before any registration.
#[test]
fn a_gate_claim_submits_nothing_even_with_a_named_commit() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src.txt", "a\n")]);
    let judged = sh(&work, &["rev-parse", "HEAD"]);
    let (api, out) = gate_claim(dir.path(), &judged, &work, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    let out = cm(
        &api.url,
        &dir.path().join("tokens"),
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--commit",
            &judged,
            "--adopt",
            "rule/r=src.txt",
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("not a work card's"),
        "{:?}",
        text(&out)
    );
    assert_eq!(api.requests().len(), 1);
}

/// A pull-request card claimed into a fresh worktree, with work left uncommitted, and a
/// `gh` stand-in that logs every call to `gh.log` and runs [`REST`] and `script`.
fn pull_claimed(
    dir: &std::path::Path,
    script: &str,
) -> (
    StandIn,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let work = repository(dir, &[(".gitignore", "/target/\n"), ("src.txt", "a\n")]);
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    std::fs::write(work.join("src.txt"), "the card's work\n").unwrap();
    let bin = dir.join("bin");
    let log = dir.join("gh.log");
    tool(
        &bin,
        "gh",
        &format!("echo \"$*\" >> '{}'\n{REST}{script}", log.display()),
    );
    (api, work, tokens, bin)
}

fn card_branches(dir: &std::path::Path) -> String {
    sh(
        &dir.join("origin.git"),
        &["for-each-ref", "refs/heads/card/"],
    )
}

fn submit_pull(
    api: &StandIn,
    tokens: &std::path::Path,
    work: &std::path::Path,
    bin: &std::path::Path,
    launch: &str,
    summary: &str,
) -> std::process::Output {
    cm_with_path(
        &api.url,
        tokens,
        bin,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            launch,
            "--summary",
            summary,
        ],
    )
}

/// Record the branch on the bare origin at edit time. The local HEAD is already at the
/// new commit before the push.
const RECORD_EDIT: &str = r#"
  pushed=$(git --git-dir="$(git remote get-url origin)" rev-parse "refs/heads/$(git branch --show-current)") || exit 1
  printf '%s\0' "$pushed" "$number" "$(cat "$0.edit")" >> "$0.edits"
  pull "$number" "$pushed" OPEN"#;

/// Pull request `number` was edited once, with `head` pushed, to `title` and `body`.
fn one_edit(bin: &std::path::Path, head: &str, number: &str, title: &str, body: &str) {
    let edits = std::fs::read_to_string(bin.join("gh.edits")).unwrap();
    let [pushed, edited, sent, ""] = edits.split('\0').collect::<Vec<_>>()[..] else {
        panic!("not one edit: {edits}");
    };
    assert_eq!((pushed, edited), (head, number));
    let sent: serde_json::Value = serde_json::from_str(sent).unwrap();
    assert_eq!(sent, json!({"title": title, "body": body}));
}

#[test]
fn a_resubmission_refreshes_the_pull_request_once_after_the_push() {
    let dir = tempfile::tempdir().unwrap();
    let url = "https://forge.example.invalid/o/r/pull/1";
    let script = format!(
        r#"h=$(git rev-parse HEAD)
case $call in
list) if [ -f "$0.head" ]; then echo "[$(pull 1 "$(cat "$0.head")" OPEN)]"; else echo '[]'; fi ;;
open) echo "$h" > "$0.head"; pull 1 "$h" OPEN ;;
read)
  title='"First"' body='"First"'
  if [ -f "$0.edits" ] && [ ! -f "$0.caught-up" ]; then
    h=$(cat "$0.head")
    touch "$0.caught-up"
  elif [ -f "$0.edits" ]; then
    title='"Second try"' body='"Second try\n\nTwo tests passed.\n"'
  fi
  pull "$number" "$h" OPEN ;;
edit) {RECORD_EDIT} ;;
*) exit 1 ;;
esac"#
    );
    let (api, work, tokens, bin) = pull_claimed(dir.path(), &script);
    let submit = |api: &StandIn, launch: &str, summary: &str| {
        let out = submit_pull(api, &tokens, &work, &bin, launch, summary);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(
            api.requests().last().unwrap().json()["revision"]["pull"],
            url
        );
    };
    let base = sh(&work, &["rev-parse", "HEAD"]);
    submit(&api, "launch-1", "First");
    assert!(!bin.join("gh.edits").exists());
    let first = sh(&work, &["rev-parse", "HEAD"]);
    let later = ("claim-2", "card-1", base.as_str(), "card/demo/card-1");
    let (next, out) = claimed_later(&work, &tokens, later, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    std::fs::write(work.join("src.txt"), "more work\n").unwrap();
    let summary = "Second try\n\nTwo tests passed.\n";
    submit(&next, "launch-2", summary);
    let head = sh(&work, &["rev-parse", "HEAD"]);
    assert_ne!(head, first);
    one_edit(&bin, &head, "1", "Second try", summary);
    // On retry the first view still shows the old commit and description.
    submit(&next, "launch-2", summary);
    assert!(bin.join("gh.caught-up").exists());
    one_edit(&bin, &head, "1", "Second try", summary);
}

#[test]
fn a_failed_pull_request_edit_is_printed_and_the_submission_is_registered() {
    for (title, body, failure, reason) in [
        (
            "Old",
            r#""New""#,
            "echo 'edit refused by forge' >&2; exit 1",
            "edit refused by forge",
        ),
        ("New", r#""Old""#, "exit 2", "exit status: 2"),
        ("New", "null", "exit 2", "exit status: 2"),
        ("Old", r#""Old""#, "kill -TERM $$", "signal: 15"),
        ("Old", r#""Old""#, "kill -KILL $$", "signal: 9"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://forge.example.invalid/o/r/pull/2";
        let script = format!(
            r#"title='"{title}"' body='{body}'
found=$(pull 2 "$(git rev-parse HEAD)" OPEN)
case $call in
list) echo "[$found]" ;;
read) echo "$found" ;;
edit) {failure} ;;
*) exit 1 ;;
esac"#
        );
        let (api, work, tokens, bin) = pull_claimed(dir.path(), &script);
        let out = submit_pull(&api, &tokens, &work, &bin, "launch-1", "New");
        assert!(out.status.success(), "{:?}", text(&out));
        let err = text(&out).1;
        assert!(
            err.contains("/pulls/2 --method PATCH: ") && err.contains(reason),
            "{err}"
        );
        let sent = api.requests();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].path.ends_with("/result"));
        assert_eq!(sent[1].json()["revision"]["pull"], url);
        assert_eq!(
            sent[1].json()["revision"]["head"],
            sh(&work, &["rev-parse", "HEAD"])
        );
    }
}

/// A branch's first pull request is opened by one REST call against the repository's default
/// branch, with its title and description on standard input alone.
#[test]
fn a_new_pull_request_is_opened_over_rest_against_the_default_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, bin) = pull_claimed(dir.path(), OPENS_ONE);
    let summary = "A \"quoted\" title\n\nTwo tests\npassed.\n";
    let out = submit_pull(&api, &tokens, &work, &bin, "launch-1", summary);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = std::fs::read(bin.join("gh.open")).unwrap();
    let sent: serde_json::Value = serde_json::from_slice(&sent).unwrap();
    assert_eq!(
        sent,
        json!({"title": "A \"quoted\" title", "body": summary,
            "head": "card/demo/card-1", "base": "trunk"})
    );
    let owner = dir.path().file_name().unwrap().to_str().unwrap();
    let at = format!("api repos/{owner}/origin");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("gh.log")).unwrap(),
        format!(
            "{at}/pulls --method GET --hostname localhost -f head={owner}:card/demo/card-1 -f state=all -f per_page=100\n\
             {at} --method GET --hostname localhost\n\
             {at}/pulls --method POST --hostname localhost --input -\n\
             {at}/pulls/1 --method GET --hostname localhost\n"
        )
    );
}

/// Every call goes to the host origin names, though `GH_HOST` names another: that one learns
/// neither the repository nor the pull request's text.
#[test]
fn every_rest_call_goes_to_origins_host_whatever_gh_host_says() {
    for (listed, last) in [("", "open"), (r#"$(pull 1 "$h" OPEN)"#, "edit")] {
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            r#"h=$(git rev-parse HEAD)
case $call in
list) echo "[{listed}]" ;;
open|read|edit) pull 1 "$h" OPEN ;;
*) exit 1 ;;
esac"#
        );
        let (api, work, tokens, bin) = pull_claimed(dir.path(), &script);
        // Reaches the `origin.git` beside the worktree under another host's name.
        tool(
            &bin,
            "ssh-here",
            "for asked; do :; done\nexec sh -c \"$asked\"",
        );
        let origin = dir.path().join("origin.git");
        let url = format!("git@ghe.example.invalid:{}", origin.display());
        sh(&work, &["remote", "set-url", "origin", &url]);
        let out = common::cm_command()
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", &tokens)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("GIT_SSH_COMMAND", bin.join("ssh-here"))
            .env("GIT_SSH_VARIANT", "ssh")
            .env("GH_HOST", "other.example.invalid")
            .args(["submit", "--worktree", work.to_str().unwrap()])
            .args(["--launch", "launch-1", "--summary", "s"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{last}: {:?}", text(&out));
        assert!(bin.join(format!("gh.{last}")).exists(), "{last}");
        let calls = std::fs::read_to_string(dir.path().join("gh.log")).unwrap();
        for call in calls.lines() {
            assert!(
                call.contains(" --hostname ghe.example.invalid"),
                "{last}: {call}"
            );
        }
    }
}

/// An answer that is not UTF-8 is one that does not read, never a description with its bytes
/// replaced.
#[test]
fn a_pull_request_that_is_not_utf_8_stops_the_submit_before_the_push() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"[ $call = list ] || exit 1
body=$(printf '"\377"'); echo "[$(pull 1 "$(git rev-parse HEAD)" OPEN)]""#;
    let (api, work, tokens, bin) = pull_claimed(dir.path(), script);
    let out = submit_pull(&api, &tokens, &work, &bin, "launch-1", "s");
    assert!(!out.status.success(), "{:?}", text(&out));
    let said = text(&out).1;
    assert!(said.contains("its answer does not read"), "{said}");
    assert_eq!(card_branches(dir.path()), "", "nothing was pushed");
}

/// Of a branch's pull requests the submit takes the open one, though a merged one is newer. A
/// merged one is no person's close, and one whose fork was deleted is from another repository:
/// neither stops the submit from opening the card's own.
#[test]
fn only_an_open_pull_request_from_this_repository_is_the_cards() {
    for (listed, taken) in [
        (r#"$(pull 3 "$h" MERGED),$(pull 2 "$h" OPEN)"#, 2),
        (r#"$(pull 3 "$h" MERGED)"#, 1),
        (r#"$(from=null; pull 3 "$h" CLOSED)"#, 1),
        (r#"$(from=null; pull 3 "$h" OPEN)"#, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            r#"h=$(git rev-parse HEAD) title='"s"' body='"s"'
case $call in
list) echo "[{listed}]" ;;
open) pull 1 "$h" OPEN ;;
read) pull "$number" "$h" OPEN ;;
*) exit 1 ;;
esac"#
        );
        let (api, work, tokens, bin) = pull_claimed(dir.path(), &script);
        let out = submit_pull(&api, &tokens, &work, &bin, "launch-1", "s");
        assert!(out.status.success(), "{listed}: {:?}", text(&out));
        assert_eq!(
            api.requests().last().unwrap().json()["revision"]["pull"],
            format!("https://forge.example.invalid/o/r/pull/{taken}"),
            "{listed}"
        );
        assert_eq!(bin.join("gh.open").exists(), taken == 1, "{listed}");
    }
}

/// `gh api` prints only `Validation Failed` for a 422. cm adds what the answer says was invalid.
#[test]
fn a_refused_pull_request_says_what_was_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"[ $call != list ] || { echo '[]'; exit 0; }
echo '{"message":"Validation Failed","errors":[{"message":"No commits between trunk and x"}],"status":"422"}'
echo 'gh: Validation Failed (HTTP 422)' >&2
exit 1"#;
    let (api, work, tokens, bin) = pull_claimed(dir.path(), script);
    let out = submit_pull(&api, &tokens, &work, &bin, "launch-1", "s");
    assert!(!out.status.success(), "{:?}", text(&out));
    let said = text(&out).1;
    assert!(
        said.contains("/pulls --method POST: gh: Validation Failed (HTTP 422): ")
            && said.contains("No commits between trunk and x"),
        "{said}"
    );
    assert_eq!(api.requests().len(), 1, "only the claim reached the API");
}

/// In2, Fg6, Fg11 (K1, K5): a pull-request card's submit reads `--usage`, asks the forge's
/// list, fetches main and takes the patch id, all before the card's branch is pushed.
#[test]
fn a_pull_request_card_pushes_nothing_before_the_list_and_the_patch_id() {
    for (what, gh_script, git_fails) in [
        ("--usage x", "exit 1", false),
        (
            "/origin/pulls --method GET: HTTP 401",
            "echo 'HTTP 401: Bad credentials' >&2; exit 1",
            false,
        ),
        ("the connection went away", "echo '[]'", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (api, work, tokens, bin) = pull_claimed(dir.path(), gh_script);
        if git_fails {
            let real = std::process::Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap();
            let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
            tool(
                &bin,
                "git",
                &format!(
                    "case \" $* \" in *\" fetch \"*\"refs/heads/main\"*) echo 'fatal: the connection went away' >&2; exit 128 ;; esac\nexec '{real}' \"$@\""
                ),
            );
        }
        let mut args = vec![
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ];
        if what.contains("usage") {
            args.extend(["--usage", "x"]);
        }
        let out = cm_with_path(&api.url, &tokens, &bin, &args);
        assert!(!out.status.success(), "{what}: {:?}", text(&out));
        assert!(text(&out).1.contains(what), "{what}: {:?}", text(&out));
        assert_eq!(
            card_branches(dir.path()),
            "",
            "{what}: the branch was pushed"
        );
        assert_eq!(api.requests().len(), 1, "{what}");
        if what.contains("usage") {
            assert!(!dir.path().join("gh.log").exists(), "{what}: gh was asked");
        }
    }
}

/// Sx1 to Sx6 (K4): a token in origin's push URL is in nothing cm prints and in no argument
/// it gives `gh`, and neither is the summary.
#[test]
fn a_token_in_the_push_url_is_never_printed_or_passed_on() {
    let token_text = "MADEUPTOKEN";
    let refuse = format!(
        "case \"$*\" in *{token_text}*) echo 'a secret in my arguments' >&2; exit 3 ;; esac"
    );
    let states = [
        (
            "/origin/pulls --method GET: HTTP 401",
            "list) echo 'HTTP 401: Bad credentials' >&2; exit 1 ;;",
        ),
        (
            "/origin/pulls --method POST: HTTP 422",
            "list) echo '[]' ;;\nopen) echo 'HTTP 422' >&2; exit 1 ;;",
        ),
        (
            "from another repository than file://localhost/",
            "list) echo '[]' ;;\nopen|read) from=null; pull 1 \"$(git rev-parse HEAD)\" OPEN ;;",
        ),
        ("2 push URLs", "*) exit 1 ;;"),
        ("no gh at all", ""),
    ];
    for (what, cases) in states {
        let dir = tempfile::tempdir().unwrap();
        let script = format!("{refuse}\ncase $call in\n{cases}\n*) exit 1 ;;\nesac");
        let (api, work, tokens, bin) = pull_claimed(dir.path(), &script);
        let origin = dir.path().join("origin.git");
        let url = format!("file://someuser:{token_text}@localhost{}", origin.display());
        sh(&work, &["remote", "set-url", "origin", &url]);
        if what == "2 push URLs" {
            for push in [
                url.as_str(),
                &format!("file://other:{token_text}@localhost/x.git"),
            ] {
                sh(
                    &work,
                    &["remote", "set-url", "--add", "--push", "origin", push],
                );
            }
        }
        let path = match what {
            "no gh at all" => {
                let only = dir.path().join("only-git");
                std::fs::create_dir_all(&only).unwrap();
                let real = std::process::Command::new("sh")
                    .args(["-c", "command -v git"])
                    .output()
                    .unwrap();
                let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
                std::os::unix::fs::symlink(real, only.join("git")).unwrap();
                only.into_os_string()
            }
            _ => format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()).into(),
        };
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_cm"))
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", &tokens)
            .env("PATH", &path)
            .args([
                "submit",
                "--worktree",
                work.to_str().unwrap(),
                "--launch",
                "launch-1",
                "--summary",
                "s\n\nthe whole summary body",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{what}: {:?}", text(&out));
        let (stdout, stderr) = text(&out);
        for said in [&stdout, &stderr] {
            assert!(!said.contains(token_text), "{what}: printed the token");
            assert!(
                !said.contains("summary body"),
                "{what}: printed the summary"
            );
            assert!(
                !said.contains("a secret in my arguments"),
                "{what}: gh was given the token"
            );
        }
        let want = match what {
            "no gh at all" => "/origin/pulls --method GET: ",
            what => what,
        };
        assert!(stderr.contains(want), "{what}: {stderr}");
    }
}

/// R7-1: a pull-request card's branch goes to the one push URL read before the list,
/// though a second push URL is added to origin while the list is asked, and that URL's
/// credentials are in no argument cm gives Git.
#[test]
fn a_pull_request_card_pushes_only_to_the_url_it_read_before_the_list() {
    let token_text = "MADEUPTOKEN";
    let real = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.git");
    let second = dir.path().join("second.git");
    let url = format!("file://someuser:{token_text}@localhost{}", origin.display());
    let other = format!("file://other:{token_text}@localhost{}", second.display());
    let script = format!(
        r#"if [ $call = list ]; then
  '{real}' config --add remote.origin.pushurl '{url}'
  '{real}' config --add remote.origin.pushurl '{other}'
fi
{OPENS_ONE}"#
    );
    let (api, work, tokens, bin) = pull_claimed(dir.path(), &script);
    sh(
        dir.path(),
        &["init", "-q", "--bare", second.to_str().unwrap()],
    );
    sh(&work, &["remote", "set-url", "origin", &url]);
    tool(
        &bin,
        "git",
        &format!(
            "case \"$*\" in *{token_text}*) echo 'a secret in my arguments' >&2; exit 3 ;; esac\nexec '{real}' \"$@\""
        ),
    );
    let out = cm_with_path(
        &api.url,
        &tokens,
        &bin,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        sh(&origin, &["rev-parse", "refs/heads/card/demo/card-1"]),
        sh(&work, &["rev-parse", "HEAD"]),
        "origin did not take the card's branch"
    );
    assert_eq!(
        sh(&second, &["for-each-ref", "refs/heads/"]),
        "",
        "the URL added during the list took the card's branch"
    );
    let (stdout, stderr) = text(&out);
    assert!(!stdout.contains(token_text) && !stderr.contains(token_text));
}

/// R8-1, R8-2 and R8-3: a pull-request card's branch is pushed as `origin`, so origin's
/// `pre-push` hook sees the name `origin` and origin's `receivepack` runs, and to exactly the
/// URL read before the list, though a second `insteadOf` rule would rewrite that URL again.
#[test]
fn a_pull_request_card_pushes_as_origin_to_the_url_it_read() {
    let mut failed = vec![];
    for what in ["hook", "receivepack", "chain"] {
        let dir = tempfile::tempdir().unwrap();
        let (api, work, tokens, bin) = pull_claimed(dir.path(), OPENS_ONE);
        let origin = dir.path().join("origin.git");
        let third = dir.path().join("third.git");
        let ran = dir.path().join("receivepack.ran");
        match what {
            "hook" => {
                let hooks = dir.path().join("hooks");
                tool(&hooks, "pre-push", "[ \"$1\" = origin ] || exit 1");
                sh(
                    &work,
                    &["config", "core.hooksPath", hooks.to_str().unwrap()],
                );
            }
            "receivepack" => {
                tool(
                    &bin,
                    "recorded-receive-pack",
                    &format!("touch '{}'\nexec git-receive-pack \"$@\"", ran.display()),
                );
                let pack = bin.join("recorded-receive-pack");
                sh(
                    &work,
                    &[
                        "config",
                        "remote.origin.receivepack",
                        pack.to_str().unwrap(),
                    ],
                );
            }
            _ => {
                sh(
                    dir.path(),
                    &["init", "-q", "--bare", third.to_str().unwrap()],
                );
                let at = |repo: &std::path::Path| format!("file://localhost{}", repo.display());
                sh(&work, &["remote", "set-url", "origin", "short:"]);
                // The rule on the placeholder's fixed prefix comes first: Git keeps the first
                // of two equally long matches, so only a longer match, the whole random
                // placeholder, beats it.
                for (to, from) in [
                    (at(&third), "cm-push-".to_owned()),
                    (at(&origin), "short:".to_owned()),
                    (at(&third), at(&origin)),
                ] {
                    sh(
                        &work,
                        &["config", "--add", &format!("url.{to}.insteadOf"), &from],
                    );
                }
            }
        }
        let out = cm_with_path(
            &api.url,
            &tokens,
            &bin,
            &[
                "submit",
                "--worktree",
                work.to_str().unwrap(),
                "--launch",
                "launch-1",
                "--summary",
                "s",
            ],
        );
        let held = match what {
            _ if !out.status.success() => Err(format!("refused: {:?}", text(&out))),
            "receivepack" if !ran.exists() => Err("origin's receivepack did not run".to_owned()),
            "chain" if !sh(&third, &["for-each-ref", "refs/heads/"]).is_empty() => {
                Err("a second insteadOf rewrite sent the branch to a third repository".to_owned())
            }
            _ if !git_holds(&origin, "refs/heads/card/demo/card-1") => {
                Err("origin did not take the card's branch".to_owned())
            }
            _ => Ok(()),
        };
        if let Err(why) = held {
            failed.push(format!("{what}: {why}"));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Whether the bare repository `repo` holds `name`.
fn git_holds(repo: &std::path::Path, name: &str) -> bool {
    std::process::Command::new("git")
        .current_dir(repo)
        .args(["rev-parse", "--verify", "--quiet", name])
        .output()
        .unwrap()
        .status
        .success()
}

/// R8-2: a pull-request card's branch is pushed through origin's `remote.origin.proxy`. The
/// proxy is a listener in the test that answers 502, so the push fails, after the proxy has
/// been asked for origin's push URL. Origin is fetched from its local URL, without the proxy.
#[test]
fn a_pull_request_card_pushes_through_origins_proxy() {
    use std::io::{BufRead, Write};
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, bin) = pull_claimed(dir.path(), OPENS_ONE);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&stream)
            .read_line(&mut line)
            .unwrap();
        let _ = (&stream).write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        line
    });
    sh(
        &work,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "http://origin.example.invalid/o/r.git",
        ],
    );
    sh(
        &work,
        &[
            "config",
            "remote.origin.proxy",
            &format!("http://127.0.0.1:{port}"),
        ],
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_cm"));
    for proxy in [
        "http_proxy",
        "https_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
        "no_proxy",
        "NO_PROXY",
    ] {
        command.env_remove(proxy);
    }
    let out = command
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("PATH", path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    // Unblocks the listener when Git never came to it.
    let _ = std::net::TcpStream::connect(("127.0.0.1", port));
    let line = asked.join().unwrap();
    assert!(
        line.contains("origin.example.invalid/o/r.git/info/refs?service=git-receive-pack"),
        "the push did not go through origin's proxy: {line:?}"
    );
}

/// R9-1: a `git -c remote.origin.pushurl=` above cm (a Git alias that runs it), which Git
/// passes on in `GIT_CONFIG_PARAMETERS`, does not clear the push's placeholder: the branch
/// goes to the URL read before the list, though origin's URL changes while it is asked.
#[test]
fn a_pull_request_card_pushes_to_the_url_it_read_under_an_inherited_reset() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.git");
    let second = dir.path().join("second.git");
    let script = format!(
        "[ $call != list ] || git config remote.origin.url '{}'\n{OPENS_ONE}",
        second.display()
    );
    let (api, work, tokens, bin) = pull_claimed(dir.path(), &script);
    sh(
        dir.path(),
        &["init", "-q", "--bare", second.to_str().unwrap()],
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("PATH", path)
        .env("GIT_CONFIG_PARAMETERS", "'remote.origin.pushurl='")
        .args([
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        sh(&second, &["for-each-ref", "refs/heads/"]),
        "",
        "the URL set during the list took the card's branch"
    );
    assert!(
        git_holds(&origin, "refs/heads/card/demo/card-1"),
        "origin did not take the card's branch"
    );
}

/// R9-2: on Git older than 2.46, whose empty `pushurl` does not clear the list, a
/// pull-request card's submit is refused, naming the Git it needs, before it commits, asks
/// the forge or pushes.
#[test]
fn a_pull_request_card_is_refused_on_git_older_than_2_46() {
    let real = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, bin) = pull_claimed(dir.path(), OPENS_ONE);
    let before = sh(&work, &["rev-parse", "HEAD"]);
    tool(
        &bin,
        "git",
        &format!(
            "for last; do :; done\n[ \"$last\" = --version ] && {{ echo 'git version 2.45.2'; exit 0; }}\nexec '{real}' \"$@\""
        ),
    );
    let out = cm_with_path(
        &api.url,
        &tokens,
        &bin,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("needs Git 2.46"), "{:?}", text(&out));
    assert_eq!(card_branches(dir.path()), "", "the branch was pushed");
    assert!(!dir.path().join("gh.log").exists(), "gh was asked");
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), before, "it committed");
    assert_eq!(api.requests().len(), 1);
}

/// Ds3 and Ds4 (K4): a direct card pushes only to origin's one push URL, which must be the
/// URL main is read back from.
#[test]
fn a_direct_card_pushes_only_where_main_is_read_back() {
    for split in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (api, work, tokens, base) = direct_claimed(dir.path(), &[("src.txt", "work\n")]);
        let origin = dir.path().join("origin.git");
        let second = dir.path().join("second.git");
        sh(
            dir.path(),
            &[
                "clone",
                "-q",
                "--bare",
                origin.to_str().unwrap(),
                second.to_str().unwrap(),
            ],
        );
        match split {
            false => {
                for url in [&origin, &second] {
                    let url = url.to_str().unwrap();
                    sh(
                        &work,
                        &["remote", "set-url", "--add", "--push", "origin", url],
                    );
                }
            }
            true => {
                let url = second.to_str().unwrap();
                sh(&work, &["remote", "set-url", "--push", "origin", url]);
            }
        }
        let out = cm(
            &api.url,
            &tokens,
            &[
                "submit",
                "--worktree",
                work.to_str().unwrap(),
                "--launch",
                "launch-1",
                "--summary",
                "s",
            ],
        );
        assert!(!out.status.success(), "split {split}: {:?}", text(&out));
        assert_eq!(
            origin_main(&work),
            base,
            "split {split}: origin's main moved"
        );
        assert_eq!(
            sh(&second, &["rev-parse", "refs/heads/main"]),
            base,
            "split {split}: the second repository's main moved"
        );
        assert_eq!(api.requests().len(), 1);
    }
}

/// Ck15, Ck16, Sc2 (case table 7, K8): launch A's submit waits in a fetch or a push while
/// launch B claims the same folder. When A goes on it touches nothing there: B's claim file
/// and B's `HEAD` stay B's.
#[test]
fn an_earlier_submit_leaves_a_later_claim_on_the_folder_alone() {
    let wait = r#"touch "$mark/held"; while [ ! -e "$mark/go" ]; do sleep 0.05; done"#;
    for (what, script) in [
        (
            "a fetch",
            format!(r#"case " $* " in *" fetch "*) [ -e "$mark/held" ] || {{ {wait}; }} ;; esac"#),
        ),
        (
            "a push that lands",
            format!(r#"case " $* " in *" push "*) {wait} ;; esac"#),
        ),
        (
            "a push that fails",
            format!(
                r#"case " $* " in *" push "*) {wait}; echo '! [rejected] (stale info)' >&2; exit 1 ;; esac"#
            ),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (api, work, tokens, base) = direct_claimed(dir.path(), &[("src.txt", "work\n")]);
        let mut reply = work_reply(&base, "card/demo/card-1");
        reply["claim"] = json!("claim-2");
        let later = work_api_replying(reply, None);
        let w = work.to_str().unwrap();
        let mark = dir.path().join("marks");
        std::fs::create_dir_all(&mark).unwrap();
        let real = std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
        let bin = dir.path().join("bin");
        tool(
            &bin,
            "git",
            &format!("mark='{}'\n{script}\nexec '{real}' \"$@\"", mark.display()),
        );
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let mut a = std::process::Command::new(env!("CARGO_BIN_EXE_cm"))
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", &tokens)
            .env("PATH", path)
            .args([
                "submit",
                "--worktree",
                w,
                "--launch",
                "launch-1",
                "--summary",
                "s",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !mark.join("held").exists() {
            if std::time::Instant::now() > deadline || a.try_wait().unwrap().is_some() {
                let _ = a.kill();
                panic!("{what}: launch A never waited");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let b = cm(
            &later.url,
            &tokens,
            &[
                "--epoch",
                "demo",
                "claim",
                "--lane",
                "lane-a",
                "--launch",
                "launch-2",
                "--card",
                "card-1",
                "--worktree",
                w,
                "--direct",
            ],
        );
        assert!(b.status.success(), "{what}: {:?}", text(&b));
        if what == "a fetch" {
            std::fs::write(work.join("b.txt"), "B's worker, not done\n").unwrap();
            sh(&work, &["add", "--all"]);
            sh(&work, &["commit", "-q", "-m", "B's unfinished work"]);
        }
        let b_head = sh(&work, &["rev-parse", "HEAD"]);
        let main = origin_main(&work);
        std::fs::write(mark.join("go"), "").unwrap();
        a.wait().unwrap();
        assert_eq!(
            sh(&work, &["rev-parse", "HEAD"]),
            b_head,
            "{what}: B's HEAD moved"
        );
        if what == "a fetch" {
            assert_eq!(origin_main(&work), main, "{what}: B's work was pushed");
        }
        let note = cm(
            &later.url,
            &tokens,
            &[
                "note",
                "--worktree",
                w,
                "--launch",
                "launch-2",
                "--note",
                "still mine",
            ],
        );
        assert!(note.status.success(), "{what}: {:?}", text(&note));
    }
}

/// Mv8, Mv9 (K9): an adopted file is read at the commit about to be pushed, so one main
/// renamed or removed since the claim is refused before the push. `HEAD` is left rebased.
#[test]
fn an_adopted_file_main_renamed_or_removed_is_refused_before_the_push() {
    for renamed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let files: &[(&str, &str)] = match renamed {
            true => &[("rules/r.md", "a rule\nedited by the card\n")],
            false => &[("src.txt", "work\n")],
        };
        let (api, work, tokens, _) = direct_claimed(dir.path(), files);
        let card = sh(&work, &["rev-parse", "HEAD"]);
        let origin = dir.path().join("origin.git");
        sh(
            dir.path(),
            &["clone", "-q", origin.to_str().unwrap(), "other"],
        );
        let other = dir.path().join("other");
        sh(&other, &["config", "user.email", "o@example.invalid"]);
        sh(&other, &["config", "user.name", "o"]);
        match renamed {
            true => sh(&other, &["mv", "rules/r.md", "rules/renamed.md"]),
            false => sh(&other, &["rm", "-q", "rules/r.md"]),
        };
        sh(&other, &["commit", "-q", "-m", "main moves the rule"]);
        sh(&other, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        let moved = origin_main(&work);
        let out = cm(
            &api.url,
            &tokens,
            &[
                "submit",
                "--worktree",
                work.to_str().unwrap(),
                "--launch",
                "launch-1",
                "--summary",
                "s",
                "--adopt",
                "rule/r=rules/r.md",
            ],
        );
        assert!(!out.status.success(), "renamed {renamed}: {:?}", text(&out));
        assert_eq!(origin_main(&work), moved, "renamed {renamed}: main moved");
        assert!(
            text(&out).1.contains("renamed or removed"),
            "renamed {renamed}: {:?}",
            text(&out)
        );
        assert_ne!(sh(&work, &["rev-parse", "HEAD"]), card);
        assert_eq!(
            sh(&work, &["rev-parse", "HEAD^"]),
            moved,
            "HEAD stays rebased"
        );
        assert_eq!(api.requests().len(), 1);
    }
}

/// A work card is checked out on the branch its claim's target names, not one cm derives.
#[test]
fn a_pull_request_card_is_worked_on_the_branch_its_target_names() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src.txt", "a\n")]);
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api_answering(&base, "feature/adopted", None);
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&work, &["branch", "--show-current"]), "feature/adopted");
}

/// Ruling 165: the help says plainly that cm wraps Git for a card and that Git by hand is
/// for what cm stops on. `submit`'s says when it prints the command that finishes as item
/// 76's default built it, and that it names none after a final refusal (round 24's note 2).
#[test]
fn the_help_says_cm_wraps_git_for_a_card() {
    let dir = tempfile::tempdir().unwrap();
    for args in [&["--help"][..], &["submit", "--help"][..]] {
        let (said, _) = text(&cm("http://127.0.0.1:9", dir.path(), args));
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(said.contains("cm wraps Git for"), "{args:?}: {said}");
        assert!(
            said.contains("rather than committing, rebasing and pushing by hand"),
            "{args:?}: {said}"
        );
        assert!(
            said.contains("Git by hand only for what cm stops on"),
            "{args:?}: {said}"
        );
        if args[0] == "submit" {
            for line in [
                "after it the API gives no answer, refuses the token or asks for a newer cm",
                "After a direct push: when cm cannot tell whether it landed",
                "Any other refusal after the push is final",
                "names no command",
            ] {
                assert!(said.contains(line), "{line}: {said}");
            }
        }
    }
}

/// The exact command that finishes a direct submit of `commit` adopting `rules/r.md`.
fn finishing(work: &std::path::Path, commit: &str) -> String {
    format!(
        "cm submit --worktree {} --launch launch-1 --commit {commit} --adopt rule/r=rules/r.md",
        work.display()
    )
}

/// Ruling 160: every uncertain outcome of a direct submit stops, leaves `HEAD` where it is,
/// and prints as its last line the one command that finishes: a push Git failed without a
/// rejection, a push whose reply was lost, and an API refusal after the push that the same
/// call sent again may not get (case table 23, P3): a token refusal, and an upgrade refusal
/// (R7-6), whose own `cm upgrade` line stays whole. A final refusal is the next row's.
#[test]
fn every_uncertain_outcome_of_a_direct_submit_prints_the_one_command_and_leaves_head() {
    let upgrade = json!({"code": "upgrade_required", "sentence": "this cm is too old",
        "min_client": "0.20.3"})
    .to_string();
    for what in ["push failed", "reply lost", "token after", "upgrade after"] {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(
            dir.path(),
            &[
                DIRECT_GRANT,
                (".gitignore", "/target/\n"),
                ("rules/r.md", "a rule\n"),
            ],
        );
        let base = sh(&work, &["rev-parse", "HEAD"]);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "work", Some("lane-a"));
        let refused = match what {
            "token after" => Some((401, problem("token_expired", "the token has expired"))),
            "upgrade after" => Some((426, upgrade.clone())),
            _ => None,
        };
        let api = work_api_answering(&base, "card/demo/card-1", refused);
        let out = claim_work(&api, &tokens, &work, &["--direct"]);
        assert!(out.status.success(), "{what}: {:?}", text(&out));
        std::fs::write(work.join("rules/r.md"), "a rule, edited\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "the card's work"]);
        let mark = dir.path().join("marks");
        std::fs::create_dir_all(&mark).unwrap();
        let real = std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
        let script = match what {
            "push failed" => {
                r#"case " $* " in *" push "*) [ -e "$mark/once" ] || { touch "$mark/once"; echo 'error: failed to push some refs' >&2; exit 1; } ;; esac"#
            }
            "reply lost" => {
                r#"case " $* " in *" push "*) [ -e "$mark/once" ] || { touch "$mark/once"; "$real" "$@" >/dev/null 2>&1; echo 'fatal: the remote end hung up unexpectedly' >&2; exit 128; } ;; esac"#
            }
            _ => "",
        };
        let bin = dir.path().join("bin");
        tool(
            &bin,
            "git",
            &format!(
                "real='{real}'\nmark='{}'\n{script}\nexec \"$real\" \"$@\"",
                mark.display()
            ),
        );
        let before = origin_main(&work);
        let out = cm_with_path(
            &api.url,
            &tokens,
            &bin,
            &[
                "submit",
                "--worktree",
                work.to_str().unwrap(),
                "--launch",
                "launch-1",
                "--summary",
                "s",
                "--adopt",
                "rule/r=rules/r.md",
            ],
        );
        assert!(!out.status.success(), "{what}: {:?}", text(&out));
        let head = sh(&work, &["rev-parse", "HEAD"]);
        let (_, err) = text(&out);
        let lines: Vec<&str> = err.trim_end().lines().collect();
        assert_eq!(
            lines.last().copied(),
            Some(finishing(&work, &head).as_str()),
            "{what}: {err}"
        );
        assert_eq!(
            lines.iter().filter(|l| l.starts_with("cm submit ")).count(),
            1,
            "{what}: {err}"
        );
        assert_eq!(
            sh(&work, &["rev-parse", "HEAD^"]),
            before,
            "{what}: HEAD moved back"
        );
        match what {
            "push failed" => assert_eq!(origin_main(&work), before, "{what}"),
            _ => assert_eq!(origin_main(&work), head, "{what}"),
        }
        if what == "upgrade after" {
            assert!(lines.contains(&"cm upgrade 0.20.3"), "{what}: {err}");
        }
    }
}

/// Ruling 160: a push Git rejects because main moved is the one failure cm tries again, on
/// main's new tip.
#[test]
fn a_direct_push_git_rejects_because_main_moved_is_tried_again_on_the_new_tip() {
    direct_push_after_main_moves(false);
}

#[test]
fn a_direct_push_retry_checks_the_grant_at_the_new_tip() {
    direct_push_after_main_moves(true);
}

fn direct_push_after_main_moves(revoke: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, _) = direct_claimed(dir.path(), &[("src.txt", "work\n")]);
    let origin = dir.path().join("origin.git");
    sh(
        dir.path(),
        &["clone", "-q", origin.to_str().unwrap(), "other"],
    );
    let other = dir.path().join("other");
    sh(&other, &["config", "user.email", "o@example.invalid"]);
    sh(&other, &["config", "user.name", "o"]);
    commit(
        &other,
        &[("first.txt", "1\n")],
        "main moves before the submit",
    );
    sh(&other, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    std::fs::write(other.join("second.txt"), "2\n").unwrap();
    if revoke {
        sh(&other, &["rm", "-q", DIRECT_GRANT.0]);
    }
    sh(&other, &["add", "--all"]);
    sh(
        &other,
        &["commit", "-q", "-m", "main moves during the submit"],
    );
    let moved = sh(&other, &["rev-parse", "HEAD"]);
    let hooks = work.join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let mark = dir.path().join("moved");
    executable(
        &hooks.join("pre-rebase"),
        &format!(
            "#!/bin/sh\n[ -e '{m}' ] && exit 0\ntouch '{m}'\ngit -C '{o}' push -q origin HEAD:refs/heads/main\n",
            m = mark.display(),
            o = other.display()
        ),
    );
    let out = cm(
        &api.url,
        &tokens,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ],
    );
    assert!(mark.exists(), "main never moved during the submit");
    let main = origin_main(&work);
    if revoke {
        assert!(!out.status.success(), "{:?}", text(&out));
        let (_, err) = text(&out);
        assert!(
            err.contains("o/r") && err.contains("no file .cm-direct.toml"),
            "{err}"
        );
        assert_eq!(main, moved);
        return;
    }
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&origin, &["rev-parse", &format!("{main}^")]), moved);
    assert_eq!(sh(&origin, &["show", &format!("{main}:src.txt")]), "work");
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), main);
}

/// R7-3 (K8 after every read of `HEAD`): launch B claims the folder and commits while
/// launch A's submit rebases. A reads `HEAD` again after the rebase, finds the folder B's,
/// and pushes nothing.
#[test]
fn a_claim_taken_during_the_rebase_is_not_pushed_as_this_card() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, _) = direct_claimed(dir.path(), &[("src.txt", "work\n")]);
    let origin = dir.path().join("origin.git");
    sh(
        dir.path(),
        &["clone", "-q", origin.to_str().unwrap(), "other"],
    );
    let other = dir.path().join("other");
    sh(&other, &["config", "user.email", "o@example.invalid"]);
    sh(&other, &["config", "user.name", "o"]);
    commit(
        &other,
        &[("first.txt", "1\n")],
        "main moves before the submit",
    );
    sh(&other, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let moved = origin_main(&work);
    let hooks = work.join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    executable(
        &hooks.join("post-rewrite"),
        "#!/bin/sh\nsed 's/\"launch-1\"/\"launch-2\"/' .cm/claim.json > .cm/b.json && mv .cm/b.json .cm/claim.json\necho 'B, not done' > b.txt\ngit add b.txt && git commit -q -m \"B's unfinished work\"\n",
    );
    let out = cm(
        &api.url,
        &tokens,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        sh(&work, &["log", "-1", "--format=%s"]).starts_with("B's"),
        "B never committed"
    );
    assert_eq!(
        origin_main(&work),
        moved,
        "B's work was pushed as the card's"
    );
    assert_eq!(api.requests().len(), 1, "only the claim reached the API");
}

/// When main already holds every change of the card's, rebased, cm pushes nothing and names
/// main's tip in the one command that would report it, rather than reporting it itself.
#[test]
fn a_card_whose_every_change_main_holds_is_refused_naming_main() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, _) = direct_claimed(dir.path(), &[("src.txt", "same\n")]);
    let origin = dir.path().join("origin.git");
    sh(
        dir.path(),
        &["clone", "-q", origin.to_str().unwrap(), "other"],
    );
    let other = dir.path().join("other");
    sh(&other, &["config", "user.email", "o@example.invalid"]);
    sh(&other, &["config", "user.name", "o"]);
    let tip = commit(
        &other,
        &[("src.txt", "same\n")],
        "the same change, elsewhere",
    );
    let out = cm(
        &api.url,
        &tokens,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let (_, err) = text(&out);
    let want = format!(
        "cm submit --worktree {} --launch launch-1 --commit {tip}",
        work.display()
    );
    assert_eq!(err.trim_end().lines().last(), Some(want.as_str()), "{err}");
    assert_eq!(origin_main(&work), tip);
    assert_eq!(api.requests().len(), 1, "only the claim reached the API");
}

/// `files` committed at `HEAD` in `work` and not pushed: a worker's own commit.
fn local(work: &std::path::Path, files: &[(&str, &str)], message: &str) -> String {
    for (path, text) in files {
        std::fs::write(work.join(path), text).unwrap();
    }
    sh(work, &["commit", "-q", "-am", message]);
    sh(work, &["rev-parse", "HEAD"])
}

/// Case table 13, Bs1 and Bs3, and ruling 181: a new branch starts at the commit of the
/// claim's `target.base`, whether the card's preflight read it or a client gave it, and not
/// at main's tip, also when the answer is a repeated one whose first the folder never laid
/// out. Main's tip keeps its own name: a named commit that main held when the claim was made
/// is still refused, though it is beyond the target's base.
#[test]
fn a_new_branch_starts_at_the_target_base_and_main_tip_stays_the_floor() {
    for (repeated, from) in [(false, "preflight"), (true, "preflight"), (false, "client")] {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), &[("src.txt", "a\n")]);
        let read = sh(&work, &["rev-parse", "HEAD"]);
        let moved = commit(&work, &[("src.txt", "b\n")], "main moves on");
        sh(&work, &["checkout", "-q", "--detach", &read]);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "work", Some("lane-a"));
        let mut reply = work_reply(&read, "card/demo/card-1");
        reply["repeated"] = json!(repeated);
        reply["target"]["base"]["from"] = json!(from);
        let api = work_api_replying(reply, None);
        let out = claim_work(&api, &tokens, &work, &[]);
        assert!(out.status.success(), "{repeated} {from}: {:?}", text(&out));
        assert_eq!(sh(&work, &["branch", "--show-current"]), "card/demo/card-1");
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), read, "{repeated}");
        let out = cm(
            &api.url,
            &tokens,
            &[
                "submit",
                "--worktree",
                work.to_str().unwrap(),
                "--launch",
                "launch-1",
                "--commit",
                &moved,
            ],
        );
        assert!(!out.status.success(), "{repeated}: {:?}", text(&out));
        assert!(
            text(&out).1.contains("is not beyond main's"),
            "{:?}",
            text(&out)
        );
        assert_eq!(api.requests().len(), 1, "only the claim reached the API");
    }
}

/// Case table 13, Ls4, and R18-1: an answer for the claim the folder already holds moves
/// nothing in Git and removes no result, so a worker's commits and its result stay where they
/// are. Repeated, or not: the first of two runs of one launch may answer last.
#[test]
fn an_answer_for_the_claim_the_folder_holds_moves_nothing() {
    for repeated in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(
            dir.path(),
            &[
                DIRECT_GRANT,
                (".gitignore", "/target/\n"),
                ("rules/r.md", "a rule\n"),
            ],
        );
        let base = sh(&work, &["rev-parse", "HEAD"]);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "work", Some("lane-a"));
        let api = work_api(&base);
        let out = claim_work(&api, &tokens, &work, &["--direct"]);
        assert!(out.status.success(), "{:?}", text(&out));
        let worked = local(
            &work,
            &[("rules/r.md", "a rule, edited\n")],
            "the card's work",
        );
        std::fs::write(work.join(".cm/result.json"), r#"{"summary": "done"}"#).unwrap();
        let mut reply = work_reply(&base, "card/demo/card-1");
        reply["repeated"] = json!(repeated);
        let again = work_api_replying(reply, None);
        let out = claim_work(&again, &tokens, &work, &["--direct"]);
        assert!(out.status.success(), "{repeated}: {:?}", text(&out));
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), worked, "{repeated}");
        assert!(work.join(".cm/result.json").exists(), "{repeated}");
        assert_eq!(
            again.requests().len(),
            1,
            "{repeated}: nothing was given back"
        );
    }
}

/// R16-1 and N2: a layout cut short at any of its steps (the packet, the schema, or the
/// removal of an earlier claim's result) leaves no claim file naming the claim, so the same
/// launch's repeated answer lays the folder out whole, and never counts that result for this one.
#[test]
fn a_layout_cut_short_is_laid_out_whole_on_the_repeated_answer() {
    for blocked in [".cm/packet.md", ".cm/result.schema.json", ".cm/result.json"] {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(
            dir.path(),
            &[
                DIRECT_GRANT,
                (".gitignore", "/target/\n"),
                ("src.txt", "a\n"),
            ],
        );
        let base = sh(&work, &["rev-parse", "HEAD"]);
        let exclude = work.join(sh(&work, &["rev-parse", "--git-path", "info/exclude"]));
        std::fs::write(&exclude, ".cm/\n").unwrap();
        std::fs::create_dir_all(work.join(".cm")).unwrap();
        std::fs::write(
            work.join(".cm/result.json"),
            r#"{"summary": "an earlier card's"}"#,
        )
        .unwrap();
        if blocked == ".cm/result.json" {
            std::fs::remove_file(work.join(blocked)).unwrap();
        }
        std::fs::create_dir_all(work.join(blocked).join("in-the-way")).unwrap();
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "work", Some("lane-a"));
        let mut reply = work_reply(&base, "card/demo/card-1");
        reply["repeated"] = json!(true);
        let api = work_api_replying(reply, None);
        let out = claim_work(&api, &tokens, &work, &["--direct"]);
        assert!(!out.status.success(), "{blocked} is in the way");
        assert!(
            !work.join(".cm/claim.json").exists(),
            "the claim file is written before {blocked}"
        );
        std::fs::remove_dir_all(work.join(blocked)).unwrap();
        let out = claim_work(&api, &tokens, &work, &["--direct"]);
        assert!(out.status.success(), "{blocked}: {:?}", text(&out));
        assert!(
            !work.join(".cm/result.json").exists(),
            "{blocked}: an earlier claim's result is left for this one"
        );
        for laid in [".cm/packet.md", ".cm/result.schema.json", ".cm/claim.json"] {
            assert!(work.join(laid).is_file(), "{blocked}: {laid}");
        }
    }
}

/// R18-2: the API compares launch ids without regard to case, and so does a report against
/// the folder's file, so the id a repeat of the claim in another case prints is taken. Another
/// launch is still refused.
#[test]
fn a_launch_id_is_compared_without_regard_to_case() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[DIRECT_GRANT, ("src.txt", "a\n")]);
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let w = work.to_str().unwrap();
    let release = |launch: &str| {
        let args = [
            "release",
            "--worktree",
            w,
            "--launch",
            launch,
            "--reason",
            "given back",
        ];
        cm(&api.url, &tokens, &args)
    };
    let out = release("launch-2");
    assert!(text(&out).1.starts_with("stale:"), "{:?}", text(&out));
    let out = release("LAUNCH-1");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.requests().len(), 2, "the claim and its release");
}

/// Class H, `.cm/claim.json`: a claim file rewritten as the array of its fields is refused,
/// so no report is sent from it.
#[test]
fn a_claim_file_written_as_an_array_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[DIRECT_GRANT, ("src.txt", "a\n")]);
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let path = work.join(".cm/claim.json");
    let mut file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    file["reap"] = json!([]);
    let fields = [
        "epoch",
        "lane",
        "launch",
        "reap",
        "tip",
        "direct",
        "card",
        "claim",
        "card_kind",
        "generation",
        "lease_until",
        "target",
        "judges",
        "pins",
    ];
    let array: serde_json::Value = fields.iter().map(|k| file[k].clone()).collect();
    std::fs::write(&path, array.to_string()).unwrap();
    let w = work.to_str().unwrap();
    let args = [
        "release",
        "--worktree",
        w,
        "--launch",
        "launch-1",
        "--reason",
        "r",
    ];
    let out = cm(&api.url, &tokens, &args);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("is an array where an object belongs"),
        "{:?}",
        text(&out)
    );
    assert_eq!(api.requests().len(), 1, "the claim alone");
}

/// Review 7's R7-1, `.cm/claim.json`: a claim file whose card kind is written as a one-key
/// object, the form serde reads as the unit variant it names, is refused, so no report is sent.
#[test]
fn a_claim_file_with_a_word_written_as_an_object_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[DIRECT_GRANT, ("src.txt", "a\n")]);
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let path = work.join(".cm/claim.json");
    let mut file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let kind = file["card_kind"].as_str().unwrap().to_owned();
    file["card_kind"] = serde_json::json!({ kind: null });
    std::fs::write(&path, file.to_string()).unwrap();
    let w = work.to_str().unwrap();
    let args = [
        "release",
        "--worktree",
        w,
        "--launch",
        "launch-1",
        "--reason",
        "r",
    ];
    let out = cm(&api.url, &tokens, &args);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out)
            .1
            .contains("$.card_kind is an object where a string belongs"),
        "{:?}",
        text(&out)
    );
    assert_eq!(api.requests().len(), 1, "the claim alone");
}

/// R16-2: the API took the claim while main was at M1 and cm died before writing the file;
/// the card's earlier pull request then merged as M2. The repeated answer's client base is
/// M1, the first request's tip, so M2 is beyond the floor and is submitted. A bug card's
/// base may be its work card's, so it is still put at main's tip.
#[test]
fn a_repeated_claim_keeps_the_floor_its_first_request_sent() {
    for kind in ["work", "bug"] {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), &[("src.txt", "a\n")]);
        let first = sh(&work, &["rev-parse", "HEAD"]);
        let merged = commit(
            &work,
            &[("src.txt", "b\n")],
            "the card's earlier pull request",
        );
        sh(&work, &["checkout", "-q", "--detach", &first]);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "work", Some("lane-a"));
        let mut reply = work_reply(&first, "card/demo/card-1");
        reply["repeated"] = json!(true);
        reply["card_kind"] = json!(kind);
        let api = work_api_replying(reply, None);
        let out = claim_work(&api, &tokens, &work, &[]);
        assert!(out.status.success(), "{kind}: {:?}", text(&out));
        if kind == "bug" {
            assert_eq!(
                sh(&work, &["rev-parse", "HEAD"]),
                merged,
                "a bug card at main's tip"
            );
            continue;
        }
        let out = cm(
            &api.url,
            &tokens,
            &[
                "submit",
                "--worktree",
                work.to_str().unwrap(),
                "--launch",
                "launch-1",
                "--commit",
                &merged,
            ],
        );
        assert!(out.status.success(), "{:?}", text(&out));
        let sent = api.requests();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].json()["revision"]["commit"], merged.as_str());
    }
}

/// A stand-in `gh` that answers a read of pull request 7 by its number as `state` from the
/// branch `branch`, any read by address as open at `HEAD`, and logs every call.
fn adopted_gh(
    bin: &std::path::Path,
    (state, from, branch): (&str, &str, &str),
    log: &std::path::Path,
) {
    tool(
        bin,
        "gh",
        &format!(
            r#"echo "$*" >> '{log}'
{REST}
case "$call $number" in
"read 7") from={from} branch={branch} title='"Old"' body='"Old"'; pull 7 "$(git rev-parse HEAD)" {state} ;;
"edit 7") {RECORD_EDIT} ;;
*) exit 1 ;;
esac"#,
            log = log.display(),
        ),
    );
}

/// Case table 13, Pl1: a card that adopts pull request 7 reads that one by its number before
/// the push and after it, and never lists or opens another. Closed, from a fork since deleted
/// or from another branch, it stops the submit with nothing pushed; open, its address is what the submit reports.
#[test]
fn a_card_that_adopts_a_pull_request_never_opens_another() {
    for (state, from, branch) in [
        ("CLOSED", "$from", "card/adopted"),
        ("OPEN", "null", "card/adopted"),
        ("OPEN", "$from", "card/other"),
        ("OPEN", "$from", "card/adopted"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), &[("src.txt", "a\n")]);
        let base = sh(&work, &["rev-parse", "HEAD"]);
        sh(
            &work,
            &["push", "-q", "origin", "HEAD:refs/heads/card/adopted"],
        );
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "work", Some("lane-a"));
        let mut reply = work_reply(&base, "card/adopted");
        reply["target"]["pull"] = json!(7);
        let api = work_api_replying(reply, None);
        let out = claim_work(&api, &tokens, &work, &[]);
        assert!(out.status.success(), "{state}: {:?}", text(&out));
        assert_eq!(sh(&work, &["branch", "--show-current"]), "card/adopted");
        std::fs::write(work.join("src.txt"), "the card's work\n").unwrap();
        let (bin, log) = (dir.path().join("bin"), dir.path().join("gh.log"));
        adopted_gh(&bin, (state, from, branch), &log);
        let summary = "Updated work\n\nTests passed.";
        let out = submit_pull(&api, &tokens, &work, &bin, "launch-1", summary);
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            calls.contains("/pulls/7 --method GET ") && !calls.contains("/pulls --method"),
            "{state}: {calls}"
        );
        let pushed = sh(&work, &["ls-remote", "origin", "refs/heads/card/adopted"]);
        match (state, from, branch) {
            ("CLOSED", ..) | (_, "null", _) | (.., "card/other") => {
                assert!(!out.status.success());
                let said = text(&out).1;
                assert!(said.contains("#7") && said.contains(state), "{said}");
                let cross = format!(
                    "from {branch} (from another repository: {})",
                    from == "null"
                );
                assert!(said.contains(&cross), "{said}");
                assert!(pushed.starts_with(&base), "nothing was pushed: {pushed}");
                assert!(!calls.contains("PATCH"), "{calls}");
                assert_eq!(api.requests().len(), 1, "only the claim reached the API");
            }
            _ => {
                assert!(out.status.success(), "{:?}", text(&out));
                let sent = api.requests().last().unwrap().json();
                let url = "https://forge.example.invalid/o/r/pull/7";
                assert_eq!(sent["revision"]["pull"], url);
                let head = sh(&work, &["rev-parse", "HEAD"]);
                assert_ne!(head, base);
                one_edit(&bin, &head, "7", "Updated work", summary);
            }
        }
    }
}

/// Case table 13, Pl2: a card that adopts a pull request whose branch origin no longer has
/// is given back at the claim, and no branch is made under that name.
#[test]
fn an_adopted_pull_request_whose_branch_is_gone_gives_the_claim_back() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src.txt", "a\n")]);
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let mut reply = work_reply(&base, "card/adopted");
    reply["target"]["pull"] = json!(7);
    let api = work_api_replying(reply, None);
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("#7"), "{:?}", text(&out));
    let local = std::process::Command::new("git")
        .current_dir(&work)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/heads/card/adopted",
        ])
        .output()
        .unwrap();
    assert!(!local.status.success(), "a branch was made");
    let paths: Vec<String> = api.requests().iter().map(|r| r.path.clone()).collect();
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(paths[1].ends_with("/release"), "{paths:?}");
}

/// Case table 13, Cd3 and Pf2: a preflight is put at its target's base in a folder a killed
/// worker left dirty, and reset, with the verdict's schema; its verdict in the worktree sends
/// that commit as the one it read, with no `--target` typed.
#[test]
fn a_preflight_is_reset_at_its_base_and_its_verdict_sends_that_commit() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src.txt", "a\n")]);
    let read = sh(&work, &["rev-parse", "HEAD"]);
    commit(&work, &[("src.txt", "b\n")], "main moves on");
    std::fs::write(work.join("src.txt"), "left by a killed worker\n").unwrap();
    std::fs::write(work.join("stray.txt"), "left too\n").unwrap();
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let reply = json!({"kind": "claimed", "repeated": false, "claim": "claim-1",
        "card": "card-1~preflight", "card_kind": "preflight",
        "target": {"repository": "o/r", "branch": "card/demo/card-1",
            "base": {"from": "client", "commit": read}},
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Read it.\n", "pins": []});
    let api = work_api_replying(reply, None);
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), read);
    assert_eq!(sh(&work, &["status", "--porcelain"]), "");
    let schema: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(work.join(".cm/result.schema.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        schema["required"],
        json!(["verdict", "findings", "blocked"])
    );
    let out = cm(
        &api.url,
        &tokens,
        &[
            "verdict",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--verdict",
            "accept",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.requests().last().unwrap().json()["target"], read);
}

/// R12-1: the direct arm's rebase applies every card commit, so one whose change main made
/// with other spacing, which Git's patch equivalence ignores, stops on the conflict instead of
/// being dropped, and nothing is pushed.
#[test]
fn a_direct_rebase_keeps_a_card_commit_main_made_with_other_spacing() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            DIRECT_GRANT,
            ("rules/r.md", "x = a\n"),
            ("other.md", "one\n"),
        ],
    );
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    local(&work, &[("rules/r.md", "x = a b\n")], "the card's rule");
    local(&work, &[("other.md", "two\n")], "the card's other edit");
    let other = dir.path().join("other");
    sh(
        dir.path(),
        &[
            "clone",
            "-q",
            dir.path().join("origin.git").to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    sh(&other, &["config", "user.email", "t@example.invalid"]);
    sh(&other, &["config", "user.name", "t"]);
    let main = commit(&other, &[("rules/r.md", "x = ab\n")], "main's own spacing");
    let out = cm(
        &api.url,
        &tokens,
        &[
            "submit",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("rebase"), "{:?}", text(&out));
    let tip = sh(&work, &["ls-remote", "origin", "refs/heads/main"]);
    assert!(tip.starts_with(&main), "main moved: {tip}");
    assert_eq!(api.requests().len(), 1, "only the claim reached the API");
}

/// Case table 23, W14, W15 and W17 (design P3, owner item 76's default): a final refusal
/// after a direct push, of the report (a runner's release came first, the claim was taken,
/// the epoch closed, or closed after a send that landed lost its reply), of a registration's
/// content, or of the report sent once more after the claim ended during the push and its
/// registration was refused `not_holder` (R24-2), names no command, since sending the same
/// call again cannot change it. It says what is true: the card's commit is on main, then the
/// refusal (case table 1w, design L), and never that the claim has not reported (round 24's
/// note 1: the landed arm's claim did). N1's row asserted the line was printed after every
/// refusal; ruling 160's "an API refusal after the push" is read as a refusal a repeat can
/// change.
#[test]
fn a_final_refusal_after_a_direct_push_names_no_command() {
    for (refused, status, code) in [
        ("report", 409, "stale_call"),
        ("report", 409, "key_reused"),
        ("report", 409, "no_open_claim"),
        ("report", 409, "epoch_closed"),
        ("landed", 409, "epoch_closed"),
        ("registration", 422, "bad_rubric"),
        ("ended", 409, "no_open_claim"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(
            dir.path(),
            &[
                DIRECT_GRANT,
                (".gitignore", "/target/\n"),
                ("rules/r.md", "a rule\n"),
            ],
        );
        let base = sh(&work, &["rev-parse", "HEAD"]);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "work", Some("lane-a"));
        let reply = work_reply(&base, "card/demo/card-1");
        let store = std::sync::Mutex::new(Store::default());
        let after = std::sync::atomic::AtomicBool::new(false);
        let api = StandIn::start(move |req, _| {
            use std::sync::atomic::Ordering::SeqCst;
            let path = req.path.as_str();
            let result = path.ends_with("/result");
            match (refused, path.starts_with("/v1/revisions/"), result) {
                ("registration", true, _) | ("report", _, true) => {
                    return (status, problem(code, "no"));
                }
                ("ended", true, _) => {
                    after.store(true, SeqCst);
                    return (403, problem("not_holder", "the claim ended"));
                }
                ("ended" | "landed", _, true) if after.load(SeqCst) => {
                    return (status, problem(code, "no"));
                }
                _ => {}
            }
            let answer = store
                .lock()
                .unwrap()
                .answer(req)
                .unwrap_or((200, reply.to_string()));
            if (refused, result, answer.0) == ("landed", true, 200) {
                after.store(true, SeqCst);
                return (503, problem("store", "the reply was lost"));
            }
            answer
        });
        let out = claim_work(&api, &tokens, &work, &["--direct"]);
        assert!(out.status.success(), "{code}: {:?}", text(&out));
        local(
            &work,
            &[("rules/r.md", "a rule, edited\n")],
            "the card's work",
        );
        let out = cm(
            &api.url,
            &tokens,
            &[
                "submit",
                "--worktree",
                work.to_str().unwrap(),
                "--launch",
                "launch-1",
                "--summary",
                "s",
                "--adopt",
                "rule/r=rules/r.md",
            ],
        );
        assert!(!out.status.success(), "{code}: {:?}", text(&out));
        let pushed = origin_main(&work);
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), pushed, "{code}");
        let said = text(&out).1;
        assert!(
            !said.lines().any(|l| l.starts_with("cm submit")),
            "{code}: {said}"
        );
        assert!(
            said.contains(&format!("refused {code}: no")),
            "{code}: {said}"
        );
        assert!(
            said.contains(&format!("cm: card card-1: {pushed} is on main\n")),
            "{refused} {code}: {said}"
        );
        assert_eq!(
            said.lines().last(),
            Some(format!("cm: refused {code}: no").as_str()),
            "{refused} {code}: {said}"
        );
    }
}

/// R24-2: two finishers of one direct claim send the same adopting report. The first is
/// refused `unregistered`, and before it registers, the other registers the file and sends
/// that report, which closes the claim. The first's registration is refused `not_holder`, and
/// it sends the report it built once more and is answered the first receipt: the claim
/// reported, and the run says so.
#[test]
fn a_registration_a_racing_same_report_refused_sends_the_report_once_more() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            DIRECT_GRANT,
            (".gitignore", "/target/\n"),
            ("rules/r.md", "a rule\n"),
        ],
    );
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let reply = work_reply(&base, "card/demo/card-1");
    let store = std::sync::Mutex::new(Store::default());
    let raced = std::sync::atomic::AtomicBool::new(false);
    let api = StandIn::start(move |req, _| {
        let mut store = store.lock().unwrap();
        let answer = store.answer(req).unwrap_or((200, reply.to_string()));
        if req.path.ends_with("/result")
            && answer.1.contains("unregistered")
            && !raced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            for pin in req.json()["adopts"].as_array().unwrap() {
                let named = pin["reference"].as_str().unwrap();
                let (name, commit) = named["cmrn::".len()..].split_once('@').unwrap();
                store.answer(&Request {
                    method: "POST".to_owned(),
                    path: format!("/v1/revisions/{name}?claim=claim-1"),
                    headers: Vec::new(),
                    body: json!({"commit": commit, "hash": pin["hash"]})
                        .to_string()
                        .into_bytes(),
                });
            }
            store.answer(req);
        }
        answer
    });
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    local(
        &work,
        &[("rules/r.md", "a rule, edited\n")],
        "the card's work",
    );
    let w = work.to_str().unwrap();
    let out = cm(
        &api.url,
        &tokens,
        &[
            "submit",
            "--worktree",
            w,
            "--launch",
            "launch-1",
            "--summary",
            "s",
            "--adopt",
            "rule/r=rules/r.md",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("repeated=true"), "{:?}", text(&out));
    let seen = api.requests();
    let reports: Vec<_> = seen
        .iter()
        .filter(|r| r.path.ends_with("/result"))
        .collect();
    assert_eq!(reports.len(), 2, "{seen:?}");
    assert_eq!(reports[0].body, reports[1].body);
    assert!(seen.last().unwrap().path.ends_with("/result"));
}

/// Ruling 184: a card that adopts no pull request, whose branch has a closed pull request that
/// was not merged and none open, stops before the push and names that pull request: a person's
/// close stands, and cm opens no other. One open beside it is the card's, as before.
#[test]
fn a_pull_request_a_person_closed_stops_the_submit_before_the_push() {
    let closed = "https://forge.example.invalid/o/r/pull/3";
    let open = "https://forge.example.invalid/o/r/pull/4";
    for with_open in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let beside = if with_open {
            r#",$(pull 4 "$h" OPEN)"#
        } else {
            ""
        };
        let script = format!(
            r#"h=$(git rev-parse HEAD) title='"s"' body='"s"'
case $call in
list) echo "[$(pull 3 "$h" CLOSED){beside}]" ;;
read) pull "$number" "$h" OPEN ;;
*) exit 1 ;;
esac"#
        );
        let (api, work, tokens, bin) = pull_claimed(dir.path(), &script);
        let out = cm_with_path(
            &api.url,
            &tokens,
            &bin,
            &[
                "submit",
                "--worktree",
                work.to_str().unwrap(),
                "--launch",
                "launch-1",
                "--summary",
                "s",
            ],
        );
        let calls = std::fs::read_to_string(dir.path().join("gh.log")).unwrap();
        assert!(!calls.contains("POST"), "{with_open}: {calls}");
        match with_open {
            false => {
                assert!(!out.status.success(), "{:?}", text(&out));
                assert!(text(&out).1.contains(closed), "{:?}", text(&out));
                assert_eq!(card_branches(dir.path()), "", "the branch was pushed");
                assert_eq!(api.requests().len(), 1, "only the claim reached the API");
            }
            true => {
                assert!(out.status.success(), "{:?}", text(&out));
                let sent = api.requests().last().unwrap().json();
                assert_eq!(sent["revision"]["pull"], open);
            }
        }
    }
}

/// Ruling 176: a claim whose launch held a claim that has since closed is refused
/// `claim_closed`, and cm says which card it was on; the worktree is left as it was and
/// nothing is given back.
#[test]
fn a_closed_claim_s_refusal_names_its_card_and_touches_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[(".gitignore", "/target/\n"), ("src.txt", "a\n")],
    );
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let refusal = json!({"code": "claim_closed",
        "sentence": "the claim this launch held has closed: its worker stops", "card": "card-1"});
    let api = StandIn::start(move |_, _| (409, refusal.to_string()));
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("refused claim_closed") && text(&out).1.contains("(card card-1)"),
        "{:?}",
        text(&out)
    );
    assert_eq!(api.requests().len(), 1, "nothing was given back");
    assert!(!work.join(".cm").exists(), "the worktree was laid out");
    let bare = json!({"code": "claim_closed", "sentence": "closed"});
    let api = StandIn::start(move |_, _| (409, bare.to_string()));
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(!out.status.success());
    assert!(
        !text(&out).1.contains("refused"),
        "a claim_closed with no card read as a refusal: {:?}",
        text(&out)
    );
}

/// Ruling 177: each touched claim is listed by where it stands, a report with its verb and,
/// for a submission, its number.
#[test]
fn a_touched_claim_is_listed_by_where_it_stands() {
    let claim = |held: &str, card: &str| {
        json!({"held": held, "bug": "cmrn:demo:card/fault-1", "epoch": "demo", "card": card,
            "generation": 1, "packet": "00", "triage": {"card": format!("cmrn:demo:card/t-{card}"), "state": "planned"}})
    };
    let mut submitted = claim("reported", "c");
    submitted["verb"] = json!("submit");
    submitted["submission"] = json!(2);
    let mut released = claim("reported", "d");
    released["verb"] = json!("release");
    let listed = json!({"claims": [claim("open", "a"), claim("closed", "b"), submitted, released]});
    let api = StandIn::start(move |_, _| (200, listed.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "taint", "list", "--of", "demo"],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let lines: Vec<String> = text(&out).0.lines().map(str::to_owned).collect();
    assert_eq!(
        lines,
        [
            "demo/a/1 open (bug cmrn:demo:card/fault-1)",
            "demo/b/1 closed (bug cmrn:demo:card/fault-1)",
            "demo/c/1 reported submit 2 (bug cmrn:demo:card/fault-1)",
            "demo/d/1 reported release (bug cmrn:demo:card/fault-1)",
        ]
    );
}

/// Ruling 183: a packet fault names its receiving epoch when given one, and leaves it out
/// otherwise; a refusal for want of one says the open epochs.
#[test]
fn a_packet_fault_sends_its_receiving_epoch_only_when_given() {
    let api = StandIn::start(|req, _| match req.json().get("receiving_epoch") {
        Some(_) => (
            200,
            json!({"repeated": false, "bugs": [], "claims": []}).to_string(),
        ),
        None => (
            422,
            problem(
                "no_receiving_epoch",
                "a touched claim's epoch is closed: the open epochs are next, later",
            ),
        ),
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "admin", None);
    let report = |more: &[&str]| {
        let mut args = vec![
            "--epoch", "demo", "taint", "report", "--reason", "r", "--api", "0.1.0",
        ];
        args.extend_from_slice(more);
        cm(&api.url, dir.path(), &args)
    };
    let out = report(&[]);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("the open epochs are next, later"),
        "{:?}",
        text(&out)
    );
    let out = report(&["--receiving-epoch", "next"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent: Vec<serde_json::Value> = api.requests().iter().map(|r| r.json()).collect();
    assert_eq!(sent[0].get("receiving_epoch"), None);
    assert_eq!(sent[1]["receiving_epoch"], "next");
}

/// R4 and R3: the board and a card's view end a card's line with the references it holds
/// behind the newest revision, and a receipt's plain line names the gate cards it opened.
#[test]
fn stale_references_and_opened_gates_are_shown() {
    let behind = json!([{"held": {"reference": "cmrn::idea/i@r7", "hash": "00"},
        "newest": {"reference": "cmrn::idea/i@r8", "hash": "01"}}]);
    let line = json!({"card": "card-1", "state": "planned", "lane": "lane-a", "waits_on": [], "stale": behind});
    let board = json!({"cards": [line], "lanes": [], "costs": cost_lines(), "forces": 0, "preflight_rejections": 0});
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/v1/epochs/demo/board?setup=true" => (200, board.to_string()),
        _ => (
            200,
            json!({"repeated": false, "receipt": {"kind": "submitted", "card": "card-1",
            "submission": 1}, "opened": ["card-1~review~1", "card-1~review~2"]})
            .to_string(),
        ),
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    token(dir.path(), "demo", "work", Some("lane-a"));
    let out = cm(&api.url, dir.path(), &["--epoch", "demo", "board"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).0.starts_with(
            "card-1 lane-a planned, behind on cmrn::idea/i@r7 (newest cmrn::idea/i@r8)\n"
        ),
        "{:?}",
        text(&out)
    );
    let out = cm(
        &api.url,
        dir.path(),
        &[
            "--epoch",
            "demo",
            "submit",
            "--lane",
            "lane-a",
            "--claim",
            "claim-1",
            "--commit",
            "0123456789abcdef0123456789abcdef01234567",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out)
            .0
            .contains("opened=[card-1~review~1,card-1~review~2]"),
        "{:?}",
        text(&out)
    );
}

/// Ruling 180: a lapse is sent by the holder with its lane's token, or by the runner with its
/// own; in a worktree it ends no claim, so nothing there is deleted.
#[test]
fn a_lapse_cuts_the_lease_and_leaves_the_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens) = gate_claimed(dir.path());
    token(&tokens, "demo", "run", None);
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch", "demo", "lapse", "--lane", "review", "--claim", "claim-1",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let out = cm(
        &api.url,
        &tokens,
        &[
            "lapse",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--run",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = api.requests();
    let bearer = |name: &str| {
        let token = std::fs::read_to_string(tokens.join(crate::common::filename(name))).unwrap();
        format!("Bearer {}", token.trim())
    };
    assert_eq!(sent.len(), 3, "the claim and then two lapses");
    for (request, name) in sent[1..].iter().zip(["review", "run"]) {
        assert_eq!(request.path, "/v1/epochs/demo/claims/claim-1/lapse");
        assert_eq!(request.header("authorization"), Some(bearer(name).as_str()));
    }
    assert!(
        work.join("target/debug").exists(),
        "the lapse deleted target/"
    );
    assert!(work.join(".cm/claim.json").exists());
}

/// Main's tip once `files` are committed to it from a second clone of origin.
fn elsewhere(dir: &std::path::Path, files: &[(&str, &str)], message: &str) -> String {
    let other = dir.join("other");
    if !other.exists() {
        let origin = dir.join("origin.git");
        sh(dir, &["clone", "-q", origin.to_str().unwrap(), "other"]);
        sh(&other, &["config", "user.email", "o@example.invalid"]);
        sh(&other, &["config", "user.name", "o"]);
    }
    sh(&other, &["pull", "-q", "--ff-only", "origin", "main"]);
    commit(&other, files, message)
}

/// A later claim into `work`: `claim` of `card` as `launch-2`, its target on `branch` from
/// `base`, with `more` given. Returns its stand-in and what `cm` did.
fn claimed_later(
    work: &std::path::Path,
    tokens: &std::path::Path,
    (claim, card, base, branch): (&str, &str, &str, &str),
    more: &[&str],
) -> (StandIn, std::process::Output) {
    let mut reply = work_reply(base, branch);
    reply["claim"] = json!(claim);
    reply["card"] = json!(card);
    let api = work_api_replying(reply, None);
    let mut args = vec![
        "--epoch",
        "demo",
        "claim",
        "--lane",
        "lane-a",
        "--launch",
        "launch-2",
        "--card",
        card,
        "--worktree",
        work.to_str().unwrap(),
    ];
    args.extend_from_slice(more);
    let out = cm(&api.url, tokens, &args);
    (api, out)
}

/// Whether Git's mark `name` is in `work`'s Git folder.
fn marked(work: &std::path::Path, name: &str) -> bool {
    let path = sh(
        work,
        &["rev-parse", "--path-format=absolute", "--git-path", name],
    );
    std::path::Path::new(&path).exists()
}

/// `cm submit` in `work` as `launch` with `summary`.
fn submit_as(
    api: &StandIn,
    tokens: &std::path::Path,
    work: &std::path::Path,
    launch: &str,
    summary: &str,
) -> std::process::Output {
    let w = work.to_str().unwrap();
    cm(
        &api.url,
        tokens,
        &[
            "submit",
            "--worktree",
            w,
            "--launch",
            launch,
            "--summary",
            summary,
        ],
    )
}

fn refused_operation(
    work: &std::path::Path,
    api: &StandIn,
    out: &std::process::Output,
    advice: &str,
) {
    let said = text(out).1;
    assert!(!out.status.success(), "{said}");
    assert!(said.contains(work.to_str().unwrap()), "{said}");
    assert!(said.contains(advice), "{said}");
    assert!(api.requests().is_empty(), "{said}");
}

fn refused_changes(
    work: &std::path::Path,
    api: &StandIn,
    out: &std::process::Output,
    change: &str,
) {
    assert!(!out.status.success(), "{:?}", text(out));
    let sent = api.requests();
    assert_eq!(sent.len(), 2, "{:?}", text(out));
    assert!(sent[0].path.ends_with("/claims"));
    assert!(sent[1].path.ends_with("/claims/claim-2/release"));
    let release = sent[1].json();
    assert_eq!(release["setup"], true);
    for said in [text(out).1.as_str(), release["reason"].as_str().unwrap()] {
        assert!(said.contains(work.to_str().unwrap()), "{said}");
        assert!(said.contains(change), "{said}");
        assert!(said.contains("another folder"), "{said}");
    }
}

#[test]
fn a_direct_claim_waits_for_the_person_to_end_a_stopped_rebase() {
    for staged in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (api, work, tokens, _) = direct_claimed(dir.path(), &[("src.txt", "card one\n")]);
        let tip = elsewhere(dir.path(), &[("src.txt", "main's\n")], "main's own change");
        let out = submit_as(&api, &tokens, &work, "launch-1", "one");
        assert!(
            text(&out).1.contains("stopped"),
            "{staged}: {:?}",
            text(&out)
        );
        assert!(marked(&work, "rebase-merge"), "{staged}");
        if staged {
            std::fs::write(work.join("src.txt"), "card one and main's\n").unwrap();
            sh(&work, &["add", "src.txt"]);
        }
        let later = ("claim-2", "card-2", tip.as_str(), "card/demo/card-2");
        let unchanged = unchanged_checkout(&work);
        let (next, out) = claimed_later(&work, &tokens, later, &["--direct"]);
        refused_operation(&work, &next, &out, "git rebase --continue or --abort");
        unchanged();

        sh(&work, &["rebase", "--abort"]);
        let (next, out) = claimed_later(&work, &tokens, later, &["--direct"]);
        assert!(out.status.success(), "{staged}: {:?}", text(&out));
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), tip, "{staged}");
        assert_eq!(sh(&work, &["status", "--porcelain"]), "", "{staged}");
        std::fs::write(work.join("two.txt"), "card two\n").unwrap();
        let out = submit_as(&next, &tokens, &work, "launch-2", "two");
        assert!(out.status.success(), "{staged}: {:?}", text(&out));
        let pushed = origin_main(&work);
        assert_eq!(sh(&work, &["rev-parse", &format!("{pushed}^")]), tip);
        let changed = sh(&work, &["diff", "--name-only", &tip, &pushed]);
        assert_eq!(changed, "two.txt", "{staged}");
    }
}

#[test]
fn a_direct_claim_leaves_detached_edits_in_place_even_when_main_moves() {
    for clash in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (api, work, tokens, _) = direct_claimed(dir.path(), &[]);
        std::fs::write(work.join("src.txt"), "card one, unfinished\n").unwrap();
        std::fs::write(work.join("notes.txt"), "card one's notes\n").unwrap();
        let w = work.to_str().unwrap();
        let out = cm(
            &api.url,
            &tokens,
            &[
                "release",
                "--worktree",
                w,
                "--launch",
                "launch-1",
                "--reason",
                "stopped",
            ],
        );
        assert!(out.status.success(), "{clash}: {:?}", text(&out));
        let changed = match clash {
            true => "src.txt",
            false => "main.txt",
        };
        let tip = elsewhere(dir.path(), &[(changed, "main's\n")], "main moves on");
        let later = ("claim-2", "card-2", tip.as_str(), "card/demo/card-2");
        let unchanged = unchanged_checkout(&work);
        let (next, out) = claimed_later(&work, &tokens, later, &["--direct"]);
        refused_changes(&work, &next, &out, "src.txt");
        unchanged();
    }
}

#[test]
fn a_pull_request_claim_stops_for_a_merge_or_edits_off_its_branch() {
    for left in ["merge", "changes"] {
        let dir = tempfile::tempdir().unwrap();
        let mut files = vec![(".gitignore", "/target/\n"), ("src.txt", "a\n")];
        if left == "changes" {
            files.push(DIRECT_GRANT);
        }
        let work = repository(dir.path(), &files);
        let base = sh(&work, &["rev-parse", "HEAD"]);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "work", Some("lane-a"));
        let api = work_api(&base);
        let mut more = vec![];
        if left == "changes" {
            more.push("--direct");
        }
        let out = claim_work(&api, &tokens, &work, &more);
        assert!(out.status.success(), "{left}: {:?}", text(&out));
        let tip = elsewhere(dir.path(), &[("src.txt", "main's\n")], "main moves on");
        let (card, branch) = match left {
            "merge" => {
                local(&work, &[("src.txt", "card one\n")], "card one's work");
                sh(&work, &["fetch", "-q", "origin"]);
                let merged = std::process::Command::new("git")
                    .current_dir(&work)
                    .args(["merge", "-q", "origin/main"])
                    .output()
                    .unwrap();
                assert!(!merged.status.success(), "{left}: the merge did not stop");
                assert!(marked(&work, "MERGE_HEAD"), "{left}");
                ("card-1", "card/demo/card-1")
            }
            _ => {
                std::fs::write(work.join("src.txt"), "card one, unfinished\n").unwrap();
                ("card-2", "card/demo/card-2")
            }
        };
        let later = ("claim-2", card, tip.as_str(), branch);
        let unchanged = unchanged_checkout(&work);
        let (next, out) = claimed_later(&work, &tokens, later, &[]);
        match left {
            "merge" => refused_operation(&work, &next, &out, "git merge --continue or --abort"),
            _ => refused_changes(&work, &next, &out, "src.txt"),
        }
        unchanged();
    }
}

#[test]
fn a_claim_leaves_ignored_files_and_untracked_cm_files_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[(".gitignore", "/target/\n")]);
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    for folder in ["target", ".cm"] {
        std::fs::create_dir(work.join(folder)).unwrap();
        std::fs::write(work.join(folder).join("kept"), "keep").unwrap();
    }
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&work, &["stash", "list"]), "");
    for path in ["target/kept", ".cm/kept"] {
        assert_eq!(std::fs::read(work.join(path)).unwrap(), b"keep");
    }
}

#[test]
fn a_setup_failure_releases_the_claim_and_leaves_the_build() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            DIRECT_GRANT,
            (".gitignore", "/target/\n"),
            ("src.txt", "a\n"),
        ],
    );
    let base = sh(&work, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(work.join(".cm/packet.md")).unwrap();
    std::fs::create_dir_all(work.join("target/debug")).unwrap();
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let api = work_api(&base);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(!out.status.success());
    assert!(work.join("target/debug").is_dir());
    assert!(
        api.requests()
            .last()
            .unwrap()
            .path
            .ends_with("/claims/claim-1/release")
    );
    assert_eq!(api.requests().last().unwrap().json()["setup"], true);
}

/// Case table 23, C5 (design L): a hand claim names the launch it made before it claims, so a
/// claim the API took, whose reply was lost and whose retry was refused, is had again with
/// that launch.
#[test]
fn a_hand_claim_names_its_launch_before_it_claims() {
    let dir = tempfile::tempdir().unwrap();
    let base = "0123456789abcdef0123456789abcdef01234567";
    let mut reply = work_reply(base, "card/demo/card-1");
    reply["repeated"] = json!(true);
    let api = StandIn::start(move |req, n| match req.path.ends_with("/starts") {
        true => (
            200,
            json!({"lane": "lane-a", "launch": req.json()["launch"]}).to_string(),
        ),
        false => match n {
            1 => (503, problem("store", "the reply was lost")),
            2 => (401, problem("token_expired", "the token has expired")),
            _ => (200, reply.to_string()),
        },
    });
    token(dir.path(), "demo", "work", Some("lane-a"));
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "claim", "--lane", "lane-a"],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let launch = api.requests()[0].json()["launch"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text(&out).1.contains(&launch), "{:?}", text(&out));
    let out = cm(
        &api.url,
        dir.path(),
        &[
            "--epoch", "demo", "claim", "--lane", "lane-a", "--launch", &launch,
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.requests().len(), 4);
}

/// Case table 23, W20 (owner item 77's default): a later claim whose tip already holds a commit
/// an ended claim pushed cannot report it, and is told the work is on main and to ask.
#[test]
fn a_commit_main_held_before_the_claim_is_refused_naming_cm_ask() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            DIRECT_GRANT,
            (".gitignore", "/target/\n"),
            ("src.txt", "a\n"),
        ],
    );
    let pushed = commit(&work, &[("src.txt", "card one\n")], "an ended claim's push");
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let later = ("claim-2", "card-1", pushed.as_str(), "card/demo/card-1");
    let (api, out) = claimed_later(&work, &tokens, later, &["--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let w = work.to_str().unwrap();
    let out = cm(
        &api.url,
        &tokens,
        &[
            "submit",
            "--worktree",
            w,
            "--launch",
            "launch-2",
            "--commit",
            &pushed,
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let said = text(&out).1;
    assert!(said.contains("on main already"), "{said}");
    assert!(said.contains("`cm ask`"), "{said}");
    assert_eq!(api.requests().len(), 1, "only the claim reached the API");
}

/// B3f note N5: a restore that gets no answer is never sent again by cm itself, since a
/// second one after work resumed rolls that work back again.
#[test]
fn a_restore_is_sent_once() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "admin", None);
    let api = StandIn::start(|_, n| match n {
        0 => (503, problem("store", "the store failed")),
        _ => (200, json!({"epoch": "demo", "copy": "copy-1"}).to_string()),
    });
    let out = cm(
        &api.url,
        dir.path(),
        &[
            "--epoch",
            "demo",
            "restore",
            "--copy",
            "copy-1",
            "--reason",
            "lost writes",
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert_eq!(api.requests().len(), 1);
}

/// Both submit and claim distinguish git am from git rebase --apply.
#[test]
fn a_claim_leaves_am_rebase_and_cherry_pick_for_the_person_to_finish() {
    for (left, ends) in [
        ("am", "git am --continue or --abort"),
        ("rebase --apply", "git rebase --continue or --abort"),
        ("cherry-pick", "git cherry-pick --continue or --abort"),
        ("revert", "git revert --continue or --abort"),
        ("sequencer", "git cherry-pick --quit or git revert --quit"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (api, work, tokens, base) = direct_claimed(dir.path(), &[]);
        let side = local(&work, &[("src.txt", "side\n")], "a side change");
        let patch = dir.path().join("side.patch");
        let made = sh(&work, &["format-patch", "-1", "--stdout", &side]);
        std::fs::write(&patch, format!("{made}\n")).unwrap();
        sh(&work, &["checkout", "-q", "--detach", &base]);
        local(&work, &[("src.txt", "card one\n")], "card one's work");
        let args = match left {
            "am" => vec!["am", "-q", patch.to_str().unwrap()],
            "rebase --apply" => {
                std::fs::write(work.join("rules/r.md"), "card one's edit\n").unwrap();
                let autostash = "rebase.autoStash=true";
                vec!["-c", autostash, "rebase", "--apply", side.as_str()]
            }
            "revert" => {
                local(&work, &[("src.txt", "more work\n")], "more");
                vec!["revert", "--no-edit", "HEAD~1"]
            }
            "sequencer" => vec!["cherry-pick", side.as_str(), "HEAD"],
            _ => vec!["cherry-pick", side.as_str()],
        };
        let stopped = std::process::Command::new("git")
            .current_dir(&work)
            .args(&args)
            .output()
            .unwrap();
        assert!(!stopped.status.success(), "{left}: it did not stop");
        if left == "sequencer" {
            // Between picks only the sequencer directory marks the operation.
            sh(&work, &["update-ref", "-d", "CHERRY_PICK_HEAD"]);
            assert!(marked(&work, "sequencer"));
        }
        let out = submit_as(&api, &tokens, &work, "launch-1", "one");
        assert!(!out.status.success(), "{left}: {:?}", text(&out));
        assert!(text(&out).1.contains(ends), "{left}: {:?}", text(&out));
        let tip = elsewhere(dir.path(), &[("main.txt", "main's\n")], "main moves on");
        let later = ("claim-2", "card-2", tip.as_str(), "card/demo/card-2");
        let unchanged = unchanged_checkout(&work);
        let (next, out) = claimed_later(&work, &tokens, later, &["--direct"]);
        refused_operation(&work, &next, &out, ends);
        unchanged();
    }
}

/// `git <args>` in `work`, which may fail.
fn git_in(work: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .current_dir(work)
        .args(args)
        .output()
        .unwrap()
}

/// Leave a conflict or bisect in the checkout. Return its marker and the expected advice.
fn unsettled(work: &std::path::Path, state: &str) -> (Option<&'static str>, &'static str) {
    match state {
        // A conflicting `git stash pop`: unmerged entries and no mark.
        "stash pop" => {
            std::fs::write(work.join("src.txt"), "card one, stashed\n").unwrap();
            sh(work, &["stash", "-q"]);
            local(work, &[("src.txt", "main's, brought in\n")], "main's");
            assert!(!git_in(work, &["stash", "pop"]).status.success());
            (None, "a conflict is not resolved in src.txt")
        }
        // A merge that conflicts in one file and merges another cleanly, which is then
        // edited and not staged.
        "merge" => {
            sh(work, &["checkout", "-q", "-b", "side"]);
            let side = [("src.txt", "side\n"), ("rules/r.md", "side's rule\n")];
            local(work, &side, "side");
            sh(work, &["checkout", "-q", "--detach", "HEAD~1"]);
            local(work, &[("src.txt", "card one\n")], "card one");
            assert!(!git_in(work, &["merge", "-q", "side"]).status.success());
            std::fs::write(work.join("rules/r.md"), "edited, not staged\n").unwrap();
            (Some("MERGE_HEAD"), "git merge --continue or --abort")
        }
        // A bisect, and an edit to a file that differs where it started: `git bisect
        // reset` refuses.
        _ => {
            for n in ["1", "2", "3"] {
                local(work, &[("src.txt", n)], n);
            }
            sh(work, &["bisect", "start", "HEAD", "HEAD~3"]);
            std::fs::write(work.join("src.txt"), "edited mid-bisect\n").unwrap();
            (Some("BISECT_LOG"), "git bisect reset")
        }
    }
}

#[test]
fn a_gate_claim_leaves_a_merge_or_bisect_and_its_edits_in_place() {
    for state in ["merge", "bisect"] {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(
            dir.path(),
            &[
                (".gitignore", "/target/\n"),
                ("src.txt", "a\n"),
                ("rules/r.md", "a rule\n"),
            ],
        );
        let judged = sh(&work, &["rev-parse", "HEAD"]);
        local(
            &work,
            &[("src.txt", "an earlier gate's\n")],
            "a card commit",
        );
        let (mark, advice) = unsettled(&work, state);
        assert!(marked(&work, mark.unwrap()));
        let unchanged = unchanged_checkout(&work);
        let (api, out) = gate_claim(dir.path(), &judged, &work, &[]);
        refused_operation(&work, &api, &out, advice);
        assert!(!work.join(".cm/claim.json").exists());
        unchanged();
    }
}

#[test]
fn only_a_conflict_without_an_operation_marker_needs_a_setup_release() {
    for state in ["stash pop", "merge", "bisect"] {
        let dir = tempfile::tempdir().unwrap();
        let (_, work, tokens, _) = direct_claimed(dir.path(), &[]);
        let (mark, words) = unsettled(&work, state);
        let tip = elsewhere(dir.path(), &[("main.txt", "main's\n")], "main moves on");
        let later = ("claim-2", "card-2", tip.as_str(), "card/demo/card-2");
        let unchanged = unchanged_checkout(&work);
        let (next, out) = claimed_later(&work, &tokens, later, &["--direct"]);
        if let Some(mark) = mark {
            assert!(marked(&work, mark));
            refused_operation(&work, &next, &out, words);
        } else {
            refused_changes(&work, &next, &out, words);
        }
        unchanged();
    }
}

#[test]
fn a_claim_names_visible_changes_without_exposing_ignored_files() {
    for (left, shown) in [
        ("a repository", "?? dep/"),
        ("an ignore rule", "M .gitignore"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (_, work, tokens, _) = direct_claimed(dir.path(), &[]);
        match left {
            "a repository" => {
                sh(&work, &["init", "-q", "dep"]);
                std::fs::write(work.join("dep/d.txt"), "a dependency\n").unwrap();
                std::fs::write(work.join("src.txt"), "card one, unfinished\n").unwrap();
            }
            _ => {
                std::fs::write(work.join(".gitignore"), "/target/\nsecret/\n").unwrap();
                std::fs::create_dir_all(work.join("secret")).unwrap();
                std::fs::write(work.join("secret/s"), "card one's\n").unwrap();
            }
        }
        let tip = elsewhere(dir.path(), &[("main.txt", "main's\n")], "main moves on");
        let later = ("claim-2", "card-2", tip.as_str(), "card/demo/card-2");
        let unchanged = unchanged_checkout(&work);
        let (next, out) = claimed_later(&work, &tokens, later, &["--direct"]);
        refused_changes(&work, &next, &out, shown);
        assert!(!text(&out).1.contains("secret/s"));
        assert!(
            !next.requests()[1].json()["reason"]
                .as_str()
                .unwrap()
                .contains("secret/s")
        );
        unchanged();
    }
}

/// Fable 26c note 4, ruling 156's check: `info/exclude` is every worktree's of the clone, so
/// a claim anchors its line, `/.cm/`, and replaces the unanchored `.cm/` an earlier cm wrote,
/// keeping every other line. In a repository that tracks a nested `a/.cm/x`, a new file
/// beside it stays visible to `git status` after a claim, in the claim's worktree and in the
/// primary checkout, and the claim's own `.cm/` stays ignored.
#[test]
fn a_claim_ignores_only_the_top_cm_folder_in_every_worktree_of_the_clone() {
    for earlier in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(
            dir.path(),
            &[
                DIRECT_GRANT,
                (".gitignore", "/target/\n"),
                ("a/.cm/x", "tracked\n"),
            ],
        );
        let base = sh(&work, &["rev-parse", "HEAD"]);
        let lane = dir.path().join("lane");
        sh(
            &work,
            &["worktree", "add", "-q", "--detach", lane.to_str().unwrap()],
        );
        let exclude = sh(
            &lane,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "info/exclude",
            ],
        );
        let (before, after) = match earlier {
            true => (
                "# a person's\n.cm/\nlocal-only/",
                "# a person's\nlocal-only/\n/.cm/\n",
            ),
            false => ("", "/.cm/\n"),
        };
        std::fs::write(&exclude, before).unwrap();
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "work", Some("lane-a"));
        let api = work_api(&base);
        let out = claim_work(&api, &tokens, &lane, &["--direct"]);
        assert!(out.status.success(), "{earlier}: {:?}", text(&out));
        for (checkout, name) in [(&lane, "y"), (&work, "z")] {
            std::fs::write(checkout.join("a/.cm").join(name), "new\n").unwrap();
            let status = sh(checkout, &["status", "--porcelain"]);
            assert_eq!(status, format!("?? a/.cm/{name}"), "{earlier}");
        }
        assert_eq!(
            std::fs::read_to_string(&exclude).unwrap(),
            after,
            "{earlier}"
        );
        assert!(lane.join(".cm/claim.json").is_file(), "{earlier}");
    }
}

/// The SHA-256 of `text`, in lowercase hex.
fn sha256(text: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A claim's reply names its packet's SHA-256 in `hash`. A packet that is not the one its hash
/// names is never laid out: the claim is given back. A folder laid out for the claim whose
/// packet is no longer that one is refused on a repeated answer, and not given back, since a
/// worker may be in it.
#[test]
fn a_packet_that_is_not_the_one_its_hash_names_is_never_worked() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            DIRECT_GRANT,
            (".gitignore", "/target/\n"),
            ("src.txt", "a\n"),
        ],
    );
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("lane-a"));
    let mut reply = work_reply(&base, "card/demo/card-1");
    reply["hash"] = json!(sha256("Another packet.\n"));
    let api = work_api_replying(reply.clone(), None);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(!work.join(".cm/claim.json").exists());
    assert!(
        api.requests()
            .last()
            .unwrap()
            .path
            .ends_with("/claims/claim-1/release")
    );

    reply["hash"] = json!(sha256("Do the work.\n").to_uppercase());
    let api = work_api_replying(reply.clone(), None);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(work.join(".cm/claim.json").exists());

    std::fs::write(work.join(".cm/packet.md"), "Edited by hand.\n").unwrap();
    reply["repeated"] = json!(true);
    let api = work_api_replying(reply, None);
    let out = claim_work(&api, &tokens, &work, &["--direct"]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out)
            .1
            .contains("is not the packet the claim was handed")
    );
    assert_eq!(api.requests().len(), 1, "only the claim reached the API");
}

/// A card's view as the service gives it: a working card at `generation`, its claim having
/// submitted `submissions` times, read in lineage `l-1`.
fn card_view(generation: u64, submissions: u32) -> serde_json::Value {
    json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": 0, "generation": generation, "notes": [],
        "role": {"commits": [], "file": {"hash": "00", "reference": "cmrn:demo:card/card-1@0123456789abcdef0123456789abcdef01234567"},
            "kind": "work", "moves": 0, "pin": 1, "relies_on": []},
        "seat": {"band": "work", "position": 1},
        "standing": {"cut": false, "generation": generation, "kind": "working", "claim": "claim-1", "launch": "launch-1",
            "lease_until": 4_000_000_000u64, "named": "card-1"},
        "submissions": submissions},
        "history": [],
        "line": {"card": "card-1", "lane": "lane-a", "stale": [], "state": "working", "waits_on": []},
        "lineage": "l-1"})
}

#[test]
fn card_note_uses_the_selected_token_and_prints_the_receipt() {
    let dir = tempfile::tempdir().unwrap();
    for scope in ["plan", "admin", "adjudicate", "run"] {
        token(dir.path(), "demo", scope, None);
    }
    token(dir.path(), "demo", "work", Some("lane-b"));
    let reply = |repeated| {
        json!({"opened": [], "repeated": repeated,
        "receipt": {"kind": "card_noted", "card": "Card-1", "actor": "writer", "at": 1234567890}})
    };
    let api = StandIn::start(move |_, n| (200, reply(n > 0).to_string()));
    for name in ["plan", "admin", "adjudicate", "run", "lane-b"] {
        let mut args = vec![
            "--epoch",
            "demo",
            "card",
            "note",
            "--card",
            "card-1",
            "--note",
            "two words",
        ];
        if name != "plan" {
            args.extend(["--as", name]);
        }
        let out = cm(&api.url, dir.path(), &args);
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{name}: {stderr}");
        for field in ["Card-1", "writer", "1234567890"] {
            assert!(stdout.contains(field), "{name}: {stdout}");
        }
        let requests = api.requests();
        let sent = requests.last().unwrap();
        assert_eq!(sent.method, "POST");
        assert_eq!(sent.path, "/v1/epochs/demo/cards/card-1/notes");
        assert_eq!(sent.json(), json!({"note": "two words"}));
        let file = dir.path().join(crate::common::filename(name));
        let secret = std::fs::read_to_string(file).unwrap();
        assert!(sent.header("authorization") == Some(format!("Bearer {}", secret.trim()).as_str()));
        if name == "plan" {
            args.push("--json");
            let retry = cm(&api.url, dir.path(), &args);
            assert!(retry.status.success(), "{:?}", text(&retry));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&retry.stdout).unwrap(),
                reply(true)
            );
        }
    }
    assert_eq!(api.requests().len(), 6);
    token(dir.path(), "demo", "work", Some("run"));
    let out = cm(
        &api.url,
        dir.path(),
        &[
            "--epoch", "demo", "card", "note", "--card", "card-1", "--note", "words", "--lane",
            "run",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.requests().last().unwrap().claims()["lane"], "run");
}

#[test]
fn card_note_reports_the_missing_file_or_the_api_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let args = [
        "--epoch", "demo", "card", "note", "--card", "card-1", "--note", "words", "--as",
    ];
    let write = |api: &StandIn, name| {
        let out = cm(&api.url, dir.path(), &[&args[..], &[name]].concat());
        assert!(!out.status.success());
        text(&out).1
    };
    let api = StandIn::start(|_, _| (403, problem("wrong_scope", "read cannot write")));
    token(dir.path(), "demo", "plan", None);
    let missing = write(&api, "lane-b");
    assert!(
        missing.contains(&dir.path().join("demo/lane-b.jwt").display().to_string()),
        "{missing}"
    );
    assert!(write(&api, "../plan").contains("is not an id"));
    assert!(api.requests().is_empty());
    token(dir.path(), "demo", "read", None);
    let refused = write(&api, "read");
    assert!(refused.contains("read cannot write"), "{refused}");
    let read = std::fs::read_to_string(dir.path().join("demo/@read.jwt")).unwrap();
    assert!(
        api.requests()[0].header("authorization")
            == Some(format!("Bearer {}", read.trim()).as_str())
    );
    for (status, code, words) in [
        (409, "epoch_closed", "demo is closed"),
        (404, "no_such_card", "card-1 is unknown"),
    ] {
        let api = StandIn::start(move |_, _| (status, problem(code, words)));
        let refused = write(&api, "plan");
        assert!(
            refused.contains(code) && refused.contains(words),
            "{refused}"
        );
        assert_eq!(api.requests().len(), 1);
    }
}

#[test]
fn card_show_interleaves_notes_by_sequence_and_keeps_json_separate() {
    let mut view = card_view(3, 0);
    view["detail"]["notes"] =
        json!([{"generation": 3, "note": "next step", "actor": "worker", "at": 120}]);
    view["detail"]["card_notes"] = json!([
        {"seq": 2, "note": "first", "actor": "planner", "at": 60},
        {"seq": 5, "note": "last", "actor": "observer", "at": 120},
    ]);
    view["history"] = json!([
        {"seq": 2, "at": 60, "actor": "planner", "verb": "card_note",
         "event": {"verb": "card_note", "card": "card-1", "note": "first"}},
        {"seq": 3, "at": 90, "actor": "runner", "verb": "start", "lane": "lane-a", "launch": "launch-1"},
        {"seq": 5, "at": 120, "actor": "observer", "verb": "card_note",
         "event": {"verb": "card_note", "card": "card-1", "note": "last"}},
        {"seq": 4, "at": 120, "actor": "worker", "verb": "note",
         "event": {"verb": "note", "card": "card-1", "generation": 3, "note": "next step"}},
    ]);
    let api = StandIn::start(move |_, _| (200, view.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let mut args = vec!["--epoch", "demo", "card", "show", "--card", "card-1"];
    let out = cm(&api.url, dir.path(), &args);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        "card-1 on lane-a: working\nno transitions recorded yet\n4 events in its history\n\
        1970-01-01 00:01 UTC planner (card note): first\n\
        1970-01-01 00:02 UTC worker (claim 3): next step\n\
        1970-01-01 00:02 UTC observer (card note): last\n"
    );
    args.push("--json");
    let out = cm(&api.url, dir.path(), &args);
    assert!(out.status.success(), "{:?}", text(&out));
    let shown: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(shown["detail"]["notes"].as_array().unwrap().len(), 1);
    assert_eq!(shown["detail"]["notes"][0]["note"], "next step");
    assert_eq!(shown["detail"]["card_notes"][1]["note"], "last");
    assert_eq!(shown["history"][2]["seq"], 5);
}

#[test]
fn a_worktree_note_reaches_its_claim_once() {
    let dir = tempfile::tempdir().unwrap();
    let (api, work, tokens, _) = direct_claimed(dir.path(), &[]);
    let out = cm(
        &api.url,
        &tokens,
        &[
            "note",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
            "--note",
            "keep both changes",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let notes: Vec<_> = api
        .requests()
        .into_iter()
        .filter(|req| req.path.ends_with("/notes"))
        .collect();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].method, "POST");
    assert_eq!(notes[0].path, "/v1/epochs/demo/claims/claim-1/notes");
    assert_eq!(notes[0].json(), json!({"note": "keep both changes"}));
}

#[test]
fn claim_note_help_points_to_card_note() {
    let out = cm_command().args(["note", "--help"]).output().unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stdout.contains("claim note for the card's next agent"),
        "{stdout}"
    );
    assert!(stdout.contains("cm card note"), "{stdout}");
}

/// The service writes `opened: []` on a write's event and leaves it out of a start's; the
/// generated type leaves an empty list out. Both read back as given: an absent key, a `null`
/// and `[]` are the same value (the smoke's card history, at fixer 7's first gate).
#[test]
fn a_card_history_with_an_empty_opened_list_reads() {
    let mut view = card_view(1, 0);
    view["history"] = json!([
        {"seq": 1, "at": 1, "actor": "t", "verb": "create", "opened": []},
        {"seq": 2, "at": 2, "actor": "t", "verb": "start", "lane": "lane-a", "launch": "launch-1"},
    ]);
    let api = StandIn::start(move |_, _| (200, view.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let args = [
        "--epoch", "demo", "--json", "card", "show", "--card", "card-1",
    ];
    let out = cm(&api.url, dir.path(), &args);
    assert!(out.status.success(), "{:?}", text(&out));
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "card", "show", "--card", "card-1"],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        "card-1 on lane-a: working\nno transitions recorded yet\n2 events in its history\n"
    );
}

/// Every force carries what its caller read of the card: a release, a ship, a resume and a
/// continue the lineage, generation and count of submissions, a cancel and a reset the lineage,
/// so one read before a restore, a new claim or a submit is refused stale and never applied.
#[test]
fn every_force_sends_what_it_read_of_the_card() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "admin", None);
    token(dir.path(), "demo", "read", None);
    let api = StandIn::start(|req, _| match req.method.as_str() {
        "GET" => (200, card_view(3, 2).to_string()),
        _ => (
            200,
            json!({"opened": [], "repeated": false, "receipt": {"card": "card-1", "kind": "forced",
                "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0}, "generation": 4,
                "state": {"kind": "planned"}}})
            .to_string(),
        ),
    });
    let read = json!({"lineage": "l-1", "generation": 3, "submissions": 2});
    for (form, more, sent) in [
        ("release", vec![], read.clone()),
        ("ship", vec!["--verdict", "accept"], read.clone()),
        (
            "cancel",
            vec!["--dependents", "drop"],
            json!({"lineage": "l-1"}),
        ),
        (
            "reset",
            vec!["--counter", "attempts"],
            json!({"lineage": "l-1"}),
        ),
        ("resume", vec![], read.clone()),
        ("continue", vec![], read.clone()),
    ] {
        let mut args = vec!["--epoch", "demo", "force", "--card", "card-1", form];
        args.extend(["--reason", "r"]);
        args.extend(more);
        let out = cm(&api.url, dir.path(), &args);
        assert!(out.status.success(), "{form}: {:?}", text(&out));
        let seen = api.requests();
        let (view, force) = (&seen[seen.len() - 2], &seen[seen.len() - 1]);
        assert_eq!(view.path, "/v1/epochs/demo/cards/card-1", "{form}");
        assert_eq!(force.path, "/v1/epochs/demo/cards/card-1/force", "{form}");
        let body = force.json();
        assert_eq!(body["form"], form, "{body}");
        assert_eq!(body["reason"], "r", "{body}");
        for (key, value) in sent.as_object().unwrap() {
            assert_eq!(&body[key], value, "{form}: {key} in {body}");
        }
        let unread = ["generation", "submissions"];
        if !sent.as_object().unwrap().contains_key("generation") {
            assert!(
                unread.iter().all(|k| body.get(k).is_none()),
                "{form}: {body}"
            );
        }
    }
}

#[test]
fn a_resume_and_a_continue_need_a_reason_and_print_the_apis_refusal() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "admin", None);
    token(dir.path(), "demo", "read", None);
    for (form, code) in [("resume", "not_stopped"), ("continue", "not_ready")] {
        let api = StandIn::start(move |req, _| match req.method.as_str() {
            "GET" => (200, card_view(3, 2).to_string()),
            _ => (409, problem(code, "card-1 can't go on")),
        });
        let args = ["--epoch", "demo", "force", "--card", "card-1", form];
        let out = cm(&api.url, dir.path(), &args);
        assert!(!out.status.success(), "{form}");
        assert!(text(&out).1.contains("--reason"), "{:?}", text(&out));
        assert!(api.requests().is_empty(), "{form}");

        let out = cm(
            &api.url,
            dir.path(),
            &[&args[..], &["--reason", "r"]].concat(),
        );
        assert!(!out.status.success(), "{form}");
        let said = text(&out).1;
        let refusal = format!("refused {code}: card-1 can't go on");
        assert!(said.contains(&refusal), "{said}");
        let sent = api.requests();
        assert_eq!(sent.len(), 2, "{form}");
        let admin = std::fs::read_to_string(dir.path().join("demo/@admin.jwt")).unwrap();
        assert_eq!(
            sent[1].header("authorization"),
            Some(format!("Bearer {}", admin.trim()).as_str())
        );
    }
}

/// A reset sends the counter its word names, so the operator can clear the conflict and
/// merge-fix counts that stop a card as well as its attempts, asks and rounds.
#[test]
fn a_reset_sends_the_counter_its_word_names() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "admin", None);
    token(dir.path(), "demo", "read", None);
    let api = StandIn::start(|req, _| match req.method.as_str() {
        "GET" => (200, card_view(3, 2).to_string()),
        _ => (
            200,
            json!({"opened": [], "repeated": false, "receipt": {"card": "card-1", "kind": "forced",
                "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0}, "generation": 4,
                "state": {"kind": "planned"}}})
            .to_string(),
        ),
    });
    for (word, sent) in [
        ("attempts", "attempts"),
        ("asks", "asks"),
        ("rounds", "rounds"),
        ("conflicts", "conflicts"),
        ("merge-fixes", "merge_fixes"),
    ] {
        let args = [
            "--epoch",
            "demo",
            "force",
            "--card",
            "card-1",
            "reset",
            "--reason",
            "r",
            "--counter",
            word,
        ];
        let out = cm(&api.url, dir.path(), &args);
        assert!(out.status.success(), "{word}: {:?}", text(&out));
        let seen = api.requests();
        let force = &seen[seen.len() - 1];
        assert_eq!(force.path, "/v1/epochs/demo/cards/card-1/force", "{word}");
        let body = force.json();
        assert_eq!(body["form"], "reset", "{word}: {body}");
        assert_eq!(body["counter"], sent, "{word}: {body}");
    }
}

/// A packet fault names one claim by its epoch, card and generation, the lineage it was read
/// in and its packet's hash, and never by a claim id no view shows.
#[test]
fn a_packet_fault_names_its_claim_by_card_and_generation() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "admin", None);
    let api = StandIn::start(|_, _| {
        (
            200,
            json!({"bugs": ["cmrn:demo:card/fault~1"], "claims": [], "repeated": false})
                .to_string(),
        )
    });
    let hash = sha256("Do the work.\n");
    let claim = format!("demo/card-1/3/l-1/{hash}");
    let report = |claim: &str| {
        cm(
            &api.url,
            dir.path(),
            &[
                "--epoch", "demo", "taint", "report", "--reason", "r", "--claim", claim,
            ],
        )
    };
    let out = report(&claim);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        api.requests()[0].json()["selector"],
        json!({"by": "claim", "epoch": "demo", "card": "card-1", "generation": 3,
            "lineage": "l-1", "packet": hash})
    );
    for bad in [
        format!("demo/claim-1/l-1/{hash}"),
        format!("demo/card-1/three/l-1/{hash}"),
    ] {
        let out = report(&bad);
        assert!(!out.status.success(), "{bad}: {:?}", text(&out));
    }
    assert_eq!(api.requests().len(), 1);
}

/// Ruling 111: `cm packet`'s plain form is the bytes the claim stored, so a saved copy hashes
/// to the claim's hash. No line ending is added, whatever the packet ends with.
#[test]
fn a_plain_packet_is_the_stored_bytes_and_nothing_more() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    for stored in ["Do the work.\n", "No line ending", "Two endings.\n\n", ""] {
        let reply = json!({"packet": stored, "hash": sha256(stored), "pins": []});
        let api = StandIn::start(move |_, _| (200, reply.to_string()));
        let args = [
            "--epoch",
            "demo",
            "packet",
            "--card",
            "card-1",
            "--generation",
            "1",
        ];
        let out = cm(&api.url, dir.path(), &args);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(out.stdout, stored.as_bytes(), "{stored:?}");
        let out = cm(&api.url, dir.path(), &[&args[..], &["--json"]].concat());
        let read: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(read["packet"], stored);
        assert_eq!(
            api.requests()[0].path,
            "/v1/epochs/demo/cards/card-1/claims/1/packet"
        );
    }
}
