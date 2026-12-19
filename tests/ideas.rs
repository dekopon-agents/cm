//! Idea commands against a scratch origin and a stand-in API.

#![allow(clippy::disallowed_methods)]

mod common;

use common::*;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Output;

fn register(api: &StandIn, dir: &Path, args: &[&str]) -> Output {
    cm_command()
        .current_dir(dir.join("work"))
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", dir)
        .args(["--epoch", "demo", "idea", "register", "--at", "HEAD"])
        .args(args)
        .output()
        .unwrap()
}

fn accepted(req: &Request) -> (u16, String) {
    assert_eq!(req.method, "PUT");
    assert!(req.header("authorization").is_some());
    (
        200,
        json!({"reference": req.path, "hash": req.json()["hash"]}).to_string(),
    )
}

const FILE: &str = "IDEA-0001-some-slug.md";
const ONE: &str = "+++
id = 'IDEA-0001'
title = 'Map tiles'
summary = 'Draw a map'
maturity = 'build'
sources = ['Sketch']
depends_on = []
+++
More here.
";
const TWO: &str = "+++
id = 'IDEA-0002'
title = 'Map key'
summary = 'Label the tiles'
maturity = 'build'
sources = ['Sketch']
depends_on = ['IDEA-0001']
+++";
const THREE: &str = "+++
id = 'IDEA-0003'
title = 'Tile names'
summary = 'Give every tile a name'
maturity = 'folded'
sources = ['Sketch']
depends_on = []
into = 'IDEA-0002'
+++";

#[test]
fn register_uses_the_committed_header_and_keeps_the_single_file_flags() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[(FILE, ONE)]);
    std::fs::write(work.join(FILE), TWO).unwrap();
    token(dir.path(), "demo", "plan", None);
    let api = StandIn::start(|req, _| {
        if req.path.ends_with("0009") {
            return (400, problem("bad_idea", "id differs from the path"));
        }
        accepted(req)
    });
    for args in [&[FILE][..], &["--file", FILE, "--json"]] {
        let out = register(&api, dir.path(), args);
        assert!(out.status.success(), "{:?}", text(&out));
    }
    let requests = api.requests();
    assert_eq!(requests.len(), 2);
    for req in requests {
        assert_eq!(req.path, "/v1/ideas/IDEA-0001");
        assert_eq!(req.json()["path"], FILE);
        assert_eq!(req.json()["commit"], sh(&work, &["rev-parse", "HEAD"]));
        assert_eq!(req.json()["text"], ONE);
    }
    let out = register(&api, dir.path(), &["--file", FILE, "--idea", "IDEA-0009"]);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("bad_idea: id differs from the path"));
    assert_eq!(api.requests()[2].path, "/v1/ideas/IDEA-0009");
}

#[test]
fn register_visits_dependencies_and_fold_targets_first() {
    let dir = tempfile::tempdir().unwrap();
    repository(dir.path(), &[("a", TWO), ("b", THREE), ("c", ONE)]);
    token(dir.path(), "demo", "plan", None);
    let api = StandIn::start(|req, _| accepted(req));
    for files in [["a", "b", "c"], ["b", "a", "c"]] {
        let out = register(&api, dir.path(), &files);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(text(&out).0.lines().count(), 3);
    }
    assert_eq!(api.requests().len(), 6);
    for batch in api.requests().chunks(3) {
        assert_eq!(
            batch.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            [
                "/v1/ideas/IDEA-0001",
                "/v1/ideas/IDEA-0002",
                "/v1/ideas/IDEA-0003"
            ]
        );
    }
}

#[test]
fn register_refuses_cycles_and_invalid_batches_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    repository(
        dir.path(),
        &[
            (
                "a",
                "+++\nid = 'IDEA-0001'\ndepends_on = ['IDEA-0002']\n+++",
            ),
            ("b", TWO),
            ("c", THREE),
            (
                "d",
                "+++\nid = 'IDEA-0002'\ndepends_on = ['IDEA-0003']\n+++",
            ),
            ("missing", "+++\ntitle = 'Map'\n+++"),
            ("unclosed", "+++\nid = 'IDEA-0004'\n"),
        ],
    );
    token(dir.path(), "demo", "plan", None);
    let api = StandIn::start(|req, _| accepted(req));
    for files in [["a", "b"], ["c", "d"]] {
        let out = register(&api, dir.path(), &files);
        let err = text(&out).1;
        assert!(
            !out.status.success() && err.contains("cycle") && err.contains("IDEA-0002"),
            "{err}"
        );
    }
    let out = register(&api, dir.path(), &["b", "d", "missing", "unclosed"]);
    let err = text(&out).1;
    assert!(
        err.contains("both name IDEA-0002")
            && err.contains("missing:")
            && err.contains("unclosed:"),
        "{err}"
    );
    for args in [
        &[][..],
        &["--file", "a", "b"],
        &["--idea", "IDEA-0001", "a", "b"],
    ] {
        assert!(!register(&api, dir.path(), args).status.success());
    }
    assert!(api.requests().is_empty());
}

#[test]
fn register_stops_at_the_first_refusal_and_names_confirmed_ideas() {
    let dir = tempfile::tempdir().unwrap();
    repository(dir.path(), &[("a", ONE), ("ideas/b.md", TWO), ("c", THREE)]);
    token(dir.path(), "demo", "plan", None);
    let api = StandIn::start(|req, n| match n {
        1 => (409, problem("idea_in_use", "a live card still needs it")),
        _ => accepted(req),
    });
    let out = register(&api, dir.path(), &["a", "ideas/b.md", "c"]);
    assert!(!out.status.success());
    let err = text(&out).1;
    assert!(
        err.contains("ideas/b.md: refused idea_in_use: a live card still needs it"),
        "{err}"
    );
    assert!(err.contains("already registered: IDEA-0001"), "{err}");
    assert_eq!(api.requests().len(), 2);
}

#[test]
fn register_leaves_external_targets_to_the_api_and_stops_on_a_lost_reply() {
    let dir = tempfile::tempdir().unwrap();
    repository(dir.path(), &[("b", TWO), ("c", THREE)]);
    token(dir.path(), "demo", "plan", None);
    let api = StandIn::start_with(|req, n| match n {
        0 => Reply::Disconnect,
        _ => accepted(req).into(),
    });
    let args = ["--json", "c", "b"];
    let out = register(&api, dir.path(), &args);
    assert!(!out.status.success());
    let err = text(&out).1;
    assert!(
        err.contains("b:") && err.contains("already registered: none"),
        "{err}"
    );
    assert_eq!(api.requests().len(), 1);
    let retry = register(&api, dir.path(), &args);
    assert!(retry.status.success(), "{:?}", text(&retry));
    let result: Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(result["registered"][0]["reference"], "/v1/ideas/IDEA-0002");
    assert_eq!(result["registered"][1]["reference"], "/v1/ideas/IDEA-0003");
    assert_eq!(api.requests()[0].json(), api.requests()[1].json());
}

fn idea(id: &str, maturity: Value) -> Value {
    json!({"idea": format!("IDEA-{id}"), "title": "Map tiles", "summary": "Zoom | pan",
        "maturity": maturity, "newest": {"commit":"abc", "path":format!("ideas/{id}-map.md"), "by":"robot", "at":120},
        "cards":[]})
}

fn read(api: &StandIn, dir: &Path, args: &[&str]) -> (String, String) {
    let mut command = vec!["--epoch", "demo", "idea"];
    command.extend_from_slice(args);
    let out = cm(&api.url, dir, &command);
    assert!(out.status.success(), "{:?}", text(&out));
    text(&out)
}

#[test]
fn list_filters_live_cards_across_epochs_and_returns_the_api_json() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let mut idle = idea("0001", json!({"kind":"build"}));
    idle["cards"] = json!([{"epoch":"old","card":"grid","state":"shipped"},
        {"epoch":"demo","card":"pan","state":"cancelled"}]);
    let mut lines = vec![idle];
    for (id, state) in [
        ("0002", "working"),
        ("0003", "planned"),
        ("0004", "submitted"),
    ] {
        let mut line = idea(id, json!({"kind":"build"}));
        line["cards"] = json!([{"epoch":"other","card":"pan","state":state}]);
        lines.push(line);
    }
    let answer = json!({"ideas": lines});
    let body = answer.to_string();
    let api = StandIn::start(move |req, _| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/ideas?maturity=build");
        assert!(req.header("authorization").is_some());
        (200, body.clone())
    });
    let list = |flag| read(&api, dir.path(), &["list", "--maturity", "build", flag]).0;
    assert_eq!(
        list("--without-live-card"),
        "IDEA-0001 build Map tiles (0 live)\n"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&list("--json")).unwrap(),
        answer
    );
}

#[test]
fn list_prints_no_lines_for_an_empty_selection() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let api = StandIn::start(|_, _| (200, r#"{"ideas":[]}"#));
    assert_eq!(read(&api, dir.path(), &["list"]).0, "");
    assert_eq!(
        read(&api, dir.path(), &["list", "--json"]).0,
        "{\"ideas\":[]}\n"
    );
}

#[test]
fn show_includes_fields_each_revision_and_every_card() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let mut line = idea("0001", json!({"kind":"waiting","waits_for":"More tiles"}));
    line["cards"] = json!([{"epoch":"old","card":"grid","state":"shipped"},
        {"epoch":"demo","card":"pan","state":"working"}]);
    let view =
        json!({"line":line, "revisions":[{"commit":"def","path":"first.md"},line["newest"]]});
    let api = StandIn::start(move |req, _| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/ideas/IDEA-0001");
        (200, view.to_string())
    });
    let out = read(&api, dir.path(), &["show", "IDEA-0001"]).0;
    assert_eq!(
        out,
        "IDEA-0001 waiting Map tiles (1 live)
summary: Zoom | pan
waits_for: More tiles
revisions:
  def first.md by - at -
  abc ideas/0001-map.md by robot at 1970-01-01 00:02 UTC
cards:
  old/grid shipped
  demo/pan working
"
    );
}

#[test]
fn standing_is_repeatable_sorted_and_escapes_table_cells() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let mut captured = idea("0008", json!({"kind":"captured"}));
    captured["newest"]["path"] = json!("ideas/new map|key.md");
    let answer = json!({"ideas":[
        captured,
        idea("0005", json!({"kind":"folded", "into":"IDEA-0001"})),
        idea("0003", json!({"kind":"build"})),
        idea("0002", json!({"kind":"waiting","waits_for":"Rain | snow"})),
        idea("0001", json!({"kind":"build"})),
        idea("0004", json!({"kind":"finished"})),
        idea("0006", json!({"kind":"dropped","reason":"Duplicate"})),
        {"idea":"IDEA-0007","newest":{"commit":"abc","path":"old.md"},"cards":[]}
    ]});
    let api = StandIn::start(move |req, _| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/ideas");
        (200, answer.to_string())
    });
    let (page, err) = read(&api, dir.path(), &["standing"]);
    assert_eq!(page, read(&api, dir.path(), &["standing"]).0);
    assert!(err.contains("IDEA-0007"));
    assert!(
        read(&api, dir.path(), &["list"])
            .0
            .contains("IDEA-0007 - - (0 live)")
    );
    assert_eq!(
        page,
        r#"Generated by `cm idea standing`. Do not edit by hand.

## build (2)

| Idea | Summary |
| --- | --- |
| [0001](0001-map.md) | Zoom \| pan |
| [0003](0003-map.md) | Zoom \| pan |

## waiting (1)

| Idea | Summary |
| --- | --- |
| [0002](0002-map.md) | Zoom \| pan — Rain \| snow |

## captured (1)

| Idea | Summary |
| --- | --- |
| [0008](new%20map%7Ckey.md) | Zoom \| pan |

## finished (1)

| Idea | Summary |
| --- | --- |
| [0004](0004-map.md) | Zoom \| pan |

## folded (1)

| Idea | Summary |
| --- | --- |
| [0005](0005-map.md) → 0001 | Zoom \| pan |

## dropped (1)

| Idea | Summary |
| --- | --- |
| [0006](0006-map.md) | Zoom \| pan — Duplicate |
"#
    );
}
