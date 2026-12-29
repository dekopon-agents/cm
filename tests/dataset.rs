#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::path::Path;
use std::process::Output;

use common::{StandIn, cm_command, problem, sha256, text, token, tool};
use serde_json::{Value, json};

const ROUTE: &str = "/v1/epochs/demo/dataset/gates";

fn row(seq: u64, pull: u64) -> Value {
    json!({
        "card":format!("item-{pull}"), "line":"item", "version":0,
        "gate":"create", "number":0, "seq":seq, "at":123,
        "file":{"reference":"file","hash":"abc"}, "features":{"size":1.25}, "cost_usd":0.0,
        "predictions":[],
        "outcome":{"finished":true, "built":true, "owns_pull":true, "forced":false,
            "pull":format!("https://example.org/team/project/pull/{pull}"),
            "input_tokens":8, "cached_input_tokens":3, "output_tokens":4, "round1_refused":false}
    })
}

fn page(rows: Vec<Value>, next: Option<&str>) -> (u16, String) {
    let mut page = json!({"schema":2, "lineage":"first", "as_of":42, "feature_version":3,
        "feature_names":["size","kind:"], "rows":rows});
    if let Some(next) = next {
        page["next"] = json!(next);
    }
    (200, page.to_string())
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    tool(
        dir.path(),
        "gh",
        r#"
echo "$3" >> calls
case "$3" in
  */1) echo '{"additions":7,"deletions":4}' ;;
  */2) echo 'rate limited' >&2; exit 1 ;;
  */3) echo 'access denied' >&2; exit 1 ;;
  *) exit 2 ;;
esac"#,
    );
    dir
}

fn export(dir: &Path, api: &StandIn, file: &str, args: &[&str]) -> Output {
    cm_command()
        .current_dir(dir)
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", dir)
        .env("PATH", dir)
        .args(["--epoch", "demo", "dataset", "export", "--out", file])
        .args(args)
        .output()
        .unwrap()
}

fn rows(body: &str) -> Vec<Value> {
    body.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn three_pages_and_one_lookup_per_owned_pull() {
    let dir = fixture();
    let root = dir.path();
    let mut gates = vec![
        row(1, 1),
        row(2, 2),
        row(3, 3),
        row(4, 4),
        row(5, 1),
        row(6, 2),
    ];
    gates[2]["outcome"]["finished"] = json!(false);
    gates[3]["outcome"]["owns_pull"] = json!(false);
    for gate in &mut gates[4..] {
        gate["gate"] = json!("round");
        gate["number"] = json!(1);
    }
    let sent = gates.clone();
    let api = StandIn::start(move |_, n| match n {
        0 => page(sent[..2].to_vec(), Some("a")),
        1 => page(sent[2..4].to_vec(), Some("b")),
        _ => page(sent[4..].to_vec(), None),
    });
    let out = export(root, &api, "gates", &["--json"]);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        stderr,
        "cm: pull size unavailable for https://example.org/team/project/pull/2: gh pr view: rate limited\n"
    );
    let requests = api.requests();
    assert_eq!(requests.len(), 3);
    for req in &requests {
        assert_eq!(req.method, "GET");
        assert!(req.header("authorization").is_some());
    }
    assert_eq!(requests[0].path, ROUTE);
    for (req, cursor) in requests[1..].iter().zip(["a", "b"]) {
        assert_eq!(
            req.path,
            format!("{ROUTE}?after={cursor}&as_of=42&lineage=first")
        );
    }

    let file = fs::read_to_string(root.join("gates")).unwrap();
    let (header, body) = file.split_once('\n').unwrap();
    assert!(body.ends_with('\n'));
    let digest = sha256(body);
    assert_eq!(
        serde_json::from_str::<Value>(header).unwrap(),
        json!({
            "schema":2,"epoch":"demo","lineage":"first","as_of":42,
            "feature_version":3,"feature_names":["size","kind:"],"rows":6,"sha256":digest
        })
    );
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap(),
        json!({"rows":6,"as_of":42,"sha256":digest,"missing_sizes":1})
    );
    gates[0]["outcome"]["changed_lines"] = json!(11);
    gates[4]["outcome"]["changed_lines"] = json!(11);
    assert_eq!(rows(body), gates);
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        "https://example.org/team/project/pull/1\nhttps://example.org/team/project/pull/2\n"
    );
}

#[test]
fn only_the_first_failed_lookup_is_reported_across_pages() {
    let dir = fixture();
    let root = dir.path();
    let api = StandIn::start(|_, n| match n {
        0 => page(vec![row(1, 3)], Some("a")),
        _ => page(vec![row(2, 2)], None),
    });
    let out = export(root, &api, "gates", &[]);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        stderr,
        "cm: pull size unavailable for https://example.org/team/project/pull/3: gh pr view: access denied\n"
    );
    let file = fs::read_to_string(root.join("gates")).unwrap();
    let (_, body) = file.split_once('\n').unwrap();
    assert_eq!(rows(body), [row(1, 3), row(2, 2)]);
    assert_eq!(
        stdout,
        format!("as_of=42 missing_sizes=2 rows=2 sha256={}\n", sha256(body))
    );
}

#[test]
fn sizes_retries_only_the_missing_pull() {
    let dir = fixture();
    let root = dir.path();
    let api = StandIn::start(|_, _| page(vec![row(1, 1), row(2, 2)], None));
    let first = export(root, &api, "first", &[]);
    assert!(first.status.success(), "{:?}", text(&first));
    let retry = export(root, &api, "retry", &["--sizes", "first"]);
    assert!(retry.status.success(), "{:?}", text(&retry));
    assert!(text(&retry).1.contains("pull/2: gh pr view: rate limited"));
    tool(
        root,
        "gh",
        r#"echo "$3" >> retried
echo '{"additions":0,"deletions":0}'"#,
    );
    let out = export(root, &api, "second", &["--sizes", "first", "--as-of", "42"]);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(api.requests()[2].path, format!("{ROUTE}?as_of=42"));
    let cached = export(root, &api, "cached", &["--sizes", "second"]);
    assert!(cached.status.success(), "{:?}", text(&cached));
    assert_eq!(
        fs::read_to_string(root.join("retried")).unwrap(),
        "https://example.org/team/project/pull/2\n"
    );
    let file = fs::read_to_string(root.join("second")).unwrap();
    let (_, body) = file.split_once('\n').unwrap();
    assert_eq!(rows(body)[0]["outcome"]["changed_lines"], 11);
    assert_eq!(rows(body)[1]["outcome"]["changed_lines"], 0);
    assert_eq!(
        stdout,
        format!("as_of=42 missing_sizes=0 rows=2 sha256={}\n", sha256(body))
    );
    assert_eq!(text(&cached), (stdout, String::new()));
}

#[test]
fn bad_pages_leave_no_file() {
    let dir = fixture();
    let (_, last) = page(vec![], None);
    for (status, body, why) in [
        (
            409,
            problem("history_unavailable", "History changed."),
            "History changed. Start a new export.",
        ),
        (503, problem("store", "store down"), "store down"),
        (200, last.replace("first", "restored"), "lineage"),
        (200, last.replace("42", "43"), "as_of"),
        (200, last.replace("size", "width"), "schema"),
        (200, page(vec![], Some("a")).1, "repeated cursor"),
    ] {
        let api = StandIn::start(move |_, n| match n {
            0 => page(vec![row(1, 1)], Some("a")),
            1 => (status, body.clone()),
            _ => page(vec![], None),
        });
        let out = export(dir.path(), &api, "gates", &[]);
        let (_, stderr) = text(&out);
        assert!(!out.status.success() && stderr.contains(why), "{stderr}");
        assert!(!dir.path().join("gates").exists());
    }
}

#[test]
fn existing_output_and_publication_race() {
    let dir = fixture();
    let output = dir.path().join("gates");
    let other = output.clone();
    let api = StandIn::start(move |_, _| {
        fs::write(&other, "raced").unwrap();
        page(vec![], None)
    });
    fs::write(&output, "keep").unwrap();
    let out = export(dir.path(), &api, "gates", &[]);
    assert!(!out.status.success() && text(&out).1.contains("already exists"));
    assert!(api.requests().is_empty());
    assert_eq!(fs::read_to_string(&output).unwrap(), "keep");
    fs::remove_file(&output).unwrap();
    let out = export(dir.path(), &api, "gates", &[]);
    assert!(!out.status.success() && text(&out).1.contains("exists"));
    assert_eq!(fs::read_to_string(&output).unwrap(), "raced");
}

#[test]
fn help_and_missing_route() {
    for args in [
        vec!["--help"],
        vec!["dataset", "--help"],
        vec!["dataset", "export", "--help"],
    ] {
        let out = cm_command().args(&args).output().unwrap();
        let (help, _) = text(&out);
        assert!(out.status.success() && help.contains("dataset"));
        if args.len() > 1 {
            assert!(help.contains("cm --epoch demo dataset export --out gates.ndjson"));
            assert!(help.contains("One gh lookup"));
        }
    }
    let dir = fixture();
    let api = StandIn::start(|_, _| (404, problem("no_path", "No such route.")));
    let out = export(dir.path(), &api, "gates", &[]);
    assert!(!out.status.success() && text(&out).1.contains("No such route. Upgrade the API"));
    assert!(!dir.path().join("gates").exists());
}

#[test]
fn empty_export_hashes_zero_bytes() {
    let dir = fixture();
    let api = StandIn::start(|_, _| page(vec![], None));
    let out = export(dir.path(), &api, "gates", &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    let header = rows(&fs::read_to_string(dir.path().join("gates")).unwrap());
    assert_eq!(header.len(), 1);
    assert_eq!(header[0]["rows"], 0);
    assert_eq!(header[0]["sha256"], sha256(""));
}

#[test]
fn damaged_sizes_are_refused_before_export() {
    let dir = fixture();
    let root = dir.path();
    let api = StandIn::start(|_, _| page(vec![row(1, 1)], None));
    let out = export(root, &api, "first", &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    let file = fs::read_to_string(root.join("first")).unwrap();
    for (damaged, cause) in [
        (file.replace("changed_lines", "typo"), "typo"),
        (
            file.replace("changed_lines\":11", "changed_lines\":17"),
            "sha256 mismatch",
        ),
    ] {
        fs::write(root.join("first"), damaged).unwrap();
        let out = export(root, &api, "second", &["--sizes", "first"]);
        let (_, stderr) = text(&out);
        assert!(!out.status.success() && stderr.contains(cause), "{stderr}");
        assert!(!root.join("second").exists());
    }
    assert_eq!(api.requests().len(), 1);
}
