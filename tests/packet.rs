//! Rebuild a past claim with local files. The API alone knows how to compile the packet.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::Path;
use std::process::Output;

use common::{StandIn, cm_command, problem, sha256, text, token};
use serde_json::{Value, json};

const ROUTE: &str = "/v1/epochs/demo/cards/fix-index/claims/2/packet/rebuild";
const RULE: &str = "rule/review=review.md";
const GENERATION: &[&str] = &["--generation", "2"];

fn packet(api: &StandIn, dir: &Path, args: &[&str]) -> Output {
    cm_command()
        .current_dir(dir)
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", dir)
        .args(["--epoch", "demo", "packet", "--card", "fix-index"])
        .args(args)
        .output()
        .unwrap()
}

fn inputs() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    std::fs::write(dir.path().join("review.md"), "Check Δ.\r\n").unwrap();
    dir
}

#[test]
fn packet_with_sends_only_the_named_files_and_prints_the_api_bytes() {
    let dir = inputs();
    std::fs::write(dir.path().join("more=notes"), "Two\nlines").unwrap();
    let rule = json!({"kind":"rule","id":"review","text":"Check Δ.\r\n"});
    for (files, replacements) in [
        (vec![RULE], json!([rule])),
        (
            vec![RULE, "rule/style=more=notes"],
            json!([rule, {"kind":"rule","id":"style","text":"Two\nlines"}]),
        ),
        (
            vec!["skill/Read=more=notes"],
            json!([{"kind":"skill","id":"Read","text":"Two\nlines"}]),
        ),
        (
            vec!["template/page=review.md"],
            json!([{"kind":"template","id":"page","text":"Check Δ.\r\n"}]),
        ),
    ] {
        let reply = json!({"packet":"From the API\n\nNo final newline","pins":[],
            "parts":["From the API\n\n","No final newline"]});
        let api = StandIn::start(move |_, _| (200, reply.to_string()));
        let mut args = GENERATION.to_vec();
        for file in files {
            args.extend(["--with", file]);
        }
        let out = packet(&api, dir.path(), &args);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(out.stdout, b"From the API\n\nNo final newline");
        let seen = api.requests();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, "POST");
        assert_eq!(seen[0].path, ROUTE);
        assert_eq!(seen[0].json(), json!({"replacements":replacements}));
        let read = std::fs::read_to_string(dir.path().join("demo/@read.jwt")).unwrap();
        assert!(seen[0].header("authorization").unwrap() == format!("Bearer {}", read.trim()));
    }
}

#[test]
fn packet_with_json_keeps_the_answer_and_forwards_the_holders_claim() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "work", Some("check"));
    std::fs::write(dir.path().join("review.md"), "Try it.").unwrap();
    let args = [
        GENERATION,
        &[
            "--lane",
            "check",
            "--claim",
            "claim-7",
            "--json",
            "--with",
            RULE,
            "--with",
            "skill/review=review.md",
        ],
    ]
    .concat();
    let mut reply = json!({"packet":"one\ntwo","hash":sha256("one\ntwo"),
        "pins":[{"reference":"rule/review@rev","hash":"01"}]});
    for parts in [None, Some(json!(["one\n", "two"]))] {
        if let Some(parts) = parts {
            reply["parts"] = parts;
        }
        let answer = reply.to_string();
        let api = StandIn::start(move |_, _| (200, answer.clone()));
        let out = packet(&api, dir.path(), &args);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap(), reply);
        let seen = api.requests();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, format!("{ROUTE}?claim=claim-7"));
    }
}

fn refused(out: Output, why: &str) {
    let (stdout, stderr) = text(&out);
    assert!(!out.status.success(), "{stdout}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains(why), "expected {why:?} in {stderr:?}");
}

#[test]
fn packet_with_refuses_bad_inputs_before_any_request() {
    let dir = inputs();
    let api = StandIn::start(|_, _| (200, r#"{"packet":"unexpected","pins":[]}"#));
    refused(
        packet(&api, dir.path(), &["--with", RULE]),
        "--generation <GENERATION>",
    );
    std::fs::write(dir.path().join("binary"), [0xff]).unwrap();
    let args = [GENERATION, &["--with", RULE]].concat();
    for (file, why) in [
        (RULE, "give each name only once"),
        ("rule/Review=review.md", "give each name only once"),
        ("idea/name=review.md", "the kind is template, rule or skill"),
        ("rule/name", "<kind>/<id>=<path>"),
        ("rule/name=", "<kind>/<id>=<path>"),
        ("rule/bad/id=review.md", "is not an id"),
        ("skill/test=absent", "absent: No such file"),
        ("skill/test=binary", "UTF-8"),
    ] {
        refused(
            packet(&api, dir.path(), &[&args[..], &["--with", file]].concat()),
            why,
        );
    }
    let combined = [
        &args[..],
        &[
            "--with",
            RULE,
            "--with",
            "skill/test=absent",
            "--with",
            "rule/style=binary",
        ],
    ]
    .concat();
    let errors = packet(&api, dir.path(), &combined);
    assert!(text(&errors).1.contains("give each name only once"));
    assert!(text(&errors).1.contains("absent: No such file"));
    refused(errors, "UTF-8");
    assert!(api.requests().is_empty());
}

#[test]
fn packet_with_bounds_the_whole_request_including_json() {
    let dir = inputs();
    let api = StandIn::start(|_, _| (200, r#"{"pins":[]}"#));
    let args = [
        GENERATION,
        &["--with", RULE, "--with", "rule/style=review.md"],
    ]
    .concat();
    for size in [512 * 1024, 512 * 1024 + 1] {
        std::fs::write(dir.path().join("review.md"), vec![b'a'; size]).unwrap();
        refused(packet(&api, dir.path(), &args), "1 MiB");
    }
    assert!(api.requests().is_empty());
}

#[test]
fn packet_with_reports_each_refusal_without_a_fallback() {
    let dir = inputs();
    for (status, code, sentence) in [
        (
            410,
            "history_unavailable",
            "The claim's events were pruned.",
        ),
        (404, "unregistered", "Revision rule/style@abc is missing."),
        (409, "other_packet", "The packet compiler changed."),
        (
            400,
            "bad_request",
            "No rule/review. Available: rule/style, skill/read, template/page.",
        ),
        (404, "no_path", "No such route."),
    ] {
        let api = StandIn::start(move |_, _| (status, problem(code, sentence)));
        for format in [&[][..], &["--json"]] {
            let args = [GENERATION, &["--with", RULE], format].concat();
            let out = packet(&api, dir.path(), &args);
            if code == "no_path" {
                assert!(text(&out).1.contains("API is too old for cm packet --with"));
            }
            refused(out, &format!("{code}: {sentence}"));
        }
        assert_eq!(api.requests().len(), 2);
    }
}

#[test]
fn packet_with_never_prints_a_partial_or_unrecognized_reply() {
    let dir = inputs();
    for (reply, why) in [
        (
            json!({"parts":["fragment"],"pins":[]}),
            "missing packet text",
        ),
        (json!({"packet":"text","pins":[],"extra":1}), "extra"),
    ] {
        let api = StandIn::start(move |_, _| (200, reply.to_string()));
        for format in [&[][..], &["--json"]] {
            let args = [GENERATION, &["--with", RULE], format].concat();
            refused(packet(&api, dir.path(), &args), why);
        }
    }
}

#[test]
fn packet_help_shows_a_rebuild() {
    let out = cm_command().args(["packet", "--help"]).output().unwrap();
    assert!(out.status.success());
    assert!(
        text(&out)
            .0
            .contains("cm packet --card fix-index --generation 2 --with rule/review=review.md")
    );
}
