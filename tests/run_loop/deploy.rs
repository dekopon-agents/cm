//! The deploy of a ready release: the same `gh` as the release's, answering for the deploy
//! repository too, with Argo CD and the gateway's check transport on the stand-in. The check
//! transport checks the signature, headers and body as the gateway does. A failed live check
//! puts back the release before it, v0.122.0 on chart 1.4.0 and the old digest.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use sha2::{Digest, Sha256};

use super::*;

#[path = "deploy_config.rs"]
mod config;
#[path = "release_each.rs"]
pub(super) mod each;
#[path = "floor_wait.rs"]
mod floor_wait;
#[path = "deploy_raise.rs"]
mod raise;

const DEPLOY: &str = "example-org/example-deploy";
const BRANCH: &str = "pins/example-0.123.0";

const SCHEMA: &str = "crates/dekopon-gatewayd/store-schema";
const CARD: &str = "deploy-dekopon.v0.123.0-stays-up-across-a-schema-move";
const IMAGE: &str = "ghcr.io/example-org/example-app:v0.123.0";
const SECRET: &str = "s3cret";
const TEXT: &str = "deploy check: answer with one word";
const LIVE_SECONDS: u64 = 30 * 60;
/// What the line of a deploy that merged and then failed ends with.
const UNTIL: &str =
    "Nothing more is deployed until [release.dekopon.deploy] says past = \"0.123.0\".";

fn digest(n: u8) -> String {
    format!("sha256:{}", format!("{n:02x}").repeat(32))
}

/// The pinned digest, and the one the old pods run.
fn new() -> String {
    digest(0xdd)
}

fn old() -> String {
    digest(0x0d)
}

/// How the check transport answers a request it verified.
enum Turn {
    Refused(u16),
    Answered,
    /// `200` with `outcome` answered and an `errorType` beside it.
    AnsweredWithError,
    Failed,
    Busy,
    Never,
    /// A `307` to another URL.
    Moved(String),
}

/// How Argo CD fails every read.
#[derive(Clone, Copy)]
enum Fault {
    /// The connection drops with no answer.
    Silent,
    Refused(u16),
}

/// What Argo CD shows, and what it was asked to do.
#[derive(Clone)]
struct Argo {
    parent: Value,
    /// The parent once refreshed, if that changes it.
    refreshed: Option<Value>,
    app: Value,
    /// `null` when the resource tree cannot be read.
    tree: Value,
    /// Another origin every application read is redirected to.
    moved: Option<String>,
    fault: Option<Fault>,
}

struct Scene {
    argo: Arc<Mutex<Argo>>,
    endings: Arc<Mutex<Vec<Value>>>,
    turns: Arc<Mutex<VecDeque<Turn>>>,
    /// What the app answers `/health/<core>` with the right header: none is no answer at all.
    health: Arc<Mutex<Option<(u16, Value)>>>,
}

fn parent(revision: &str) -> Value {
    json!({"metadata": {"name": "example-parent"},
        "spec": {"source": {"repoURL": "https://git.example.net/deploy.git", "path": "apps",
            "targetRevision": "main"}},
        "status": {"sync": {"status": "Synced", "revision": revision},
            "health": {"status": "Healthy"}}})
}

/// The deployed app: the spec names chart 1.4.1, the operation `op_chart`.
fn app(sync: &str, revision: &str, health: &str, phase: &str, op_chart: &str) -> Value {
    app_on("1.4.1", sync, revision, health, phase, op_chart)
}

/// The deployed app, its spec naming chart `spec_chart`.
fn app_on(
    spec_chart: &str,
    sync: &str,
    revision: &str,
    health: &str,
    phase: &str,
    op_chart: &str,
) -> Value {
    let sources = |chart: &str| {
        json!([
            {"repoURL": "https://charts.example.net", "chart": "example-app",
                "targetRevision": chart, "helm": {"valueFiles": ["$values/example.yaml"]}},
            {"repoURL": "https://git.example.net/deploy.git", "targetRevision": "main",
                "ref": "values"}
        ])
    };
    json!({"metadata": {"name": "example"},
        "spec": {"sources": sources(spec_chart)},
        "status": {
            "sync": {"status": sync, "revisions": [op_chart, revision]},
            "health": {"status": health},
            "operationState": {"phase": phase, "message": "one or more objects failed to apply",
                "retryCount": 3,
                "operation": {"sync": {"revisions": [op_chart, revision],
                    "sources": sources(op_chart)}}}}})
}

fn deployed(merge: &str) -> Value {
    app("Synced", merge, "Healthy", "Succeeded", "1.4.1")
}

fn tree(digest: &str, init: &str) -> Value {
    json!({"nodes": [
        {"kind": "Deployment", "name": "example-app", "group": "apps"},
        {"kind": "Pod", "name": "example-app-7c9d", "health":{"status":"Healthy"}, "images": [
            format!("ghcr.io/example-org/example-app@{init}"),
            format!("ghcr.io/example-org/example-app@{digest}")]}
    ]})
}

/// Argo with the previous release, v0.122.0, back at `merge`: chart 1.4.0 and the old digest.
fn put_back(merge: &str) -> Argo {
    Argo {
        parent: parent(merge),
        refreshed: None,
        app: app_on("1.4.0", "Synced", merge, "Healthy", "Succeeded", "1.4.0"),
        tree: tree(&old(), &old()),
        moved: None,
        fault: None,
    }
}

/// Argo with everything deployed at `merge`.
fn live(merge: &str) -> Argo {
    Argo {
        parent: parent(merge),
        refreshed: None,
        app: deployed(merge),
        tree: tree(&new(), &new()),
        moved: None,
        fault: None,
    }
}

fn hmac(key: &[u8], message: &[u8]) -> String {
    let mut block = [0u8; 64];
    block[..key.len()].copy_from_slice(key);
    let inner = Sha256::new()
        .chain_update(block.map(|b| b ^ 0x36))
        .chain_update(message)
        .finalize();
    let outer = Sha256::new()
        .chain_update(block.map(|b| b ^ 0x5c))
        .chain_update(inner)
        .finalize();
    outer.iter().map(|b| format!("{b:02x}")).collect()
}

/// The gateway's check transport: the signature over the bytes received, the content type,
/// and a body of `text` and an integer `timestamp` within 5 minutes, nothing else.
fn verified(req: &Request) -> Result<(), u16> {
    let signature = format!("sha256={}", hmac(SECRET.as_bytes(), &req.body));
    if req.header("x-hub-signature-256") != Some(signature.as_str()) {
        return Err(401);
    }
    if req.method != "POST" || req.header("content-type") != Some("application/json") {
        return Err(400);
    }
    let body: serde_json::Map<String, Value> =
        serde_json::from_slice(&req.body).map_err(|_| 400u16)?;
    let mut keys: Vec<&str> = body.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["text", "timestamp"] || body["text"] != TEXT {
        return Err(400);
    }
    let timestamp = body["timestamp"].as_u64().ok_or(400u16)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    if now.abs_diff(timestamp) > 300 {
        return Err(401);
    }
    Ok(())
}

const AFTER: &str = "[[release.dekopon.deploy.after]]";
const PROBE: &str = r#"
[[release.dekopon.deploy.after]]
kind = "probe"
workflow = "probe.yml"
"#;

fn turn_table(url: &str) -> String {
    format!(
        r#"
{AFTER}
kind = "turn"
url = "{url}/webhooks/check"
secret_file = "check-secret"
text = "{TEXT}"
"#
    )
}

/// An `http` check that the app at `url` answers with the release's version.
fn http_table(url: &str) -> String {
    format!(
        r#"
{AFTER}
kind = "http"
url = "{url}/health/{{core}}"
header_files = ["proxy-header"]
pointer = "/version"
equals = "{{core}}"
"#
    )
}

/// Makes `after` the declared checks, in place of those `serve_deploy` wrote.
fn declare(rig: &Rig, after: &str) {
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let kept = text.split_once(AFTER).map_or(&*text, |(kept, _)| kept);
    rig.settings(&format!("{kept}{after}"));
}

fn serve_deploy(rig: &Rig, argo: Argo) -> (StandIn, Scene) {
    serve_deploy_beside(rig, argo, vec![])
}

fn serve_deploy_beside(rig: &Rig, argo: Argo, lanes: Vec<Value>) -> (StandIn, Scene) {
    serve_with_facts(rig, argo, lanes, json!([]))
}

fn serve_with_facts(rig: &Rig, argo: Argo, lanes: Vec<Value>, wanted: Value) -> (StandIn, Scene) {
    serve_report(rig, argo, lanes, wanted, None)
}

fn serve_report(
    rig: &Rig,
    argo: Argo,
    lanes: Vec<Value>,
    wanted: Value,
    pending: Option<bool>,
) -> (StandIn, Scene) {
    let pass = Cell::new(0);
    let state = rig.basic(lanes);
    let scene = Scene {
        argo: Arc::new(Mutex::new(argo)),
        endings: Arc::default(),
        turns: Arc::default(),
        health: Arc::new(Mutex::new(Some((200, json!({"version": "0.123.0"}))))),
    };
    let (argo, turn) = (scene.argo.clone(), scene.turns.clone());
    let endings = scene.endings.clone();
    let health = scene.health.clone();
    let questions = questions(rig);
    let api = StandIn::start_with(move |req, _| {
        let path = req.path.as_str();
        if path == FACTS {
            if req.method == "GET" {
                pass.set(pass.get() + 1);
            }
            return word::answer(req, pass.get(), &wanted, pending);
        }
        if let Some(query) = path.strip_prefix("/v1/epochs/demo/ended") {
            let cards = endings.lock().unwrap();
            let start = match query.strip_prefix("?after=") {
                Some(after) => cards.iter().position(|c| c["card"] == after).unwrap() + 1,
                None => 0,
            };
            let end = (start + 1).min(cards.len());
            let page = json!({"cards": &cards[start..end], "left_out": cards.len() - end});
            return Reply::Answer(200, page.to_string());
        }
        if path == "/hook" {
            return Reply::Answer(200, "ok".to_owned());
        }
        if let Some((status, body)) = questions(req) {
            return Reply::Answer(status, body);
        }
        if path == "/webhooks/check" {
            if let Err(status) = verified(req) {
                return Reply::Answer(status, String::new());
            }
            let body = |outcome: &str| json!({"outcome": outcome}).to_string();
            return match turn.lock().unwrap().pop_front().unwrap_or(Turn::Answered) {
                Turn::Refused(status) => Reply::Answer(status, "refused".into()),
                Turn::Answered => Reply::Answer(200, body("answered")),
                Turn::AnsweredWithError => Reply::Answer(
                    200,
                    json!({"outcome": "answered", "errorType": "model"}).to_string(),
                ),
                Turn::Moved(to) => Reply::Redirect(307, to),
                Turn::Failed => Reply::Answer(
                    502,
                    json!({"outcome": "failed", "errorType": "model"}).to_string(),
                ),
                Turn::Busy => Reply::Answer(503, body("busy")),
                Turn::Never => Reply::Disconnect,
            };
        }
        if path.starts_with("/health/") {
            if req.method != "GET" || req.header("x-proxy-id") != Some("abc") {
                return Reply::Answer(401, String::new());
            }
            return match health.lock().unwrap().clone() {
                Some((status, body)) => Reply::Answer(status, body.to_string()),
                None => Reply::Disconnect,
            };
        }
        if let Some(rest) = path.strip_prefix("/api/v1/applications/") {
            if req.header("authorization") != Some("Bearer t0ken")
                || req.header("x-proxy-id") != Some("abc")
            {
                return Reply::Answer(401, String::new());
            }
            let mut argo = argo.lock().unwrap();
            match argo.fault {
                Some(Fault::Silent) => return Reply::Disconnect,
                Some(Fault::Refused(status)) => return Reply::Answer(status, String::new()),
                None => {}
            }
            if let Some(moved) = &argo.moved {
                return Reply::Redirect(307, format!("{moved}{path}"));
            }
            if rest == "example/resource-tree" && argo.tree.is_null() {
                return Reply::Answer(500, String::new());
            }
            let shown = match (req.method.as_str(), rest) {
                ("GET", "example-parent?refresh=normal") => {
                    if let Some(refreshed) = argo.refreshed.take() {
                        argo.parent = refreshed;
                    }
                    argo.parent.clone()
                }
                ("GET", "example-parent") => argo.parent.clone(),
                ("GET", "example") => argo.app.clone(),
                ("GET", "example/resource-tree") => argo.tree.clone(),
                _ => return Reply::Answer(404, String::new()),
            };
            return Reply::Answer(200, shown.to_string());
        }
        state.answer(req).into()
    });
    fs::write(rig.path("hook-url"), format!("{}/hook\n", api.url)).unwrap();
    fs::write(rig.path("argo-token"), "t0ken\n").unwrap();
    fs::write(rig.path("proxy-header"), "X-Proxy-Id: abc\n").unwrap();
    fs::write(rig.path("check-secret"), format!("{SECRET}\n")).unwrap();
    configure_with(
        rig,
        6,
        &format!(
            r#"webhook_file = "hook-url"

[release.dekopon.deploy]
enabled = true
repository = "{DEPLOY}"
workflow = "deploy.yml"
file = "apps/example/pins.yaml"
branch = "pins/example-{{core}}"
lines = ["appVersion: {{core}}", "chartVersion: {{chart}}", "image: {{digest}}"]
render_check = "render"
image = "ghcr.io/example-org/example-app:v{{core}}"
argo_url = "{url}"
argo_token_file = "argo-token"
argo_header_files = ["proxy-header"]
argo_apps = ["example-parent", "example"]
store_schema = "{SCHEMA}"
{PROBE}{turn}"#,
            url = api.url,
            turn = turn_table(&api.url)
        ),
    );
    (api, scene)
}

impl Forge {
    fn main_at(&self, sha: &str) {
        self.answer(
            &format!("repos/{DEPLOY}/git/ref/heads/main"),
            json!({"ref": "refs/heads/main", "url": "https://api.example.net/x",
                "object": {"sha": sha, "type": "commit"}}),
        );
    }

    fn deploy_runs(&self, runs: &[Value]) {
        self.answer(
            &deploy_runs_path(),
            json!({"total_count": runs.len(), "workflow_runs": runs}),
        );
    }

    /// Pull request `number` from `branch`, open at `head`, or merged as `merge` at `at`.
    fn pull_on(&self, branch: &str, number: u64, head: &str, merge: Option<&str>, at: u64) {
        let pull = json!({"number": number,
            "state": if merge.is_some() { "closed" } else { "open" },
            "merged_at": merge.map(|_| rfc3339(at)),
            "merge_commit_sha": merge.unwrap_or("0000000000000000000000000000000000000abc"),
            "head": {"ref": branch, "sha": head}});
        self.answer(
            &format!("repos/{DEPLOY}/pulls?head=example-org:{branch}&state=all&per_page=10"),
            json!([pull]),
        );
    }

    /// The pin file at `at` holds `text`.
    fn pins_at(&self, at: &str, text: &str) {
        self.contents(DEPLOY, "apps/example/pins.yaml", at, text);
    }

    /// The release `tag` declares store schema `schema`; with none, it has no schema file.
    fn schema(&self, tag: &str, schema: Option<&str>) {
        let file = self.0.join(format!(
            "repos_{}_contents_{}_ref_{tag}.json",
            REPO.replace('/', "_"),
            SCHEMA.replace('/', "_")
        ));
        match schema {
            Some(schema) => self.contents(REPO, SCHEMA, tag, &format!("{schema}\n")),
            None => drop(fs::remove_file(file)),
        }
    }

    /// What the forge's contents API answers for `path` at `at` in `repo`: `text`, in base64
    /// wrapped at 60 characters as the forge sends it.
    fn contents(&self, repo: &str, path: &str, at: &str, text: &str) {
        let packed = base64::engine::general_purpose::STANDARD.encode(text);
        let wrapped: Vec<String> = packed
            .as_bytes()
            .chunks(60)
            .map(|c| String::from_utf8(c.to_vec()).unwrap())
            .collect();
        self.answer(
            &format!("repos/{repo}/contents/{path}?ref={at}"),
            json!({"type": "file", "name": path.rsplit('/').next(), "path": path,
                "encoding": "base64", "content": wrapped.join("\n")}),
        );
    }

    /// `sha`'s first parent is `parent`.
    fn parent_of(&self, sha: &str, parent: &str) {
        self.answer(
            &format!("repos/{DEPLOY}/commits/{sha}"),
            json!({"sha": sha, "parents": [{"sha": parent}], "commit":{"message":"Other change", "committer":{"date":rfc3339(unix_now())}}}),
        );
    }

    fn squash(&self, at: &str, parent: &str, id: u64, time: u64) {
        self.answer(&format!("repos/{DEPLOY}/commits/{at}"),
            json!({"sha":at,"parents":[{"sha":parent}],"commit":{"message":format!("Ship\n\nDeploy run: {id}"),"committer":{"date":rfc3339(time)}}}));
    }

    fn probe(&self, merge: &str, conclusion: &str) {
        self.answer(
            &probe_runs(merge),
            json!({"total_count": 1, "workflow_runs": [run(610, "probe", Some(conclusion), 1)]}),
        );
    }
}

/// The read of the deploy workflow's runs, the last one before each dispatch.
fn deploy_runs_path() -> String {
    format!("repos/{DEPLOY}/actions/workflows/deploy.yml/runs?event=workflow_dispatch&per_page=50")
}

/// The read of the probe's push runs for `merge`.
fn probe_runs(merge: &str) -> String {
    format!(
        "repos/{DEPLOY}/actions/workflows/probe.yml/runs?event=push&head_sha={merge}&per_page=10"
    )
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// `at`, in Unix seconds, as the forge writes a time.
fn rfc3339(at: u64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(at as i64).unwrap();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// The forge as the next write would show it, shown without one: a run made by someone else.
fn advance(forge: &Forge) {
    let (after, next) = (forge.0.join("after"), forge.0.join(".next"));
    fs::rename(&after, &next).unwrap();
    for entry in fs::read_dir(&next).unwrap() {
        let entry = entry.unwrap();
        fs::rename(entry.path(), forge.0.join(entry.file_name())).unwrap();
    }
    fs::remove_dir(&next).unwrap();
}

fn ship_run(id: u64, head: &str, conclusion: Option<&str>) -> Value {
    run(
        id,
        &format!("deploy SHIP_BRANCH ship {head}"),
        conclusion,
        1,
    )
}

fn expected(head: &str, lines: Vec<String>, config: &[String], revert: Option<&str>) -> String {
    let pins = json!({"apps/example/pins.yaml":lines});
    let digest = Sha256::digest(json!([pins, config, revert]).to_string());
    let short: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    let mut write = format!(
        "workflow run deploy.yml -R {DEPLOY} --ref main -f action=ship -f branch=example-{short} -f expected_head={head} -f pins={pins}"
    );
    if let Some(merge) = revert {
        write.push_str(&format!(" -f rollback=true -f revert={merge}"));
    }
    if !config.is_empty() {
        write.push_str(&format!(" -f config={}", json!(config)));
    }
    write
}

fn lines(previous: bool) -> Vec<String> {
    pins(previous)
        .lines()
        .skip(1)
        .take(3)
        .map(str::to_owned)
        .collect()
}

fn dispatch(head: &str) -> String {
    expected(head, lines(false), &[], None)
}
fn dispatch_back(head: &str) -> String {
    expected(head, lines(true), &[], Some(&sha(42)))
}

/// The pin file pinning v0.123.0, or v0.122.0 when `old`.
fn pins(old_release: bool) -> String {
    let (core, chart, digest) = if old_release {
        ("0.122.0", "1.4.0", old())
    } else {
        ("0.123.0", "1.4.1", new())
    };
    format!(
        "# Pinned by the deploy workflow.\nappVersion: {core}\nchartVersion: {chart}\n\
         image: {digest}\nreplicas: 1\n"
    )
}

fn deploy_writes(rig: &Rig) -> Vec<String> {
    writes(rig)
        .into_iter()
        .filter(|w| w.contains(DEPLOY))
        .collect()
}

fn deploy_lines(log: &str) -> Vec<&str> {
    messages(log)
        .filter(|line| line.starts_with("cm run: deploy: "))
        .collect()
}

fn has<'a>(log: &'a str, text: &str) -> &'a str {
    deploy_lines(log)
        .into_iter()
        .find(|line| line.contains(text))
        .unwrap_or_else(|| panic!("no deploy line with {text:?} in:\n{log}"))
}

fn argo_calls(api: &StandIn, method: &str, path: &str) -> usize {
    api.requests()
        .iter()
        .filter(|r| r.method == method && r.path == path)
        .count()
}

fn checks(api: &StandIn) -> usize {
    requests(api, "/webhooks/check").len()
}

/// v0.123.0 and chart-1.4.1 released on the loop's first pass, the GitHub release naming the
/// image's digest. The ship run lands on main as sha(42) on top of sha(40).
fn ready(rig: &Rig) -> (Forge, Forge, String) {
    let (forge, _) = published(
        rig,
        1,
        &[
            ("attest", Some("success")),
            ("publish-image", Some("success")),
        ],
    );
    forge.answer(
        &format!("repos/{REPO}/releases/tags/v0.123.0"),
        json!({"tag_name": "v0.123.0", "body": format!(
            "## What changed\n- things\n\n## Container images\n\n\
             - `{IMAGE}-debug@{}`\n- `{IMAGE}@{}`\n", old(), new())}),
    );
    let (main, merge) = (sha(40), sha(42));
    forge.main_at(&main);
    forge.deploy_runs(&[]);
    forge.pins_at(&main, &pins(true));
    forge.pins_at(&merge, &pins(false));
    forge.squash(&merge, &main, 502, unix_now());
    forge.schema("v0.122.0", Some("3"));
    forge.schema("v0.123.0", Some("3"));
    for (tag, at, parent) in [
        ("v0.122.0", sha(10), sha(9)),
        ("v0.123.0", sha(30), sha(20)),
    ] {
        forge.answer(
            &format!("repos/{REPO}/commits/refs/tags/{tag}"),
            json!({"sha": at, "parents": [{"sha": parent}]}),
        );
    }
    let landed = [
        (sha(21), "card/demo/later"),
        (sha(20), "card/demo/z"),
        (sha(19), "bump/library"),
        (sha(18), "card/older/w"),
        (sha(10), "card/demo/released"),
    ];
    forge.history(
        &format!("-at-{}", sha(10)),
        &sha(9),
        line(&landed, &sha(9)),
        None,
    );
    let merged = forge.after();
    merged.deploy_runs(&[ship_run(502, &main, Some("success"))]);
    merged.probe(&merge, "success");
    merged.main_at(&merge);
    (forge, merged, merge)
}

/// Changes the stage in flight in `deploy.json`.
fn restage(rig: &Rig, change: impl FnOnce(&mut Value)) {
    let path = rig.path("state/cm/demo/deploy.json");
    let mut kept: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let stage = kept["releases"]["dekopon"]["flight"]["stage"]
        .as_object_mut()
        .unwrap();
    let (_, inner) = stage.iter_mut().next().unwrap();
    change(inner);
    fs::write(&path, kept.to_string()).unwrap();
}

/// Moves `seconds` back the deploy's `field` in `deploy.json`, in the stage in flight.
fn backdate(rig: &Rig, field: &str, seconds: u64) {
    restage(rig, |stage| {
        stage[field] = json!(stage[field].as_u64().unwrap() - seconds);
    });
}

/// The loop spent all but `seconds` of the live check's 30 minutes looking.
fn ends_in(rig: &Rig, seconds: u64) {
    restage(rig, |stage| {
        stage["spent"] = json!({"secs": LIVE_SECONDS - seconds, "nanos": 0});
    });
}

/// The time the live check in flight has counted.
fn spent(rig: &Rig) -> Duration {
    let kept = journal(rig, "deploy");
    serde_json::from_value(kept["dekopon"]["flight"]["stage"]["live"]["spent"].clone()).unwrap()
}

#[test]
fn the_next_pass_claims_a_gate_during_a_deploy_read() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (_deploy, _) = serve_deploy(&rig, live(&merge));
    gate_during_read(
        &rig,
        forge.hold(&format!("repos/{DEPLOY}/git/ref/heads/main")),
    );
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
}

#[test]
fn a_ready_release_is_shipped_and_checked_live() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 5);
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert!(
        !calls.contains(&format!("repos/{DEPLOY}/compare/")),
        "{calls}"
    );
    assert_eq!(deploy_writes(&rig), vec![dispatch(&sha(40))]);
    let line = format!(
        "{REPO}: deployed v0.123.0 (chart 1.4.1, {}) at {merge}",
        new()
    );
    has(&log, &line);
    has(&log, "sent the check's turn; waiting for its answer");
    assert_eq!(checks(&api), 1);
    let notices = told(&api);
    assert_eq!(notices.last(), Some(&line), "{notices:?}");
    // Deployed once: a restarted loop neither dispatches nor checks again.
    passes(&rig, &api, 1);
    assert_eq!(deploy_writes(&rig).len(), 1);
    assert_eq!(checks(&api), 1);
    assert_eq!(told(&api).len(), notices.len());
}

#[test]
fn the_loop_says_which_version_is_live_and_where_the_deploy_stands_until_then() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, scene) = serve_deploy(&rig, argo);
    let runner = start(&rig, &api);
    let release = |word: &Value| word["releases"][0].clone();
    // The pods still run the old image, and no deploy of this loop ended before.
    let waits = until(|| {
        let last = release(word::said(&api).last()?);
        let stands = last["stands"].as_str()?;
        stands.starts_with("waiting at step 3").then_some(last)
    });
    assert_eq!(waits["newest"], "0.123.0");
    assert_eq!(waits.get("live"), None);
    assert_eq!(waits["needs_somebody"], false);
    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    let done = until(|| {
        let last = release(word::said(&api).last()?);
        last.get("live").is_some().then_some(last)
    });
    runner.stop();
    assert_eq!(done["live"], "0.123.0");
    assert_eq!(done["newest"], "0.123.0");
    assert_eq!(done["needs_somebody"], false);
    // Nothing is under way, so it counts since the release that ended last.
    let stands = done["stands"].as_str().unwrap();
    assert!(stands.contains("card merges since v0.123.0"), "{stands}");
    let ended = &journal(&rig, "release")["dekopon"]["ended"][0]["at"];
    assert_eq!(done["since"], *ended);
}

#[test]
fn live_follows_the_workload_after_deploy_even_when_the_journal_stays_put() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let mut running = word::fact("running", "live", "dekopon");
    running["version"] = json!("0.123.0");
    let mut published = word::fact("published", "released", "dekopon");
    published["version"] = json!("0.123.0");
    word::publications(
        &forge,
        REPO,
        json!([
            {"tagName":"v0.123.0","isDraft":false,"description":format!("## Container images\n- {IMAGE}@{}",new())},
            {"tagName":"v0.122.0","isDraft":false,"description":format!("## Container images\n- {}@{}",IMAGE.replace("123","122"),old())}
        ]),
    );
    let (api, scene) = serve_with_facts(&rig, live(&merge), vec![], json!([running, published]));
    let runner = start(&rig, &api);
    until(|| word::said(&api).last()?["releases"][0].get("live").cloned());
    let saved = journal(&rig, "deploy");
    let check = |argo: Argo, expected: &str, release: &str, seen: Option<&str>| {
        *scene.argo.lock().unwrap() = argo;
        // A read already in flight might have seen the previous tree.
        let n = word::reports(&api).len();
        let report = until(|| word::reports(&api).get(n + 1).cloned());
        assert_eq!(report["rows"][0]["kinds"], json!(["released", "live"]));
        let readings = &report["readings"];
        assert_eq!(readings[0]["answer"], expected, "{readings}");
        assert_eq!(readings[0]["seen"], json!(seen), "{readings}");
        assert_eq!(readings[1]["answer"], release, "{readings}");
        assert_eq!(saved, journal(&rig, "deploy"));
    };
    check(live(&merge), "yes", "yes", Some("0.123.0"));
    check(put_back(&merge), "no", "yes", Some("0.122.0"));
    let mut mixed = live(&merge);
    mixed.tree["nodes"]
        .as_array_mut()
        .unwrap()
        .push(tree(&old(), &new())["nodes"][1].clone());
    check(mixed, "no", "yes", None);
    let mut sick = live(&merge);
    sick.tree["nodes"][1]["health"] = json!({"status":"Degraded"});
    check(sick, "no", "yes", Some("0.123.0"));
    let mut unknown = live(&merge);
    unknown.app.as_object_mut().unwrap().remove("status");
    check(unknown, "unknown", "yes", Some("0.123.0"));
    for status in [Value::Null, json!({"status":""})] {
        let mut unknown = live(&merge);
        unknown.tree["nodes"][1]["health"] = status;
        check(unknown, "unknown", "yes", Some("0.123.0"));
    }
    let mut silent = live(&merge);
    silent.fault = Some(Fault::Silent);
    check(silent, "unknown", "yes", None);
    let mut tagged = live(&merge);
    tagged.tree["nodes"][1]["images"] = json!([IMAGE, "other/sidecar:latest"]);
    fs::write(forge.0.join("silent"), "").unwrap();
    check(tagged, "yes", "unknown", Some("0.123.0"));
    runner.stop();
}

#[test]
fn a_drain_goes_on_with_the_deploy_in_flight() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    // The test releases the worker after the last pass. On panic the rig removes HOME.
    tool(
        &rig.path("bin"),
        "harness",
        r#"
cat >/dev/null
touch worker-ready
while [ -d "$HOME" ] && [ ! -f "$HOME/let-worker-finish" ]; do sleep .05; done
printf '{"ask":"test worker finished"}' > .cm/result.json
"#,
    );
    let build = lane("build", &["card-1"], 1, 0);
    let (api, scene) = serve_deploy_beside(&rig, argo, vec![build]);
    let runner = start(&rig, &api);
    drain::held(&rig, &api);
    until(|| (deploy_writes(&rig).len() == 1).then_some(()));
    // Demand can advance before the deploy reaches the live check.
    until(|| {
        journal(&rig, "deploy")["dekopon"]["flight"]["stage"]["live"]["spent"]
            .is_object()
            .then_some(())
    });
    drain::drain(&runner, &api);
    // Every check holds from here on but the turn. The drain asks none, and however long it
    // lasts takes nothing from the minutes left.
    let (before, since) = (spent(&rig), Instant::now());
    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    drain::more_passes(&api, 20);
    let lasted = since.elapsed();
    assert!(requests(&api, "/asks").is_empty());
    drain::let_go(&rig);
    let log = text(&runner.finish()).1;
    assert_eq!(requests(&api, "/asks").len(), 1, "{log}");
    has(&log, "this loop is stopping, so the next one asks the turn");
    assert_eq!(checks(&api), 0, "{log}");
    let counted = spent(&rig) - before;
    assert!(counted < lasted / 2, "{counted:?} of {lasted:?}");
    let log = passes(&rig, &api, 2);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(checks(&api), 1);
}

/// SIGTERM while the notice of the release is posted, and while the reads for its deploy are
/// made: neither opens it.
#[test]
fn a_drain_that_begins_on_the_way_to_a_deploy_opens_none() {
    for posting in [true, false] {
        let rig = Rig::new();
        let (forge, _, merge) = ready(&rig);
        let (api, _) = serve_deploy(&rig, live(&merge));
        let runner;
        if posting {
            let hook = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = fs::read_to_string(rig.path("hook-url")).unwrap();
            let held = format!("http://{}/hook\n", hook.local_addr().unwrap());
            fs::write(rig.path("hook-url"), held).unwrap();
            runner = start(&rig, &api);
            let (post, _) = hook.accept().unwrap();
            runner.signal("TERM");
            fs::write(rig.path("hook-url"), url).unwrap();
            drop(post);
        } else {
            let hold = forge.hold(&format!("repos/{DEPLOY}/git/ref/heads/main"));
            runner = start(&rig, &api);
            hold.terminate(&runner);
        }
        let log = text(&runner.finish()).1;
        assert!(deploy_writes(&rig).is_empty(), "{posting}: {log}");
        passes(&rig, &api, 1);
        assert_eq!(deploy_writes(&rig)[0], dispatch(&sha(40)));
    }
}

/// The one turn is a request of the loop's own. With no worker left, the drain waits for its
/// answer and keeps it, so the next loop does not ask again.
#[test]
fn a_drain_waits_for_the_answer_of_a_turn_it_asked() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let kept = hold_the_turn(&rig, &api);
    let mut runner = start(&rig, &api);
    until(|| (kept.lock().unwrap().len() == 1).then_some(()));
    drain::drain(&runner, &api);
    drain::more_passes(&api, 3);
    assert!(runner.running());
    answer_the_turn(&kept);
    let log = text(&runner.finish()).1;
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert!(log.contains("cm run: drained"), "{log}");
    passes(&rig, &api, 2);
    assert_eq!(kept.lock().unwrap().len(), 1);
}

#[test]
fn a_drain_keeps_the_answer_when_the_final_pin_read_is_refused() {
    for path in [
        format!("repos/{DEPLOY}/git/ref/heads/main"),
        format!(
            "repos/{DEPLOY}/contents/apps/example/pins.yaml?ref={}",
            sha(43)
        ),
    ] {
        let rig = Rig::new();
        let (forge, _, _) = ready(&rig);
        let merge = sha(43);
        forge.main_at(&merge);
        forge.parent_of(&merge, &sha(40));
        forge.pins_at(&merge, &pins(false));
        forge.probe(&merge, "success");
        let (api, _) = serve_deploy(&rig, live(&merge));
        let kept = hold_the_turn(&rig, &api);
        let runner = start(&rig, &api);
        until(|| (kept.lock().unwrap().len() == 1).then_some(()));
        drain::drain(&runner, &api);
        let refused = forge.file(&path, "error");
        fs::write(&refused, "HTTP 429: too many requests").unwrap();
        answer_the_turn(&kept);
        let log = text(&runner.finish()).1;
        has(&log, "HTTP 429");
        assert!(log.contains("cm run: drained"), "{log}");
        assert!(!log.contains("deployed v0.123.0"), "{log}");

        fs::remove_file(refused).unwrap();
        let log = passes(&rig, &api, 2);
        assert_eq!(kept.lock().unwrap().len(), 1, "{log}");
        assert_eq!(argo_calls(&api, "GET", "/api/v1/applications/example"), 1);
        has(&log, &format!("{REPO}: deployed v0.123.0"));
        assert!(deploy_writes(&rig).is_empty());
    }
}

/// While a motorcade holds the epoch no pass can keep the answer, so the loop waits for one.
#[test]
fn a_drain_behind_a_motorcade_keeps_the_answer_once_it_can_pass() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let kept = hold_the_turn(&rig, &api);
    let mut runner = start(&rig, &api);
    until(|| (kept.lock().unwrap().len() == 1).then_some(()));
    let lock = fs::File::open(rig.path("state/cm/demo/passes.lock")).unwrap();
    lock.lock().unwrap();
    runner.signal("TERM");
    answer_the_turn(&kept);
    std::thread::sleep(Duration::from_millis(500));
    assert!(runner.running());
    drop(lock);
    let log = text(&runner.finish()).1;
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(kept.lock().unwrap().len(), 1);
}

#[test]
fn a_drain_begins_no_deploy_and_the_next_loop_does() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    drain::hold_workers(&rig);
    let build = lane("build", &["card-1"], 1, 0);
    let (api, _) = serve_deploy_beside(&rig, live(&merge), vec![build]);
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace("enabled = true", "enabled = false"));
    let runner = start(&rig, &api);
    drain::held(&rig, &api);
    until(|| (!told(&api).is_empty()).then_some(()));
    drain::drain(&runner, &api);
    rig.settings(&settings);
    drain::more_passes(&api, 3);
    drain::let_go(&rig);
    let log = text(&runner.finish()).1;
    assert!(deploy_writes(&rig).is_empty(), "{log}");
    passes(&rig, &api, 1);
    assert!(!deploy_writes(&rig).is_empty());
}

#[test]
fn a_later_merge_that_keeps_the_pins_passes_the_live_check() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    let later = sha(43);
    merged.main_at(&later);
    merged.parent_of(&later, &merge);
    merged.pins_at(&later, &pins(false).replace("replicas: 1", "replicas: 2"));
    let (api, _) = serve_deploy(&rig, live(&later));
    let log = passes(&rig, &api, 5);
    let line = format!(
        "{REPO}: deployed v0.123.0 (chart 1.4.1, {}) at {merge}",
        new()
    );
    has(&log, &line);
    assert_eq!(told(&api).last(), Some(&line));
    assert_eq!(checks(&api), 1);
    assert_eq!(deploy_writes(&rig), vec![dispatch(&sha(40))]);
}

#[test]
fn only_a_later_revision_on_mains_first_parent_line_counts() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    let (side, later, head) = (sha(43), sha(44), sha(45));
    merged.main_at(&head);
    merged.pins_at(&head, &pins(false));
    merged.answer(
        &format!("repos/{DEPLOY}/commits/{head}"),
        json!({"sha": head, "parents": [{"sha": later}, {"sha": side}],"commit":{"message":"Other change","committer":{"date":rfc3339(unix_now())}}}),
    );
    for commit in [&side, &later] {
        merged.parent_of(commit, &merge);
        merged.pins_at(commit, &pins(false));
    }
    let (api, scene) = serve_deploy(&rig, live(&side));
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 1 (the parent app)");
    assert_eq!(checks(&api), 0);
    *scene.argo.lock().unwrap() = live(&later);
    let log = passes(&rig, &api, 3);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
}

#[test]
fn a_later_merge_that_moves_the_pins_times_out_and_checks_what_main_pins() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    let later = sha(43);
    merged.main_at(&later);
    merged.parent_of(&later, &merge);
    merged.pins_at(&later, &pins(true));
    merged.probe(&later, "success");
    let (api, scene) = serve_deploy(&rig, live(&later));
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 1 (the parent app)");
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    has(
        &log,
        "the deploy of v0.123.0 failed at step 1 (the parent app)",
    );
    has(&log, "Checking dekopon v0.122.0");
    assert_eq!(checks(&api), 0);
    *scene.argo.lock().unwrap() = put_back(&later);
    let log = passes(&rig, &api, 3);
    has(
        &log,
        &format!("Main pins v0.122.0 at {later}: its live check passed"),
    );
    assert_eq!(deploy_writes(&rig), vec![dispatch(&sha(40))]);
}

#[test]
fn an_older_revision_waits_and_refreshes_the_parent_once() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&sha(40)));
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 1 (the parent app)");
    backdate(&rig, "since", 61);
    let log = passes(&rig, &api, 3);
    has(&log, "refreshed the parent app example-parent");
    has(&log, "waiting at step 1 (the parent app)");
    assert_eq!(
        argo_calls(
            &api,
            "GET",
            "/api/v1/applications/example-parent?refresh=normal"
        ),
        1
    );
    assert_eq!(checks(&api), 0);
    scene.argo.lock().unwrap().parent = parent(&merge);
    let log = passes(&rig, &api, 1);
    has(&log, "waiting at step 2 (the deployed app)");
}

#[test]
fn a_deployed_app_at_a_changed_pin_waits_even_if_main_has_restored_it() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    let (changed, restored) = (sha(43), sha(44));
    merged.main_at(&restored);
    merged.parent_of(&restored, &changed);
    merged.parent_of(&changed, &merge);
    merged.pins_at(&restored, &pins(false));
    merged.pins_at(&changed, &pins(false).replace(&new(), &old()));
    let mut argo = live(&changed);
    argo.parent = parent(&restored);
    let (api, _) = serve_deploy(&rig, argo);
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 2 (the deployed app)");
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    has(
        &log,
        "the deploy of v0.123.0 failed at step 2 (the deployed app)",
    );
    assert_eq!(checks(&api), 0);
    assert_eq!(deploy_writes(&rig).last(), Some(&dispatch_back(&restored)));
}

#[test]
fn a_parent_not_synced_after_a_minute_is_refreshed_once() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.parent = parent(&sha(39));
    argo.refreshed = Some(parent(&merge));
    let (api, _) = serve_deploy(&rig, argo);
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "waiting at step 1 (the parent app): example-parent is Synced at",
    );
    assert_eq!(
        argo_calls(
            &api,
            "GET",
            "/api/v1/applications/example-parent?refresh=normal"
        ),
        0
    );
    backdate(&rig, "since", 61);
    let log = passes(&rig, &api, 4);
    has(&log, "refreshed the parent app example-parent");
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(
        argo_calls(
            &api,
            "GET",
            "/api/v1/applications/example-parent?refresh=normal"
        ),
        1
    );
}

fn one_app(rig: &Rig) {
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace(r#"["example-parent", "example"]"#, r#"["example"]"#));
}

fn folder(chart: &str, values: &str) -> Value {
    json!({
        "spec": {"sources": [
            {"path": "charts/example", "helm": {"valueFiles": ["$values/apps/example/pins.yaml"]}},
            {"ref": "values", "targetRevision": "main"}
        ]},
        "status": {
            "sync": {"status": "Synced", "revisions": [chart, values]},
            "health": {"status": "Healthy"},
            "operationState": {"phase": "Succeeded"}
        }
    })
}

#[test]
fn a_chart_folder_and_its_values_must_both_be_live() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.app = folder(&merge, &merge);
    argo.tree = tree(&old(), &old());
    let (api, scene) = serve_deploy(&rig, argo);
    declare(&rig, &turn_table(&api.url));
    one_app(&rig);
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 3 (the pods)");
    assert_eq!(stands(&rig)[0][0], "step 2 (the deployed app)");
    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    let good = folder(&merge, &merge);
    let mut missing = good.clone();
    missing["status"]["sync"]["revisions"] = json!([merge]);
    let mut failed = good.clone();
    failed["status"]["operationState"]["phase"] = json!("Failed");
    let mut unhealthy = good.clone();
    unhealthy["status"]["health"]["status"] = json!("Progressing");
    let mut unsynced = good.clone();
    unsynced["status"]["sync"]["status"] = json!("OutOfSync");
    waits_then_deploys(
        &rig,
        &api,
        &scene,
        &[
            folder(&sha(40), &merge),
            folder(&merge, &sha(40)),
            missing,
            failed,
            unhealthy,
            unsynced,
        ],
        good,
    );
    assert_eq!(checks(&api), 1);
    assert_eq!(
        argo_calls(&api, "GET", "/api/v1/applications/example-parent"),
        0
    );
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
}

#[test]
fn a_single_git_source_uses_its_synced_revision() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    one_app(&rig);
    let at = |revision: &str| {
        let mut app = folder(revision, revision);
        app["spec"] = json!({"source": {"path": "charts/example"}});
        app["status"]["sync"] = json!({"status": "Synced", "revision": revision});
        app
    };
    waits_then_deploys(&rig, &api, &scene, &[at(&sha(40))], at(&merge));
}

#[test]
fn every_later_git_source_must_hold_the_whole_ship_on_main() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    let (other, changed, restored, head) = (sha(43), sha(44), sha(45), sha(46));
    let all = together(BOTH, false).join("\n");
    forge.pins_at(&merge, &all);
    merged.main_at(&head);
    for (at, parent) in [
        (&other, &merge),
        (&changed, &merge),
        (&restored, &changed),
        (&head, &restored),
    ] {
        merged.parent_of(at, parent);
        merged.pins_at(at, &all);
    }
    merged.pins_at(
        &changed,
        &all.replace("rain-chartVersion: 1.4.1", "rain-chartVersion: 1.4.0"),
    );
    let (api, scene) = serve_deploy(&rig, live(&merge));
    one_app(&rig);
    beside(&rig, &forge, BOTH);
    waits_then_deploys(
        &rig,
        &api,
        &scene,
        &[
            folder(&other, &merge),
            folder(&changed, &head),
            folder(&head, &changed),
        ],
        folder(&restored, &head),
    );
    assert_eq!(checks(&api), 1);
    assert_eq!(
        deploy_writes(&rig),
        [expected(&sha(40), together(BOTH, false), &[], None)]
    );
}

#[test]
fn only_a_new_pod_unhealthy_for_ten_minutes_ends_the_wait() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.app = app("OutOfSync", &merge, "Degraded", "Running", "1.4.0");
    let old_time = rfc3339(unix_now() - 600);
    let pod = |name: &str, digest: String| {
        json!({
            "kind": "Pod", "name": name, "images": [format!("ghcr.io/example-org/example-app@{digest}")],
            "createdAt": old_time, "health": {"status": "Degraded", "message": "CrashLoopBackOff"}
        })
    };
    argo.tree = json!({"nodes": [pod("draining", old()), pod("starting", new())]});
    argo.tree["nodes"][1]["createdAt"] = json!(rfc3339(unix_now() - 540));
    let (api, scene) = serve_deploy(&rig, argo);
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 2 (the deployed app)");
    restage(&rig, |stage| {
        stage["stuck"] = json!(unix_now() - 121);
        stage["terminated"] = json!(false);
    });
    for (health, time) in [
        (Value::Null, json!(old_time)),
        (json!({"status":"Progressing"}), Value::Null),
    ] {
        {
            let mut argo = scene.argo.lock().unwrap();
            let starting = &mut argo.tree["nodes"][1];
            starting["health"] = health;
            starting["createdAt"] = time;
        }
        has(&passes(&rig, &api, 2), "waiting at step 2");
    }
    assert_eq!(
        argo_calls(&api, "DELETE", "/api/v1/applications/example/operation"),
        0
    );
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
    scene.argo.lock().unwrap().tree["nodes"][1] = pod("starting", new());
    let log = passes(&rig, &api, 4);
    let failed = has(&log, "failed at step 3 (the pods): pod starting runs");
    assert!(
        failed.contains("Degraded at least 10 minutes after creation"),
        "{failed}"
    );
    assert_eq!(checks(&api), 0);
    assert_eq!(
        deploy_writes(&rig),
        [dispatch(&sha(40)), dispatch_back(&merge)]
    );
}

#[test]
fn old_pods_serving_while_the_probe_passes_never_deploy() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    // The new chart never applied: the last operation ran on 1.4.0 and the pods run the old
    // image, while the probe passes.
    argo.app = app("OutOfSync", &merge, "Healthy", "Succeeded", "1.4.0");
    argo.tree = tree(&old(), &old());
    let (api, _) = serve_deploy(&rig, argo);
    passes(&rig, &api, 4);
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    let line = has(
        &log,
        &format!("{REPO}: the deploy of v0.123.0 failed at step 2 (the deployed app): example"),
    );
    assert!(
        line.contains("last operation Succeeded on chart 1.4.0"),
        "{line}"
    );
    assert!(!log.contains("deployed v0.123.0"));
    assert_eq!(checks(&api), 0);
    assert_eq!(
        argo_calls(&api, "DELETE", "/api/v1/applications/example/operation"),
        0
    );
}

#[test]
fn a_pod_whose_init_container_runs_the_old_digest_fails_at_step_3() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&new(), &old());
    let (api, _) = serve_deploy(&rig, argo);
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "waiting at step 3 (the pods): pod example-app-7c9d runs",
    );
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    has(
        &log,
        &format!(
            "failed at step 3 (the pods): pod example-app-7c9d runs \
             ghcr.io/example-org/example-app@{}, not {}",
            old(),
            new()
        ),
    );
    assert_eq!(checks(&api), 0);
}

#[test]
fn images_of_other_repositories_do_not_hold_the_pod_check() {
    let rig = Rig::new();
    let (api, scene, merge) = waiting_at_the_pods(&rig);
    let own = |digest: &str| format!("ghcr.io/example-org/example-app@{digest}");
    let pods = |own: String| {
        json!({"nodes": [
            {"kind": "Pod", "name": "example-app-7c9d",
                "images": ["registry.example.net:5000/tools/setup:1.2", own]},
            {"kind": "Pod", "name": "example-report-28", "health": {"status": "Healthy"},
                "images": [format!("ghcr.io/example-org/example-app-report@{}", old())]}
        ]})
    };
    // The helper beside them does not excuse a pod of the release's own on an older digest.
    scene.argo.lock().unwrap().tree = pods(own(&old()));
    let log = passes(&rig, &api, 2);
    has(
        &log,
        &format!("pod example-app-7c9d runs {}, not {}", own(&old()), new()),
    );
    // Nor does the pinned digest under another repository's name count as the release.
    scene.argo.lock().unwrap().tree =
        pods(format!("ghcr.io/example-org/example-app-report@{}", new()));
    let log = passes(&rig, &api, 2);
    has(
        &log,
        "waiting at step 3 (the pods): no pod in example's resource tree runs an image from \
         ghcr.io/example-org/example-app",
    );
    assert_eq!(checks(&api), 0);
    *scene.argo.lock().unwrap() = live(&merge);
    scene.argo.lock().unwrap().tree = pods(own(&new()));
    let log = passes(&rig, &api, 3);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
}

/// A deployed app whose one source is its chart, the spec naming `spec` with the values
/// `replicas: 2`, synced at `synced` and last compared with the values `compared`.
fn chart_app(spec: &str, synced: &str, compared: &str) -> Value {
    let source = |values: &str| {
        json!({"repoURL": "https://charts.example.net", "chart": "example-app",
            "targetRevision": spec, "helm": {"values": values}})
    };
    json!({"metadata": {"name": "example"},
        "spec": {"source": source("replicas: 2")},
        "status": {
            "sync": {"status": "Synced", "revision": synced, "comparedTo": {
                "source": source(compared), "destination": {"namespace": "example"}}},
            "health": {"status": "Healthy"},
            "operationState": {"phase": "Succeeded", "operation": {"sync": {"revision": synced}},
                "syncResult": {"revision": synced, "source": source("replicas: 2")}}}})
}

/// The deployed app waits as each of `waits` and then deploys as `good`.
fn waits_then_deploys(rig: &Rig, api: &StandIn, scene: &Scene, waits: &[Value], good: Value) {
    for app in waits {
        scene.argo.lock().unwrap().app = app.clone();
        let log = passes(rig, api, 2);
        has(&log, "waiting at step 2 (the deployed app)");
        assert_eq!(checks(api), 0, "{app}");
    }
    scene.argo.lock().unwrap().app = good;
    let log = passes(rig, api, 3);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
}

#[test]
fn a_chart_only_app_is_synced_on_the_releases_chart_version() {
    let rig = Rig::new();
    let (api, scene, merge) = waiting_at_the_pods(&rig);
    let stale = chart_app("1.4.1", "1.4.1", "replicas: 1");
    let mut argo = live(&merge);
    argo.app = stale.clone();
    *scene.argo.lock().unwrap() = argo;
    let log = passes(&rig, &api, 2);
    has(
        &log,
        "Argo CD has not compared it with the sources the spec names now",
    );
    let current = "replicas: 2";
    let mut never = chart_app("1.4.1", "1.4.1", current);
    never["status"]["sync"]["comparedTo"] = Value::Null;
    let mut unsynced = chart_app("1.4.1", "1.4.1", current);
    unsynced["status"]["sync"]["status"] = json!("OutOfSync");
    waits_then_deploys(
        &rig,
        &api,
        &scene,
        &[
            chart_app("1.4.0", "1.4.0", current),
            chart_app("1.4.1", "1.4.0", current),
            never,
            unsynced,
        ],
        chart_app("1.4.1", "1.4.1", current),
    );
}

#[test]
fn a_chart_only_app_of_a_release_without_a_chart_is_synced_on_its_core_version() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.app = chart_app("0.122.0", "0.122.0", "replicas: 2");
    let (api, scene) = serve_deploy(&rig, argo);
    without_a_chart(&rig, &forge, &merge);
    passes(&rig, &api, 4);
    // Several charts: Argo CD lists their revisions, and an empty `source` in the comparison.
    let sources = json!([
        {"repoURL": "https://charts.example.net", "chart": "example-app",
            "targetRevision": "0.123.0"},
        {"repoURL": "https://charts.example.net", "chart": "example-cache",
            "targetRevision": "7.0.0"}
    ]);
    let several = |first: &str| {
        let mut app = chart_app("0.123.0", first, "");
        app["spec"] = json!({ "sources": sources });
        app["status"]["sync"] = json!({"status": "Synced", "revisions": [first, "7.0.0"],
            "comparedTo": {"source": {"repoURL": ""}, "sources": sources}});
        app
    };
    waits_then_deploys(
        &rig,
        &api,
        &scene,
        &[
            chart_app("0.122.0", "0.122.0", "replicas: 2"),
            chart_app("0.123.0", "0.123.0", "replicas: 1"),
            several("0.122.0"),
        ],
        several("0.123.0"),
    );
}

#[test]
fn a_release_chart_listed_after_another_is_the_one_checked() {
    let rig = Rig::new();
    let (api, scene, merge) = waiting_at_the_pods(&rig);
    // The cache's chart comes first everywhere; the app's own is at `synced` and ran on `ran`.
    let app = |synced: &str, ran: &str| {
        let sources = |own: &str| {
            json!([
                {"repoURL": "https://charts.example.net", "chart": "example-cache",
                    "targetRevision": "7.0.0"},
                {"repoURL": "https://charts.example.net", "chart": "example-app",
                    "targetRevision": own}
            ])
        };
        let mut app = chart_app("1.4.1", synced, "");
        app["spec"] = json!({"sources": sources("1.4.1")});
        app["status"]["sync"] = json!({"status": "Synced", "revisions": ["7.0.0", synced],
            "comparedTo": {"source": {"repoURL": ""}, "sources": sources("1.4.1")}});
        app["status"]["operationState"] = json!({"phase": "Succeeded", "operation": {"sync":
            {"revisions": ["7.0.0", ran], "sources": sources(ran)}}});
        app
    };
    *scene.argo.lock().unwrap() = live(&merge);
    waits_then_deploys(
        &rig,
        &api,
        &scene,
        &[app("1.4.0", "1.4.0"), app("1.4.1", "1.4.0")],
        app("1.4.1", "1.4.1"),
    );
}

#[test]
fn an_app_with_a_source_that_is_no_chart_or_with_none_is_judged_by_its_commit() {
    for listed in [true, false] {
        let rig = Rig::new();
        let (api, scene, merge) = waiting_at_the_pods(&rig);
        let at = |commit: &str| {
            let mut app = deployed(commit);
            if listed {
                app["status"]["sync"]["comparedTo"] = json!({"sources": app["spec"]["sources"]});
            } else {
                app["spec"] = json!({});
            }
            app
        };
        *scene.argo.lock().unwrap() = live(&merge);
        waits_then_deploys(&rig, &api, &scene, &[at(&sha(40))], at(&merge));
    }
}

#[test]
fn a_failed_probe_fails_at_step_4() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    merged.probe(&merge, "failure");
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "the deploy of v0.123.0 failed at step 4 (the probe): the probe run 610 ended failure",
    );
    assert_eq!(checks(&api), 0);
}

/// The live check through step 4 and the turn as the transport answers it: the deploy's line.
fn turn(answer: Turn, secret: &str) -> String {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    scene.turns.lock().unwrap().push_back(answer);
    fs::write(rig.path("check-secret"), secret).unwrap();
    let log = passes(&rig, &api, 5);
    let line = deploy_lines(&log)
        .into_iter()
        .find(|l| l.contains(": deployed v0.123.0") || l.contains("the deploy of v0.123.0"))
        .unwrap_or_else(|| panic!("no outcome in:\n{log}"))
        .to_owned();
    assert_eq!(checks(&api), 1, "{log}");
    line
}

#[test]
fn a_turn_that_answered_passes_step_5() {
    let line = turn(Turn::Answered, "s3cret\n");
    assert!(line.contains("deployed v0.123.0"), "{line}");
}

// Each retry can span several rounds. Wait for the attempts and the outcome.
fn retried_turn(rig: &Rig, api: &StandIn, attempts: usize) -> String {
    let runner = start(rig, api);
    for attempt in 1..=attempts {
        calls(api, "/webhooks/check", attempt);
    }
    until(|| {
        told(api)
            .iter()
            .any(|line| line.contains("deployed v0.123.0"))
            .then_some(())
    });
    text(&runner.stop()).1
}

#[test]
fn a_gateway_reloading_then_busy_then_disconnected_can_answer() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    scene
        .turns
        .lock()
        .unwrap()
        .extend([Turn::Failed, Turn::Busy, Turn::Never]);
    let log = retried_turn(&rig, &api, 4);
    for reason in [
        "HTTP 502, outcome failed, errorType model",
        "busy (HTTP 503)",
        "no answer:",
    ] {
        has(
            &log,
            &format!("waiting at step 5 (one real turn): {reason}"),
        );
    }
    has(&log, "deployed v0.123.0");
    assert_eq!(checks(&api), 4);
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
}

#[test]
fn a_wrong_secret_is_refused_and_fails_step_5() {
    let line = turn(Turn::Answered, "not-the-secret\n");
    assert!(
        line.ends_with("failed at step 5 (one real turn): refused (HTTP 401)"),
        "{line}"
    );
}

#[test]
fn a_refusal_with_a_body_ends_the_turn_without_a_retry() {
    for status in [400, 401, 408, 413] {
        let line = turn(Turn::Refused(status), "s3cret\n");
        assert!(
            line.ends_with(&format!(
                "failed at step 5 (one real turn): refused (HTTP {status})"
            )),
            "{line}"
        );
    }
}

#[test]
fn a_deploy_table_not_enabled_deploys_nothing() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace("enabled = true", "enabled = false"));
    let log = passes(&rig, &api, 3);
    assert_eq!(deploy_lines(&log), Vec::<&str>::new());
    assert_eq!(deploy_writes(&rig), Vec::<String>::new());
}

#[test]
fn a_release_naming_no_digest_for_the_whole_image_tag_fails_with_nothing_dispatched() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    forge.answer(
        &format!("repos/{REPO}/releases/tags/v0.123.0"),
        json!({"body": format!("## Container images\n- `{IMAGE}-debug@{}`\n", new())}),
    );
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 2);
    has(&log, &format!("v0.123.0 names no digest for {IMAGE}"));
    assert_eq!(deploy_writes(&rig), Vec::<String>::new());
}

#[test]
fn a_refused_dispatch_holds_the_deploy_without_a_failure() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    fs::write(
        forge.0.join("write-error"),
        "could not create workflow dispatch event: HTTP 422: Unexpected inputs provided",
    )
    .unwrap();
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 3);
    has(&log, "ship refused: ");
    assert!(stuck::told_stuck(&rig).is_empty());
    assert_eq!(deploy_writes(&rig), vec![dispatch(&sha(40))]);
}

#[test]
fn a_dispatch_with_no_clear_answer_is_waited_for_then_fails_unseen() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    fs::write(forge.0.join("write-error"), "HTTP 502: Bad Gateway").unwrap();
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 3);
    has(&log, "the ship dispatch got no clear answer");
    has(&log, "waiting for the run of");
    assert_eq!(deploy_writes(&rig), vec![dispatch(&sha(40))]);
    backdate(&rig, "at", 31 * 60);
    let log = passes(&rig, &api, 2);
    has(&log, "no run listed for");
    assert_eq!(deploy_writes(&rig).len(), 1);
}

#[test]
fn a_redirect_and_an_extra_key_are_retried_without_following_the_redirect() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    let elsewhere = StandIn::start(|_, _| (200, r#"{"outcome":"answered"}"#));
    scene.turns.lock().unwrap().extend([
        Turn::Moved(format!("{}/webhooks/check", elsewhere.url)),
        Turn::AnsweredWithError,
    ]);
    let log = retried_turn(&rig, &api, 3);
    has(&log, "waiting at step 5 (one real turn): HTTP 307");
    has(&log, "HTTP 200, outcome answered, errorType model");
    has(&log, "deployed v0.123.0");
    assert_eq!(checks(&api), 3);
    assert_eq!(elsewhere.requests().len(), 0);
}

#[test]
fn argo_redirects_are_not_followed_and_its_headers_stay_with_its_origin() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let elsewhere = StandIn::start(|_, _| (200, "{}"));
    let mut argo = live(&merge);
    argo.moved = Some(elsewhere.url.clone());
    let (api, _) = serve_deploy(&rig, argo);
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "waiting at step 1 (the parent app): Argo CD: /api/v1/applications/example-parent answered HTTP 307",
    );
    assert_eq!(elsewhere.requests().len(), 0);
    assert_eq!(checks(&api), 0);
}

#[test]
fn a_server_error_reading_the_resource_tree_pauses_step_3() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = Value::Null;
    let (api, _) = serve_deploy(&rig, argo);
    let log = passes(&rig, &api, 4);
    let cause = "Argo CD: /api/v1/applications/example/resource-tree answered HTTP 500";
    assert!(has(&log, "no answer at step 3 (the pods)").contains(cause));
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    has(&log, "no answer at step 3 (the pods)");
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
    assert_eq!(checks(&api), 0);
}

#[test]
fn a_merge_an_hour_old_when_the_loop_first_sees_it_is_deployed() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    merged.squash(&merge, &sha(40), 502, unix_now() - 3600);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 5);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(checks(&api), 1);
}

#[test]
fn thirty_minutes_of_looking_when_the_steps_hold_fail_without_a_turn() {
    let rig = Rig::new();
    let (api, scene, merge) = waiting_at_the_pods(&rig);
    ends_in(&rig, 0);
    *scene.argo.lock().unwrap() = live(&merge);
    let log = passes(&rig, &api, 2);
    has(
        &log,
        "the deploy of v0.123.0 failed at step 5 (one real turn): not sent: the 30 minutes of \
         looking from the merge ran out",
    );
    assert!(!log.contains("deployed v0.123.0"), "{log}");
    assert_eq!(checks(&api), 0);
}

/// A merged deploy whose pods still run the old digest, and the passes that see it.
fn waiting_at_the_pods(rig: &Rig) -> (StandIn, Scene, String) {
    let (_, _, merge) = ready(rig);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, scene) = serve_deploy(rig, argo);
    let log = passes(rig, &api, 4);
    has(&log, "waiting at step 3 (the pods)");
    (api, scene, merge)
}

#[test]
fn a_loop_stopped_for_an_hour_after_the_merge_finishes_the_live_check() {
    let rig = Rig::new();
    let (api, scene, merge) = waiting_at_the_pods(&rig);
    // An hour passes with no loop: only the merge is older.
    backdate(&rig, "since", 60 * 60);
    let log = passes(&rig, &api, 2);
    has(&log, "waiting at step 3 (the pods)");
    *scene.argo.lock().unwrap() = live(&merge);
    let log = passes(&rig, &api, 3);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
}

#[test]
fn time_with_no_answer_from_argo_or_the_forge_does_not_count() {
    for (argo_silent, saw) in [
        (true, "no answer at step 1 (the parent app)"),
        (false, "no answer at step 4 (the probe)"),
    ] {
        let rig = Rig::new();
        let (api, scene, merge) = waiting_at_the_pods(&rig);
        // The merge is an hour old, and one minute of looking is left.
        backdate(&rig, "since", 60 * 60);
        ends_in(&rig, 60);
        let silent = rig.path("home/gh/silent");
        let mut argo = live(&merge);
        if argo_silent {
            argo.fault = Some(Fault::Silent);
        } else {
            fs::write(&silent, "").unwrap();
        }
        *scene.argo.lock().unwrap() = argo;
        let before = spent(&rig);
        let log = passes(&rig, &api, 4);
        has(&log, saw);
        assert_eq!(spent(&rig), before, "{log}");
        // Not even the last of the minutes ends it while nothing answers.
        ends_in(&rig, 0);
        let log = passes(&rig, &api, 2);
        assert!(!log.contains("failed at step"), "{log}");
        ends_in(&rig, 60);
        *scene.argo.lock().unwrap() = live(&merge);
        if !argo_silent {
            fs::remove_file(&silent).unwrap();
        }
        let log = passes(&rig, &api, 3);
        has(&log, &format!("{REPO}: deployed v0.123.0"));
    }
}

#[test]
fn server_errors_and_rate_limits_pause_an_hour_of_live_checks() {
    let rig = Rig::new();
    let (api, scene, merge) = waiting_at_the_pods(&rig);
    backdate(&rig, "since", 3600);
    ends_in(&rig, 60);
    let before = spent(&rig);
    for code in [502, 429] {
        scene.argo.lock().unwrap().fault = Some(Fault::Refused(code));
        let log = passes(&rig, &api, 2);
        assert!(has(&log, "no answer at step 1").contains(&format!("HTTP {code}")));
        assert_eq!(spent(&rig), before);
    }
    *scene.argo.lock().unwrap() = live(&merge);
    let forge = Forge(rig.path("home/gh"));
    let error = forge.file(&probe_runs(&merge), "error");
    for why in ["HTTP 503", "HTTP 429", "HTTP 403: API rate limit exceeded"] {
        fs::write(&error, why).unwrap();
        let log = passes(&rig, &api, 2);
        assert!(has(&log, "no answer at step 4").contains(why));
        assert_eq!(spent(&rig), before);
    }
    fs::write(&error, "HTTP 403: forbidden").unwrap();
    has(&passes(&rig, &api, 2), "waiting at step 4");
    assert!(spent(&rig) > before);
    fs::remove_file(error).unwrap();
    has(&passes(&rig, &api, 3), "deployed v0.123.0");
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
}

/// One loop's looks are answered, then Argo CD or the forge falls silent: neither the silent
/// passes nor the wait before the first of them counts, and the deploy finishes after.
fn an_outage_under_one_loop(silence: impl Fn(&Rig, &Scene, bool)) {
    let rig = Rig::new();
    let (api, scene, _) = waiting_at_the_pods(&rig);
    let first = spent(&rig);
    let runner = rig.run(&api, "2");
    let before = until(|| Some(spent(&rig)).filter(|now| *now != first));
    // Now, and not from the start of the next pass: the wait to it is the time in question.
    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    silence(&rig, &scene, true);
    word::more(&api, 3);
    assert_eq!(spent(&rig), before);
    silence(&rig, &scene, false);
    until(|| {
        let told = told(&api);
        let deployed = told.iter().any(|line| line.contains("deployed v0.123.0"));
        deployed.then_some(())
    });
    has(&text(&runner.stop()).1, "no answer at step");
}

#[test]
fn an_argo_falling_silent_between_two_looks_counts_nothing() {
    an_outage_under_one_loop(|_, scene, silent| {
        scene.argo.lock().unwrap().fault = silent.then_some(Fault::Silent);
    });
}

#[test]
fn a_forge_falling_silent_between_two_looks_counts_nothing() {
    an_outage_under_one_loop(|rig, _, silent| {
        let file = rig.path("home/gh/silent");
        if silent {
            fs::write(file, "").unwrap();
        } else {
            fs::remove_file(file).unwrap();
        }
    });
}

#[test]
fn worker_passes_during_a_round_do_not_break_the_live_check_clock() {
    let rig = Rig::new();
    let (api, _, _) = waiting_at_the_pods(&rig);
    let reports = word::reports(&api).len();
    let held = api.hold(1, |req| req.path == FACTS && req.method == "PUT");
    let runner = rig.run(&api, "2");
    until(|| (word::reports(&api).len() > reports).then_some(()));
    let before = spent(&rig);
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 2);
    drop(held);
    until(|| (word::reports(&api).len() >= reports + 2).then_some(()));
    let after = spent(&rig);
    runner.stop();
    // Consecutive looks count up to one interval of the wait between them.
    assert!(
        after - before >= Duration::from_secs(2),
        "{before:?} to {after:?}"
    );
}

#[test]
fn a_loop_held_by_a_named_run_during_the_live_check_counts_nothing() {
    let rig = Rig::new();
    let (api, _, _) = waiting_at_the_pods(&rig);
    let first = spent(&rig);
    let runner = rig.run(&api, "5");
    let before = until(|| Some(spent(&rig)).filter(|now| *now != first));
    hold(&rig, 6, || {});
    let after = until(|| Some(spent(&rig)).filter(|now| *now != before));
    // The look itself, and none of the hold: its last pass alone would count 5 seconds.
    assert!(
        after - before < Duration::from_secs(4),
        "{:?}",
        after - before
    );
    runner.stop();
}

#[test]
fn time_before_the_merge_and_a_hold_across_it_count_nothing() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    // The merge run is still going.
    merged.deploy_runs(&[ship_run(502, &sha(40), None)]);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, _) = serve_deploy(&rig, argo);
    let runner = rig.run(&api, "1");
    until(|| (deploy_writes(&rig).len() == 1).then_some(()));
    word::more(&api, 7);
    // It merges as the hold begins, after the loop watched it for 6 seconds and more.
    hold(&rig, 6, || {
        let forge = Forge(rig.path("home/gh"));
        forge.squash(&merge, &sha(40), 502, unix_now());
        forge.deploy_runs(&[ship_run(502, &sha(40), Some("success"))]);
    });
    let seen = until(|| {
        let kept = journal(&rig, "deploy");
        let live = &kept["dekopon"]["flight"]["stage"]["live"];
        (!live.is_null()).then(|| spent(&rig))
    });
    assert!(seen < Duration::from_secs(5), "{seen:?}");
    runner.stop();
}

/// Holds the loop from its passes for `seconds`, as a named run does, once the pass it is in
/// ends and `change` is made.
fn hold(rig: &Rig, seconds: u64, change: impl FnOnce()) {
    let lock = fs::File::open(rig.path("state/cm/demo/passes.lock")).unwrap();
    lock.lock().unwrap();
    change();
    std::thread::sleep(Duration::from_secs(seconds));
}

#[test]
fn an_argo_that_refuses_every_read_still_fails_at_30_minutes() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.fault = Some(Fault::Refused(403));
    let (api, _) = serve_deploy(&rig, argo);
    let cause = "step 1 (the parent app): Argo CD: /api/v1/applications/example-parent answered \
                 HTTP 403";
    let log = whole_second_passes(&rig, &api, 6);
    has(&log, &format!("waiting at {cause}"));
    // Its passes a second apart count, across a restart too.
    let first = spent(&rig);
    assert!(first >= Duration::from_secs(1), "{first:?}");
    whole_second_passes(&rig, &api, 4);
    let second = spent(&rig);
    assert!(second >= first + Duration::from_secs(2), "{second:?}");
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    has(&log, &format!("the deploy of v0.123.0 failed at {cause}"));
}

#[test]
fn the_minutes_the_loop_watched_the_merge_run_count_from_the_merge() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    // The squash landed, and its run is still going.
    merged.deploy_runs(&[ship_run(502, &sha(40), None)]);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, _) = serve_deploy(&rig, argo);
    let runner = rig.run(&api, "1");
    let forge = Forge(rig.path("home/gh"));
    until(|| (deploy_writes(&rig).len() == 1).then_some(()));
    word::more(&api, 5);
    forge.deploy_runs(&[ship_run(502, &sha(40), Some("success"))]);
    word::more(&api, 3);
    let log = text(&runner.stop()).1;
    has(&log, "waiting at step 3 (the pods)");
    // `ready` dates the merge before the loop's first pass. Two passes alone would count 2.
    assert!(spent(&rig) >= Duration::from_secs(5), "{:?}", spent(&rig));
}

/// Points the check at a transport that takes each request and never answers: the requests held.
fn hold_the_turn(rig: &Rig, api: &StandIn) -> Arc<Mutex<Vec<std::net::TcpStream>>> {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/webhooks/check", held.local_addr().unwrap());
    let kept = Arc::new(Mutex::new(Vec::new()));
    let streams = kept.clone();
    std::thread::spawn(move || {
        for stream in held.incoming().flatten() {
            streams.lock().unwrap().push(stream);
        }
    });
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace(&format!("{}/webhooks/check", api.url), &url));
    kept
}

/// The transport's answer to the one request held: the turn ended well.
fn answer_the_turn(kept: &Mutex<Vec<std::net::TcpStream>>) {
    let body = r#"{"outcome":"answered"}"#;
    let length = body.len();
    let answer =
        format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}");
    std::io::Write::write_all(&mut kept.lock().unwrap()[0], answer.as_bytes()).unwrap();
}

// The two loops have distinct demand counters and share the deployment and transport.
fn motorcade_api(rig: &Rig) -> StandIn {
    let root = repositories::filed(rig, "root", "o/r");
    let done = rig.path("home/done");
    let state = rig.basic(vec![lane("build", &["root"], 0, 0)]);
    StandIn::start(move |req, _| match req.path.as_str() {
        "/health" => named::health("0.2.11"),
        "/v1/epochs/demo/cards/root" => (200, root.clone()),
        BOARD if !done.exists() => named::live(json!([named::card("root", "build")])),
        _ => state.answer(req),
    })
}

#[test]
fn repository_takeover_keeps_the_standing_loops_open_turn() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let kept = hold_the_turn(&rig, &api);
    let scoped = motorcade_api(&rig);
    let runner = start(&rig, &api);
    until(|| (!kept.lock().unwrap().is_empty()).then_some(()));
    let holder = named::scoped(&rig, &scoped, "root");
    calls(&scoped, DEMAND, 3);
    assert_eq!(kept.lock().unwrap().len(), 1);
    answer_the_turn(&kept);
    drain::more_passes(&scoped, 3);
    assert!(!turn_open(&rig));
    assert_eq!(requests(&api, ARCHIVE).len(), 1);
    assert!(requests(&scoped, ARCHIVE).is_empty());
    fs::write(rig.path("home/done"), "").unwrap();
    has(
        &text(&holder.finish()).1,
        &format!("{REPO}: deployed v0.123.0"),
    );
    drain::more_passes(&api, 2);
    runner.stop();
    assert_eq!(kept.lock().unwrap().len(), 1);
}

#[test]
fn repository_completion_keeps_the_motorcades_open_turn() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let kept = hold_the_turn(&rig, &api);
    let scoped = motorcade_api(&rig);
    let holder = named::scoped(&rig, &scoped, "root");
    until(|| (!kept.lock().unwrap().is_empty()).then_some(()));
    let runner = start(&rig, &api);
    until(|| rig.status()["waiting_at"].as_u64());
    fs::write(rig.path("home/done"), "").unwrap();
    calls(&api, DEMAND, 3);
    assert_eq!(kept.lock().unwrap().len(), 1);
    answer_the_turn(&kept);
    holder.finish();
    drain::more_passes(&api, 3);
    let log = text(&runner.stop()).1;
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(kept.lock().unwrap().len(), 1);
}

/// A deploy whose turn was cut off: the loop stopped while the transport held it open. Returns
/// the settings that reach the real transport, and the requests held.
fn cut_off(rig: &Rig) -> (StandIn, Scene, String, Arc<Mutex<Vec<std::net::TcpStream>>>) {
    let (_, _, merge) = ready(rig);
    let (api, scene) = serve_deploy(rig, live(&merge));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let kept = hold_the_turn(rig, &api);
    let log = passes(rig, &api, 5);
    has(&log, "waiting for the check's answer");
    assert_eq!(kept.lock().unwrap().len(), 1);
    (api, scene, settings, kept)
}

pub(crate) fn deploy_for_handover(rig: &Rig) -> StandIn {
    let (_, _, merge) = ready(rig);
    serve_deploy(rig, live(&merge)).0
}

pub(crate) fn live_for_ship(rig: &Rig, hold: bool) -> (StandIn, Value, Option<Hold>) {
    let (forge, _, merge) = ready(rig);
    word::wanted_release(&forge);
    let mut app = live(&merge);
    app.tree["nodes"][1]["images"] = json!([IMAGE]);
    let (argo, _) = serve_deploy(rig, app);
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace("enabled = true", "enabled = false"));
    let mut wait = word::fact("running", "live", "dekopon");
    wait["version"] = json!("0.122.0");
    let comparison = hold.then(|| forge.hold(&word::comparison_path(REPO, 10, 30)));
    (argo, wait, comparison)
}

#[test]
fn another_loop_cannot_repeat_an_open_turn_between_rounds() {
    let rig = Rig::new();
    let api = deploy_for_handover(&rig);
    let held = api.hold(1, |req| req.path == "/webhooks/check");
    let first = rig.run(&api, "2");
    calls(&api, "/webhooks/check", 1);
    word::more(&api, 1);
    let other_api = rig.basic(vec![]).serve();
    let other = start(&rig, &other_api);
    calls(&other_api, DEMAND, 5);
    other.stop();
    assert_eq!(checks(&api), 1);
    drop(held);
    until(|| {
        told(&api)
            .iter()
            .any(|line| line.contains("deployed v0.123.0"))
            .then_some(())
    });
    first.stop();
    assert_eq!(checks(&api), 1);
}

#[test]
fn a_turn_cut_off_by_a_restart_is_asked_again_and_deploys() {
    let rig = Rig::new();
    let (api, _, settings, kept) = cut_off(&rig);
    has(&passes(&rig, &api, 3), "waiting for the check's answer");
    assert_eq!(kept.lock().unwrap().len(), 2);
    // The loop was down longer than a turn can stay open.
    restage(&rig, |stage| {
        stage["asked"]["started"]["sent"] = json!(unix_now() - 660);
    });
    rig.settings(&settings);
    let log = passes(&rig, &api, 3);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(checks(&api), 1);
}

/// Five seconds of the turn's own ten minutes remain.
fn nearly_out_of_turn_time(rig: &Rig) -> u64 {
    let first = unix_now() - 595;
    restage(rig, |stage| {
        let turn = &mut stage["asked"]["started"];
        turn["sent"] = json!(first);
        turn["spent"] = json!(Duration::from_secs(595));
    });
    first
}

#[test]
fn a_drain_after_a_502_leaves_the_retry_to_the_next_loop() {
    let rig = Rig::new();
    let _cut = cut_off(&rig);
    drain::hold_workers(&rig);
    let build = lane("build", &["card-1"], 1, 0);
    let (api, scene) = serve_deploy_beside(&rig, live(&sha(42)), vec![build]);
    scene.turns.lock().unwrap().push_back(Turn::Failed);
    let reply = api.hold(1, |req| req.path == "/webhooks/check");
    let first = nearly_out_of_turn_time(&rig);
    let runner = start(&rig, &api);
    drain::held(&rig, &api);
    calls(&api, "/webhooks/check", 1);
    runner.signal("TERM");
    drop(reply);
    until(|| (unix_now() >= first + 601).then_some(()));
    drain::more_passes(&api, 3);
    drain::let_go(&rig);
    let log = text(&runner.finish()).1;
    has(&log, "waiting at step 5 (one real turn): HTTP 502");
    has(&log, "this loop is stopping, so the next one asks the turn");
    assert_eq!(checks(&api), 1);
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))], "{log}");
    has(&passes(&rig, &api, 3), "deployed v0.123.0");
    assert_eq!(checks(&api), 2);
}

#[test]
fn argo_and_forge_outages_between_turn_attempts_pause_the_retry() {
    let rig = Rig::new();
    let (api, scene, settings, _) = cut_off(&rig);
    rig.settings(&settings);
    scene.turns.lock().unwrap().push_back(Turn::Failed);
    let reply = api.hold(1, |req| req.path == "/webhooks/check");
    // Cross ten minutes since the first send, but leave a minute for the open request.
    let first = unix_now() - 595;
    restage(&rig, |stage| {
        let turn = &mut stage["asked"]["started"];
        turn["sent"] = json!(first);
        turn["spent"] = json!(Duration::from_secs(540));
    });
    let runner = start(&rig, &api);
    calls(&api, "/webhooks/check", 1);
    scene.argo.lock().unwrap().fault = Some(Fault::Refused(502));
    drop(reply);
    let failed_turn = || {
        let live = &journal(&rig, "deploy")["dekopon"]["flight"]["stage"]["live"];
        let reason = live["checks"][4]["reason"].as_str().unwrap();
        reason.contains("HTTP 502, outcome failed").then(|| {
            serde_json::from_value::<Duration>(live["asked"]["started"]["spent"].clone()).unwrap()
        })
    };
    let before = until(failed_turn);
    word::more(&api, 3);
    assert_eq!(failed_turn(), Some(before));
    let forge = Forge(rig.path("home/gh"));
    let error = forge.file(&probe_runs(&sha(42)), "error");
    fs::write(&error, "HTTP 403: API rate limit exceeded").unwrap();
    scene.argo.lock().unwrap().fault = None;
    until(|| (unix_now() >= first + 601).then_some(()));
    word::more(&api, 3);
    assert_eq!(failed_turn(), Some(before));
    assert_eq!(checks(&api), 1);
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
    fs::remove_file(error).unwrap();
    word::more(&api, 4);
    let log = text(&runner.stop()).1;
    has(&log, "waiting at step 5 (one real turn): HTTP 502");
    has(&log, "no answer at step 1");
    has(&log, "no answer at step 4");
    has(&log, "deployed v0.123.0");
    assert_eq!(checks(&api), 2);
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
}

#[test]
fn the_turn_clock_runs_between_attempts_and_reports_the_last_reply() {
    let rig = Rig::new();
    let (api, scene, settings, _) = cut_off(&rig);
    rig.settings(&settings);
    scene.turns.lock().unwrap().push_back(Turn::Failed);
    let reply = api.hold(1, |req| req.path == "/webhooks/check");
    let first = nearly_out_of_turn_time(&rig);
    let runner = start(&rig, &api);
    calls(&api, "/webhooks/check", 1);
    // The checks hold, but reading the probe takes the remaining time.
    Forge(rig.path("home/gh")).slow(&probe_runs(&sha(42)), 6);
    drop(reply);
    until(|| (deploy_writes(&rig).len() == 2).then_some(()));
    assert!(unix_now() >= first + 600);
    let log = text(&runner.stop()).1;
    let failed = has(&log, "failed at step 5 (one real turn)");
    assert!(
        failed.contains("HTTP 502, outcome failed, errorType model"),
        "{failed}"
    );
    assert_eq!(checks(&api), 1);
    assert_eq!(
        deploy_writes(&rig),
        [dispatch(&sha(40)), dispatch_back(&sha(42))]
    );
}

#[test]
fn a_hanging_turn_reverts_once_ten_minutes_from_the_first_send() {
    let rig = Rig::new();
    let (api, _, _, kept) = cut_off(&rig);
    let first = nearly_out_of_turn_time(&rig);
    let runner = start(&rig, &api);
    until(|| (kept.lock().unwrap().len() == 2).then_some(()));
    assert!(unix_now() < first + 600);
    assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
    until(|| (deploy_writes(&rig).len() == 2).then_some(()));
    assert!(unix_now() >= first + 600);
    let log = text(&runner.stop()).1;
    has(&log, "failed at step 5 (one real turn): no answer");
    passes(&rig, &api, 2);
    assert_eq!(kept.lock().unwrap().len(), 2);
    assert_eq!(
        deploy_writes(&rig),
        [dispatch(&sha(40)), dispatch_back(&sha(42))]
    );
}

#[test]
fn an_old_turn_journal_keeps_the_first_send_or_the_answer() {
    let rig = Rig::new();
    let (api, _, settings, held) = cut_off(&rig);
    for legacy in ["once", "again"] {
        let sent = unix_now() - 400;
        restage(&rig, |stage| {
            stage["asked"] = json!({legacy: {"sent":sent}})
        });
        has(&passes(&rig, &api, 3), "waiting for the check's answer");
        restage(&rig, |stage| {
            assert_eq!(stage["asked"]["started"]["sent"], sent)
        });
    }
    restage(&rig, |stage| stage["asked"] = json!("cut"));
    let now = unix_now();
    has(&passes(&rig, &api, 3), "waiting for the check's answer");
    restage(&rig, |stage| {
        assert!(stage["asked"]["started"]["sent"].as_u64().unwrap() >= now);
        stage["asked"] = json!("answered");
    });
    assert_eq!(held.lock().unwrap().len(), 4);
    rig.settings(&settings);
    has(&passes(&rig, &api, 2), "deployed v0.123.0");
    assert_eq!(checks(&api), 0);
}

#[test]
fn a_turn_whose_end_cannot_be_kept_at_once_is_not_asked_again() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let kept = hold_the_turn(&rig, &api);
    let runner = start(&rig, &api);
    until(|| (kept.lock().unwrap().len() == 1).then_some(()));
    // Nothing can be written where `deploy.json` is staged while the turn ends.
    let part = rig.path("state/cm/demo/deploy.part");
    until(|| fs::create_dir(&part).ok());
    answer_the_turn(&kept);
    word::more(&api, 4);
    fs::remove_dir(&part).unwrap();
    until(|| {
        told(&api)
            .iter()
            .any(|line| line.contains("deployed v0.123.0"))
            .then_some(())
    });
    let log = text(&runner.stop()).1;
    has(&log, "deployed v0.123.0");
    assert_eq!(kept.lock().unwrap().len(), 1);
}

#[test]
fn distinct_turns_get_separate_windows_and_keep_completed_answers() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    beside(&rig, &forge, &["rain"]);
    forge.pins_at(&merge, &together(&["rain"], false).join("\n"));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let settings = settings.replacen("check-secret", "another-key", 1);
    fs::write(rig.path("another-key"), SECRET).unwrap();
    rig.settings(&settings);
    let kept = hold_the_turn(&rig, &api);
    passes(&rig, &api, 5);
    assert_eq!(kept.lock().unwrap().len(), 1);
    let first = unix_now() - 400;
    restage(&rig, |stage| {
        stage["asked"]["started"]["sent"] = json!(first)
    });
    rig.settings(&settings);
    scene
        .turns
        .lock()
        .unwrap()
        .extend([Turn::Busy, Turn::Answered]);
    let _hold = api.hold(3, |req| req.path == "/webhooks/check");
    let runner = start(&rig, &api);
    calls(&api, "/webhooks/check", 3);
    let log = text(&runner.stop()).1;
    has(&log, "waiting at step 5 (one real turn): busy (HTTP 503)");
    restage(&rig, |stage| {
        assert_eq!(stage["answered"], 1);
        assert!(stage["asked"]["started"]["sent"].as_u64().unwrap() > first);
    });
    has(&passes(&rig, &api, 3), "deployed v0.123.0");
    assert_eq!(checks(&api), 4);
}

#[test]
fn a_slow_probe_read_with_seconds_left_sends_no_turn() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, scene) = serve_deploy(&rig, argo);
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 3 (the pods)");
    // Steps 1 to 4 hold with 4 seconds left, and the probe takes 6 seconds to read.
    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    forge.slow(&probe_runs(&merge), 6);
    ends_in(&rig, 4);
    let log = passes(&rig, &api, 2);
    has(
        &log,
        "the deploy of v0.123.0 failed at step 5 (one real turn): not sent: the 30 minutes of \
         looking from the merge ran out",
    );
    assert!(!log.contains("deployed v0.123.0"), "{log}");
    assert_eq!(checks(&api), 0);
}

/// The deploy notices the webhook took.
fn deploy_told(api: &StandIn) -> Vec<String> {
    told(api)
        .into_iter()
        .filter(|t| t.contains("the deploy of v0.123.0"))
        .collect()
}

fn rollback(rig: &Rig, merge: &str) -> String {
    stage_rollback(&Forge(rig.path("home/gh")), merge)
}

fn stage_rollback(forge: &Forge, merge: &str) -> String {
    let back = sha(46);
    let merged = forge.after();
    merged.deploy_runs(&[ship_run(512, merge, Some("success"))]);
    merged.squash(&back, merge, 512, unix_now());
    merged.pins_at(&back, &pins(true));
    merged.probe(&back, "success");
    merged.main_at(&back);
    back
}

/// A deploy that fails at step 3, its pods' init container on the old digest, and the passes
/// that fail it.
fn failing_step_3(rig: &Rig) -> (StandIn, Scene, String) {
    let (_, _, merge) = ready(rig);
    let mut argo = live(&merge);
    argo.tree = tree(&new(), &old());
    let (api, scene) = serve_deploy(rig, argo);
    passes(rig, &api, 4);
    ends_in(rig, 0);
    (api, scene, merge)
}

#[test]
fn a_deploy_failing_step_3_is_rolled_back_once_checked_and_told_once() {
    let rig = Rig::new();
    let (api, scene, merge) = failing_step_3(&rig);
    let back = rollback(&rig, &merge);
    let log = passes(&rig, &api, 3);
    has(
        &log,
        "the deploy of v0.123.0 failed at step 3 (the pods): pod example-app-7c9d runs",
    );
    has(&log, "putting back v0.122.0 after v0.123.0");
    *scene.argo.lock().unwrap() = put_back(&back);
    let log = passes(&rig, &api, 6);
    assert_eq!(
        deploy_writes(&rig),
        vec![dispatch(&sha(40)), dispatch_back(&merge),]
    );
    let line = format!(
        "{REPO}: the deploy of v0.123.0 failed at step 3 (the pods): pod example-app-7c9d runs \
         ghcr.io/example-org/example-app@{}, not {}; it merged as {merge}. Rolled back to \
         v0.122.0, merged as {back}: its live check passed. {UNTIL}",
        old(),
        new()
    );
    has(&log, &line);
    assert_eq!(deploy_told(&api), vec![line]);
    assert_eq!(checks(&api), 1);
    // The rolled-back release is not deployed again, nor checked, nor told, across a restart.
    let log = passes(&rig, &api, 3);
    assert_eq!(deploy_writes(&rig).len(), 2, "{log}");
    assert_eq!(checks(&api), 1);
    assert_eq!(deploy_told(&api).len(), 1);
    let kept = &journal(&rig, "deploy")["dekopon"];
    assert_eq!(kept["flight"], Value::Null);
    assert_eq!(kept["ended"][0]["tag"], "v0.123.0");
    // The app runs, and the deploy still needs someone.
    let stuck = stuck::told_stuck(&rig);
    assert_eq!(stuck.len(), 1, "{stuck:?}");
    let named = ["part", "state", "version"].map(|key| stuck[0][key].as_str().unwrap());
    assert_eq!(named, ["deploy", "failed", "0.123.0"]);
    assert!(stuck[0]["what"].as_str().unwrap().contains("Rolled back"));
}

#[test]
fn a_rollback_whose_live_check_fails_stops_and_says_the_app_needs_the_owner() {
    let rig = Rig::new();
    let (api, scene, merge) = failing_step_3(&rig);
    let back = rollback(&rig, &merge);
    passes(&rig, &api, 3);
    // The rollback merged, and its pods still run the failed release's image.
    let mut argo = put_back(&back);
    argo.tree = tree(&new(), &new());
    *scene.argo.lock().unwrap() = argo;
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "waiting at step 3 (the pods): pod example-app-7c9d runs",
    );
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    let line = has(
        &log,
        &format!(
            "Rolled back to v0.122.0, merged as {back}: its live check failed at step 3 (the \
             pods): pod example-app-7c9d runs"
        ),
    )
    .to_owned();
    assert!(
        line.ends_with(&format!(
            "Nothing more is tried: the app is down and needs the owner. {UNTIL}"
        )),
        "{line}"
    );
    let told = deploy_told(&api);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(line.ends_with(&told[0]), "{line}");
    // Nothing more: no second rollback, no deploy forward, on later passes.
    passes(&rig, &api, 3);
    assert_eq!(
        deploy_writes(&rig),
        vec![dispatch(&sha(40)), dispatch_back(&merge),]
    );
    assert_eq!(checks(&api), 0);
    assert_eq!(deploy_told(&api).len(), 1);
}

#[test]
fn a_probe_revert_already_on_main_is_checked_and_nothing_opened() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    // The probe failed and reverted the pins on main as `sha(47)`, whose own probe passed.
    let reverted = sha(47);
    merged.probe(&merge, "failure");
    let tip = sha(48);
    merged.main_at(&tip);
    merged.parent_of(&tip, &reverted);
    merged.pins_at(&tip, &pins(true));
    merged.parent_of(&reverted, &merge);
    merged.pins_at(&reverted, &pins(true));
    merged.probe(&reverted, "success");
    let (api, scene) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "the deploy of v0.123.0 failed at step 4 (the probe): the probe run 610 ended failure",
    );
    has(
        &log,
        &format!(
            "pins changed on main at {reverted} after the failed deploy. Checking dekopon v0.122.0"
        ),
    );
    *scene.argo.lock().unwrap() = put_back(&reverted);
    let log = passes(&rig, &api, 4);
    let line = format!(
        "{REPO}: the deploy of v0.123.0 failed at step 4 (the probe): the probe run 610 ended \
         failure; it merged as {merge}. Main pins v0.122.0 at {reverted}: \
         its live check passed. {UNTIL}"
    );
    has(&log, &line);
    assert_eq!(deploy_told(&api), vec![line]);
    assert_eq!(deploy_writes(&rig), vec![dispatch(&sha(40))]);
    assert_eq!(checks(&api), 1);
}

/// A deploy failing step 5, its turn failing, with an owner card folder and no editor grant, and
/// the previous release declaring `was`.
fn across_a_schema_move(was: Option<&str>) -> (Rig, StandIn, String, PathBuf) {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    forge.schema("v0.122.0", was);
    forge.schema("v0.123.0", Some("4"));
    let (api, scene) = serve_deploy(&rig, live(&merge));
    scene.turns.lock().unwrap().push_back(Turn::Refused(401));
    let files = [
        ("cards/README", "cards\n"),
        ("demo/z.md", "z\n"),
        ("older/w.md", "w\n"),
    ];
    let ledger = repository(&rig.path("ledger"), &files);
    let cards = ledger.join("cards");
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace(
        "webhook_file = \"hook-url\"",
        &format!(
            "webhook_file = \"hook-url\"\nowner_cards = \"{}\"",
            cards.display()
        ),
    ));
    (rig, api, merge, cards)
}

/// The owner card file `file` opens with the name of the card it is, and relies on nothing.
fn names_itself(file: &str, card: &str) {
    let header = format!("+++\nname = \"cmrn:demo:card/{card}\"\nrelies_on = []\n");
    assert!(file.starts_with(&header), "{file}");
}

fn stays_up(was: Option<&str>, declared: &str) {
    let (rig, api, merge, _) = across_a_schema_move(was);
    let log = passes(&rig, &api, 6);
    assert_eq!(deploy_writes(&rig), vec![dispatch(&sha(40))]);
    let created = requests(&api, &format!("/v1/epochs/demo/cards/{CARD}/register"));
    assert_eq!(created.len(), 1, "{log}");
    assert_eq!(created[0].json()["lane"], "disputes");
    let file = sh(
        &rig.path("ledger/origin.git"),
        &["show", &format!("main:store/factory/cards/demo/{CARD}.md")],
    );
    names_itself(&file, CARD);
    let moved = format!("v0.122.0 declares store schema {declared} and v0.123.0 declares \"4\"");
    for text in [
        "classes = [\"owner-question\"]",
        "step 5 (one real turn)",
        &merge,
        &moved,
    ] {
        assert!(file.contains(text), "{text:?} not in {file}");
    }
    let line = format!(
        "{REPO}: the deploy of v0.123.0 failed at step 5 (one real turn): refused (HTTP 401); \
         it merged as {merge}. No rollback: {moved}, and a release \
         refuses a newer store at start. v0.123.0 stays up; owner card {CARD}. {UNTIL}"
    );
    has(&log, &line);
    assert_eq!(deploy_told(&api), vec![line]);
    // Nothing more on later passes.
    passes(&rig, &api, 2);
    assert_eq!(deploy_writes(&rig).len(), 1);
    assert_eq!(
        requests(&api, &format!("/v1/epochs/demo/cards/{CARD}/register")).len(),
        1
    );
    assert_eq!(deploy_told(&api).len(), 1);
}

#[test]
fn a_deploy_failing_step_5_across_a_schema_move_stays_up_and_files_one_owner_card() {
    stays_up(Some("3"), "\"3\"");
}

#[test]
fn a_previous_release_with_no_schema_file_is_not_rolled_back_to() {
    stays_up(None, "none");
}

#[test]
fn a_refused_rollback_is_not_tried_again_and_the_failed_release_stays_up() {
    let rig = Rig::new();
    let (api, _, merge) = failing_step_3(&rig);
    fs::write(
        rig.path("home/gh/write-error"),
        "could not create workflow dispatch event: HTTP 422: Unexpected inputs provided",
    )
    .unwrap();
    let log = passes(&rig, &api, 4);
    let line = has(&log, "The rollback to v0.122.0 failed: ship refused");
    assert!(line.contains(&format!("it merged as {merge}.")), "{line}");
    assert!(
        line.ends_with(&format!(
            "Nothing more is tried: v0.123.0 stays up and needs the owner. {UNTIL}"
        )),
        "{line}"
    );
    assert_eq!(deploy_told(&api).len(), 1);
    assert_eq!(
        deploy_writes(&rig),
        vec![dispatch(&sha(40)), dispatch_back(&merge),]
    );
}

fn unmerged_rollback(failed: &Forge, merge: &str, at: &str, pins: &str) {
    failed.deploy_runs(&[ship_run(512, merge, Some("failure"))]);
    failed.main_at(at);
    failed.parent_of(at, merge);
    failed.pins_at(at, pins);
}

#[test]
fn an_unmerged_rollback_checks_the_new_release_and_keeps_the_hold() {
    for probe in ["success", "failure"] {
        let rig = Rig::new();
        let (api, scene, merge) = failing_step_3(&rig);
        let at = sha(48);
        let image = digest(0xee);
        let pins = format!("appVersion: 0.124.0\nchartVersion: 1.4.2\nimage: {image}\n");
        let failed = Forge(rig.path("home/gh")).after();
        unmerged_rollback(&failed, &merge, &at, &pins);
        failed.probe(&at, probe);
        passes(&rig, &api, 3);
        *scene.argo.lock().unwrap() = Argo {
            app: app_on("1.4.2", "Synced", &at, "Healthy", "Succeeded", "1.4.2"),
            tree: tree(&image, &image),
            ..live(&at)
        };
        passes(&rig, &api, 6);
        next_released(&rig);
        has(&passes(&rig, &api, 3), &holds_the_next());
        let told = deploy_told(&api);
        assert_eq!(told.len(), 1, "{told:?}");
        let outcome = if probe == "success" {
            "passed."
        } else {
            "failed at step 4 (the probe): the probe run 610 ended failure. The app needs the owner."
        };
        assert!(
            told[0].contains(&format!(
                "it merged as {merge}. Main pins v0.124.0 at {at}: its live check {outcome}"
            )),
            "{told:?}"
        );
        assert!(told[0].ends_with(UNTIL));
        assert_eq!(checks(&api), usize::from(probe == "success"));
        assert_eq!(
            deploy_writes(&rig),
            [dispatch(&sha(40)), dispatch_back(&merge)]
        );
        let kept = &journal(&rig, "deploy")["dekopon"];
        assert_eq!(kept["flight"], Value::Null);
        assert_eq!(kept["ended"][0]["tag"], "v0.123.0");
        assert_eq!(kept["ended"][0]["failed"]["merged"], true);
    }
}

#[test]
fn an_unmerged_rollback_reports_unchanged_pins_once() {
    let rig = Rig::new();
    let (api, _, merge) = failing_step_3(&rig);
    let failed = Forge(rig.path("home/gh")).after();
    unmerged_rollback(&failed, &merge, &sha(48), &pins(false));
    passes(&rig, &api, 4);
    passes(&rig, &api, 3);
    let told = deploy_told(&api);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].ends_with(&format!(
            "The rollback to v0.122.0 failed: ship run 512 ended failure without a deploy. \
             Nothing more is tried: v0.123.0 stays up and needs the owner. {UNTIL}"
        )),
        "{told:?}"
    );
    assert_eq!(checks(&api), 0);
    assert_eq!(
        deploy_writes(&rig),
        [dispatch(&sha(40)), dispatch_back(&merge)]
    );
}

#[test]
fn an_unmerged_rollback_reports_unrecognizable_pins_without_claiming_what_runs() {
    let rig = Rig::new();
    let (api, _, merge) = failing_step_3(&rig);
    let failed = Forge(rig.path("home/gh")).after();
    let at = sha(48);
    unmerged_rollback(&failed, &merge, &at, "replicas: 2\n");
    passes(&rig, &api, 5);
    let told = deploy_told(&api);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].ends_with(&format!(
            "The pins for dekopon on main at {at} do not read as a release. Nothing was checked and the app needs the owner. {UNTIL}"
        )),
        "{told:?}"
    );
    assert_eq!(checks(&api), 0);
    assert_eq!(deploy_writes(&rig).len(), 2);
}

#[test]
fn an_unmerged_rollback_retries_the_read_and_probes_the_commit_that_changed_the_pins() {
    let rig = Rig::new();
    let (api, scene, merge) = failing_step_3(&rig);
    let (at, tip) = (sha(48), sha(49));
    let forge = Forge(rig.path("home/gh"));
    let failed = forge.after();
    unmerged_rollback(&failed, &merge, &at, &pins(true));
    failed.probe(&at, "success");
    failed.main_at(&tip);
    failed.parent_of(&tip, &at);
    failed.pins_at(&tip, &pins(true));
    let path = format!("repos/{DEPLOY}/contents/apps/example/pins.yaml?ref={tip}");
    fs::write(failed.file(&path, "error"), "HTTP 503").unwrap();
    has(&passes(&rig, &api, 5), "HTTP 503");
    let flight = &journal(&rig, "deploy")["dekopon"]["flight"];
    assert!(flight["stage"]["ship"].is_object());
    assert_eq!(flight["run_id"], 512);
    assert!(deploy_told(&api).is_empty());
    assert_eq!(checks(&api), 0);
    assert_eq!(deploy_writes(&rig).len(), 2);

    fs::remove_file(forge.file(&path, "error")).unwrap();
    // By the restart the completed run has fallen off the workflow page.
    forge.deploy_runs(&[]);
    let mut run = ship_run(512, &merge, Some("failure"));
    run["display_title"] = json!(format!(
        "deploy {} ship {merge}",
        flight["branch"].as_str().unwrap()
    ));
    forge.answer(&format!("repos/{DEPLOY}/actions/runs/512"), run);
    *scene.argo.lock().unwrap() = put_back(&at);
    let log = passes(&rig, &api, 6);
    has(&log, &format!("pins changed on main at {at}"));
    let told = deploy_told(&api);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].ends_with(&format!(
            "Main pins v0.122.0 at {at}: its live check passed. {UNTIL}"
        )),
        "{told:?}"
    );
    assert_eq!(checks(&api), 1);
    assert_eq!(
        deploy_writes(&rig),
        [dispatch(&sha(40)), dispatch_back(&merge)]
    );
}

/// v0.124.0 and chart-1.4.2 released after v0.123.0, and ready.
fn next_released(rig: &Rig) {
    let forge = Forge(rig.path("home/gh"));
    forge.answer(
        &format!("repos/{REPO}/releases/tags/v0.124.0"),
        json!({"tag_name": "v0.124.0", "body": format!(
            "## Container images\n\n- `ghcr.io/example-org/example-app:v0.124.0@{}`\n",
            digest(0xee))}),
    );
    let path = rig.path("state/cm/demo/release.json");
    let mut kept: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let ended = kept["releases"]["dekopon"]["ended"].as_array_mut().unwrap();
    let mut next = ended.last().unwrap().clone();
    next["tags"] = json!(["v0.124.0", "chart-1.4.2"]);
    next["untold"] = Value::Null;
    ended.push(next);
    fs::write(&path, kept.to_string()).unwrap();
}

/// What a pass logs while v0.124.0 is ready and the settings do not go past v0.123.0.
fn holds_the_next() -> String {
    format!("not deploying v0.124.0: the deploy of v0.123.0 merged and then failed. {UNTIL}")
}

/// Makes `version` the deploy table's `past`.
fn go_past(rig: &Rig, version: &str) {
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let kept: Vec<&str> = text.lines().filter(|l| !l.starts_with("past = ")).collect();
    let past = format!("enabled = true\npast = \"{version}\"");
    rig.settings(&(kept.join("\n") + "\n").replace("enabled = true", &past));
}

#[test]
fn after_a_rollback_later_releases_are_cut_and_not_deployed_until_past_names_the_failed_one() {
    let rig = Rig::new();
    let (api, scene, merge) = failing_step_3(&rig);
    let back = rollback(&rig, &merge);
    passes(&rig, &api, 3);
    *scene.argo.lock().unwrap() = put_back(&back);
    passes(&rig, &api, 6);
    let failed = stuck::status(&rig)["releases"].clone();
    assert!(failed[0]["what"].as_str().unwrap().ends_with(UNTIL));

    // A card lands: its release is cut.
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace("every = 6", "every = 1"));
    let landed = [(sha(50), "card/demo/next"), (sha(20), "card/demo/z")];
    let forge = Forge(rig.path("home/gh"));
    forge.history("", &sha(20), line(&landed, &sha(19)), None);
    forge.ci(&sha(50), &[]);
    passes(&rig, &api, 1);
    let cut = writes(&rig).pop().unwrap();
    assert!(
        cut.contains("release.yml") && cut.contains("version=0.124.0"),
        "{cut}"
    );

    // Ready, it is not deployed, on any pass or by any loop, nor with an older version in `past`.
    next_released(&rig);
    for past in [None, Some("0.122.0")] {
        if let Some(past) = past {
            go_past(&rig, past);
        }
        let log = passes(&rig, &api, 2);
        has(&log, &holds_the_next());
        assert_eq!(deploy_writes(&rig).len(), 2, "{log}");
        assert_eq!(stuck::status(&rig)["releases"], failed);
    }
    assert_eq!(deploy_told(&api).len(), 1);

    // The settings are read on each pass: the loop that held it deploys it.
    let runner = start(&rig, &api);
    go_past(&rig, "0.123.0");
    until(|| (deploy_writes(&rig).len() == 3).then_some(()));
    let log = text(&runner.stop()).1;
    has(&log, "dispatched ship for example-");
}

fn tell_failures(rig: &Rig) {
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let webhook = "webhook_file = \"hook-url\"";
    rig.settings(&text.replace(webhook, &format!("{webhook}\ntell = \"failures\"")));
}

#[test]
fn a_webhook_told_of_failures_only_hears_of_a_deploy_taken_back_and_of_no_success() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    tell_failures(&rig);
    let log = passes(&rig, &api, 5);
    has_line(&log, &format!("{REPO}: released v0.123.0"));
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(told(&api), Vec::<String>::new());

    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&new(), &old());
    let (api, scene) = serve_deploy(&rig, argo);
    tell_failures(&rig);
    passes(&rig, &api, 4);
    ends_in(&rig, 0);
    let back = rollback(&rig, &merge);
    passes(&rig, &api, 3);
    *scene.argo.lock().unwrap() = put_back(&back);
    passes(&rig, &api, 6);
    let notices = told(&api);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("Rolled back to v0.122.0"),
        "{notices:?}"
    );
}

#[test]
fn boot_refuses_a_past_that_is_no_version() {
    let rig = Rig::new();
    Forge::new(&rig);
    let (api, _) = serve_deploy(&rig, live(&sha(42)));
    go_past(&rig, "v0.123.0");
    let why = boot_error(&rig, &api);
    let says = "[release.dekopon]: past takes the version whose deploy failed as X.Y.Z, without a \
                tag's prefix, not \"v0.123.0\"";
    assert!(why.contains(says), "{why}");
}

#[test]
fn an_owner_card_not_filed_holds_back_neither_the_notice_nor_the_next_release() {
    // No `owner_cards` folder and no plan token: the card cannot be filed yet.
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    forge.schema("v0.123.0", Some("4"));
    let (api, scene) = serve_deploy(&rig, live(&merge));
    scene.turns.lock().unwrap().push_back(Turn::Refused(401));
    let log = passes(&rig, &api, 6);
    let line = format!(
        "{REPO}: the deploy of v0.123.0 failed at step 5 (one real turn): refused (HTTP 401); \
         it merged as {merge}. No rollback: v0.122.0 declares store \
         schema \"3\" and v0.123.0 declares \"4\", and a release refuses a newer store at start. \
         v0.123.0 stays up; owner card {CARD}. {UNTIL}"
    );
    has(&log, &line);
    has(
        &log,
        &format!("the owner card {CARD} was not filed, trying again next pass"),
    );
    assert_eq!(deploy_told(&api), vec![line]);
    let card = format!("/v1/epochs/demo/cards/{CARD}/register");
    assert_eq!(requests(&api, &card).len(), 0);
    // The next release, v0.124.0, waits for the settings to go past v0.123.0, and not for the card.
    next_released(&rig);
    let log = passes(&rig, &api, 1);
    has(&log, &holds_the_next());
    assert_eq!(deploy_writes(&rig).len(), 1);
    go_past(&rig, "0.123.0");
    let log = passes(&rig, &api, 1);
    has(&log, "dispatched ship for example-");
    let opened = deploy_writes(&rig);
    assert_eq!(opened.len(), 2, "{opened:?}");
    assert!(!opened[1].contains("rollback"), "{}", opened[1]);
    // The text waits as cm 0.25.0 also kept it, with no name.
    let waiting = &journal(&rig, "deploy")["dekopon"]["cards"][0]["text"];
    assert!(!waiting.as_str().unwrap().contains("name = "), "{waiting}");
    // Once the folder is there, the card is filed, once.
    let ledger = repository(&rig.path("ledger"), &[("cards/README", "cards\n")]);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace(
        "webhook_file = \"hook-url\"",
        &format!(
            "webhook_file = \"hook-url\"\nowner_cards = \"{}\"",
            ledger.join("cards").display()
        ),
    ));
    let log = passes(&rig, &api, 2);
    has(&log, &format!("filed the owner card {CARD}"));
    let filed = requests(&api, &card);
    assert_eq!(filed.len(), 1);
    names_itself(
        &fs::read_to_string(ledger.join(format!("cards/{CARD}.md"))).unwrap(),
        CARD,
    );
    assert_eq!(deploy_told(&api).len(), 1);
}

fn no_chart(merge: &str, digest: &str) -> Argo {
    let mut argo = live(merge);
    argo.app = json!({"spec": {}, "status": {
        "sync": {"status": "Synced", "revision": merge},
        "health": {"status": "Healthy"},
        "operationState": {"phase": "Succeeded"}
    }});
    argo.tree = tree(digest, digest);
    argo
}

/// The release has no chart and declares no schema: `serve_deploy`'s settings and the pins.
fn without_a_chart(rig: &Rig, forge: &Forge, merge: &str) {
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(
        &text
            .replace("chart_tag_prefix = \"chart-\"", "")
            .replace("\"chartVersion: {chart}\", ", "")
            .replace(&format!("store_schema = \"{SCHEMA}\""), ""),
    );
    forge.pins_at(&sha(40), &format!("appVersion: 0.122.0\nimage: {}", old()));
    forge.pins_at(merge, &format!("appVersion: 0.123.0\nimage: {}", new()));
}

const SKIP: &str = "skipping step 3 (the pods)";
const TREE: &str = "/api/v1/applications/example/resource-tree";

fn provider(rig: &Rig, forge: &Forge, merge: &str, after: &str) {
    without_a_chart(rig, forge, merge);
    declare(rig, after);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace(
        r#"lines = ["appVersion: {core}", "image: {digest}"]"#,
        r#"no_pod = true
lines = ["provider: v{core}@{digest}"]"#,
    ));
    forge.pins_at(&sha(40), &format!("provider: v0.122.0@{}", old()));
    forge.pins_at(merge, &format!("provider: v0.123.0@{}", new()));
}

#[test]
fn a_provider_skips_only_the_pods_even_across_a_restart() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let mut argo = no_chart(&merge, &old());
    argo.tree = json!({"nodes":[]});
    argo.parent["status"]["sync"]["status"] = json!("OutOfSync");
    let (api, scene) = serve_deploy(&rig, argo);
    provider(&rig, &forge, &merge, "");
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "waiting at step 1 (the parent app): example-parent is OutOfSync",
    );
    assert_eq!(log.matches(SKIP).count(), 1);
    let names: Vec<_> = stands(&rig).into_iter().map(|[name, ..]| name).collect();
    assert_eq!(
        names,
        ["step 1 (the parent app)", "step 2 (the deployed app)"]
    );
    scene.argo.lock().unwrap().parent = parent(&merge);
    scene.argo.lock().unwrap().app["status"]["health"]["status"] = json!("Degraded");
    let log = passes(&rig, &api, 2);
    has(&log, "waiting at step 2 (the deployed app)");
    assert!(!log.contains(SKIP));
    scene.argo.lock().unwrap().app = no_chart(&merge, &old()).app;
    let log = passes(&rig, &api, 2);
    has(&log, &format!("deployed v0.123.0 ({}) at {merge}", new()));
    assert!(!log.contains(SKIP));
    assert_eq!(argo_calls(&api, "GET", TREE), 0);
}

#[test]
fn a_provider_still_fails_out_of_sync_and_a_regular_image_needs_a_pod() {
    for (setting, failure) in [
        ("", "step 3 (the pods): no pod in example"),
        (
            "no_pod = true",
            "step 2 (the deployed app): example is OutOfSync",
        ),
    ] {
        let rig = Rig::new();
        let (_, _, merge) = ready(&rig);
        let mut argo = live(&merge);
        argo.tree = json!({"nodes":[]});
        if !setting.is_empty() {
            argo.app["status"]["sync"]["status"] = json!("OutOfSync");
        }
        let (api, _) = serve_deploy(&rig, argo);
        declare(&rig, setting);
        let log = passes(&rig, &api, 4);
        assert_eq!(log.contains(SKIP), !setting.is_empty());
        ends_in(&rig, 0);
        has(&passes(&rig, &api, 1), &format!("failed at {failure}"));
    }
}

#[test]
fn a_provider_enabled_during_a_live_check_leaves_pods_out_of_the_timeout() {
    let rig = Rig::new();
    let (api, _, _) = waiting_at_the_pods(&rig);
    declare(&rig, &format!("no_pod = true\n{PROBE}"));
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 1);
    has(&log, SKIP);
    let failed = has(&log, "the deploy of v0.123.0 failed at step");
    assert!(
        failed.contains("step 4 (the probe): it holds, but"),
        "{failed}"
    );
    assert!(!failed.contains("step 3"), "{failed}");
}

#[test]
fn a_provider_failing_its_probe_restores_the_version_and_digest_and_probes_again() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    merged.probe(&merge, "failure");
    let back = rollback_after(&rig, &merge);
    forge
        .after()
        .after()
        .pins_at(&back, &format!("provider: v0.122.0@{}", old()));
    let (api, scene) = serve_deploy(&rig, no_chart(&merge, &old()));
    provider(&rig, &forge, &merge, PROBE);
    let log = passes(&rig, &api, 3);
    has(
        &log,
        "failed at step 4 (the probe): the probe run 610 ended failure",
    );
    assert_eq!(log.matches(SKIP).count(), 1);
    *scene.argo.lock().unwrap() = no_chart(&back, &new());
    let log = passes(&rig, &api, 5);
    has(
        &log,
        &format!("Rolled back to v0.122.0, merged as {back}: its live check passed"),
    );
    assert_eq!(log.matches(SKIP).count(), 1);
    assert_eq!(argo_calls(&api, "GET", TREE), 0);
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert!(calls.contains(&probe_runs(&back)), "{calls}");
    let writes = deploy_writes(&rig);
    assert_eq!(writes.len(), 2);
    for write in &writes[1..] {
        assert!(write.contains(&format!(r#"["provider: v0.122.0@{}"]"#, old())));
        assert!(write.ends_with(&format!("-f rollback=true -f revert={merge}")));
    }
}

#[test]
fn chartless_deploy_checks_and_rolls_back_without_a_schema_read() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, no_chart(&merge, &new()));
    without_a_chart(&rig, &forge, &merge);
    forge.schema("v0.123.0", Some("4"));
    let back = stage_rollback(&forge.after(), &merge);
    scene.turns.lock().unwrap().push_back(Turn::Refused(401));
    let log = passes(&rig, &api, 6);
    assert_eq!(checks(&api), 1, "{log}");
    *scene.argo.lock().unwrap() = no_chart(&back, &old());
    let log = passes(&rig, &api, 5);
    has(
        &log,
        &format!("Rolled back to v0.122.0, merged as {back}: its live check passed"),
    );
    assert_eq!(checks(&api), 2);
    let mut old = lines(true);
    let mut new = lines(false);
    old.remove(1);
    new.remove(1);
    let expected = [
        expected(&sha(40), new, &[], None),
        expected(&merge, old, &[], Some(&merge)),
    ];
    assert_eq!(deploy_writes(&rig), expected);
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert!(
        !calls.contains("chart") && !calls.contains(SCHEMA),
        "{calls}"
    );
}

fn write_journal(rig: &Rig, file: &str, value: &Value) {
    fs::write(
        rig.path(&format!("state/cm/demo/{file}.json")),
        value.to_string(),
    )
    .unwrap();
}

/// Where each condition of the live check in flight stands in `deploy.json`: its name, status and
/// reason.
fn stands(rig: &Rig) -> Vec<[String; 3]> {
    let live = &journal(rig, "deploy")["dekopon"]["flight"]["stage"]["live"];
    let checks = live["checks"].as_array().unwrap();
    checks
        .iter()
        .map(|check| {
            assert!(check["since"].as_u64().unwrap() > 0);
            ["name", "status", "reason"].map(|key| check[key].as_str().unwrap().to_owned())
        })
        .collect()
}

#[test]
fn a_deploy_with_no_after_passes_on_argo_and_the_pods_alone() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, scene) = serve_deploy(&rig, argo);
    declare(&rig, "");
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 3 (the pods)");
    let named: Vec<String> = stands(&rig)
        .into_iter()
        .map(|[name, status, _]| name + ": " + &status)
        .collect();
    assert_eq!(
        named,
        [
            "step 1 (the parent app): true",
            "step 2 (the deployed app): true",
            "step 3 (the pods): false"
        ]
    );
    *scene.argo.lock().unwrap() = live(&merge);
    let log = passes(&rig, &api, 1);
    let line = format!(
        "{REPO}: deployed v0.123.0 (chart 1.4.1, {}) at {merge}",
        new()
    );
    has(&log, &line);
    assert_eq!(told(&api).last(), Some(&line));
    assert_eq!(checks(&api), 0);
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert!(!calls.contains("probe.yml"), "{calls}");
}

/// Every step holds in a look that ends after the 30 minutes: with no turn to send, the deploy
/// fails too, at the step that held last.
#[test]
fn a_check_that_holds_only_after_the_30_minutes_fails_without_a_turn() {
    const LATE: &str = "it holds, but the 30 minutes of looking from the merge ran out first";
    for (http, probe, step) in [
        (false, false, "step 3 (the pods)"),
        (true, false, "step 4 (the http check)"),
        (false, true, "step 4 (the probe)"),
        // The probe held in time: the late one is named alone.
        (true, true, "step 4 (the http check)"),
    ] {
        let rig = Rig::new();
        let (forge, merged, merge) = ready(&rig);
        let mut argo = live(&merge);
        if !http && !probe {
            argo.tree = tree(&old(), &old());
        }
        if probe && !http {
            merged.answer(&probe_runs(&merge), json!({"workflow_runs": []}));
        }
        let (api, scene) = serve_deploy(&rig, argo);
        let mut after = String::new();
        if http {
            after += &http_table(&api.url);
            *scene.health.lock().unwrap() = Some((503, Value::Null));
        }
        if probe {
            after += PROBE;
        }
        declare(&rig, &after);
        let log = passes(&rig, &api, 4);
        has(&log, &format!("waiting at {step}"));
        // The steps that held did so before now.
        restage(&rig, |stage| {
            for check in stage["checks"].as_array_mut().unwrap() {
                check["since"] = json!(5);
            }
        });
        ends_in(&rig, 0);
        *scene.argo.lock().unwrap() = live(&merge);
        *scene.health.lock().unwrap() = Some((200, json!({"version": "0.123.0"})));
        forge.probe(&merge, "success");
        let log = passes(&rig, &api, 1);
        has(
            &log,
            &format!("the deploy of v0.123.0 failed at {step}: {LATE}"),
        );
        assert!(!log.contains("deployed v0.123.0"), "{log}");
    }
}

/// A read begun in time and answered after it is late too, and so is a rollback's own check.
#[test]
fn a_slow_read_that_crosses_the_30_minutes_fails_a_deploy_and_its_rollback() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, scene) = serve_deploy(&rig, argo);
    declare(&rig, PROBE);
    let back = rollback_after(&rig, &merge);
    passes(&rig, &api, 4);
    // 4 seconds are left, and the probe takes 6 to read.
    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    forge.slow(&probe_runs(&merge), 6);
    ends_in(&rig, 4);
    let log = passes(&rig, &api, 1);
    has(&log, "the deploy of v0.123.0 failed at ");
    has(&log, "step 4 (the probe): it holds, but the 30 minutes");

    let mut argo = put_back(&back);
    argo.tree = tree(&new(), &new());
    *scene.argo.lock().unwrap() = argo;
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 3 (the pods)");
    *scene.argo.lock().unwrap() = put_back(&back);
    ends_in(&rig, 0);
    passes(&rig, &api, 1);
    let told = deploy_told(&api);
    assert_eq!(told.len(), 1, "{told:?}");
    let rolled = format!("Rolled back to v0.122.0, merged as {back}: its live check failed at ");
    let (_, why) = told[0].split_once(&rolled).unwrap();
    assert!(
        why.contains("step 4 (the probe): it holds, but the 30 minutes"),
        "{why}"
    );
}

#[test]
fn an_http_check_that_matches_passes_and_the_turn_goes_after_it() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    declare(
        &rig,
        &(http_table(&api.url) + PROBE + &turn_table(&api.url)),
    );
    let log = passes(&rig, &api, 5);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(checks(&api), 1);
    let paths: Vec<String> = api.requests().into_iter().map(|r| r.path).collect();
    let first = |path: &str| paths.iter().position(|p| p == path).unwrap();
    assert!(first("/health/0.123.0") < first("/webhooks/check"));
}

#[test]
fn an_http_check_that_never_matches_fails_at_the_deadline_and_rolls_back() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    declare(&rig, &(http_table(&api.url) + &turn_table(&api.url)));
    let back = rollback_after(&rig, &merge);
    *scene.health.lock().unwrap() = Some((200, json!({"version": "0.122.0"})));
    let log = passes(&rig, &api, 5);
    let saw = "step 4 (the http check): /version is \"0.122.0\", not \"0.123.0\"";
    has(&log, &format!("waiting at {saw}"));
    let kept = stands(&rig);
    assert_eq!(
        kept[3][1..],
        ["false", "/version is \"0.122.0\", not \"0.123.0\""]
    );
    assert_eq!(kept[4][..2], ["step 5 (one real turn)", "unknown"]);
    // The status stands since it changed, over a restart too.
    let since = || {
        journal(&rig, "deploy")["dekopon"]["flight"]["stage"]["live"]["checks"][3]["since"].clone()
    };
    restage(&rig, |stage| stage["checks"][3]["since"] = json!(5));
    passes(&rig, &api, 1);
    assert_eq!(since(), json!(5));
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    has(&log, &format!("the deploy of v0.123.0 failed at {saw}"));
    has(&log, "dispatched ship for example-");
    // The restored release's own version fills the check of the rollback.
    *scene.argo.lock().unwrap() = put_back(&back);
    let log = passes(&rig, &api, 6);
    has(
        &log,
        &format!("Rolled back to v0.122.0, merged as {back}: its live check passed"),
    );
    assert!(!requests(&api, "/health/0.122.0").is_empty());
    assert_eq!(deploy_told(&api).len(), 1);
}

/// Stages the rollback before the deploy is made, where the merge's own answers end.
fn rollback_after(rig: &Rig, merge: &str) -> String {
    stage_rollback(&Forge(rig.path("home/gh")).after(), merge)
}

#[test]
fn an_http_check_with_no_answer_is_unknown_read_again_and_its_time_counts() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    declare(&rig, &http_table(&api.url));
    *scene.health.lock().unwrap() = None;
    let log = passes(&rig, &api, 5);
    has(&log, "waiting at step 4 (the http check): no answer: ");
    assert_eq!(stands(&rig)[3][1], "unknown");
    assert!(requests(&api, "/health/0.123.0").len() > 1);
    let before = spent(&rig);
    // No more counts than the whole seconds since the merge, so the passes must span one.
    whole_second_passes(&rig, &api, 2);
    assert!(spent(&rig) > before);
    // An answer that is not a 200 says nothing either, whatever it holds.
    *scene.health.lock().unwrap() = Some((503, json!({"version": "0.123.0"})));
    let log = passes(&rig, &api, 1);
    has(
        &log,
        "waiting at step 4 (the http check): it answered HTTP 503",
    );
    assert_eq!(stands(&rig)[3][1], "unknown");
    let settled = fs::read(rig.path("state/cm/demo/deploy.json")).unwrap();
    *scene.health.lock().unwrap() = Some((200, json!({"version": "0.123.0"})));
    let log = passes(&rig, &api, 1);
    has(&log, &format!("{REPO}: deployed v0.123.0"));

    // Silent to the end, it fails: the app deployed is what does not answer.
    fs::write(rig.path("state/cm/demo/deploy.json"), settled).unwrap();
    *scene.health.lock().unwrap() = None;
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    has(&log, "failed at step 4 (the http check): no answer: ");
    has(&log, "dispatched ship for example-");
}

#[test]
fn every_unmet_check_is_named_with_its_reason() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    merged.answer(&probe_runs(&merge), json!({"workflow_runs": []}));
    let back = rollback_after(&rig, &merge);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    declare(
        &rig,
        &(http_table(&api.url) + PROBE + &turn_table(&api.url)),
    );
    *scene.health.lock().unwrap() = Some((502, Value::Null));
    let log = passes(&rig, &api, 4);
    let http = "step 4 (the http check): it answered HTTP 502";
    let both = format!("{http}; step 5 (the probe): no push run of probe.yml for {merge}");
    has(&log, &format!("waiting at {both}"));
    let before = fs::read(rig.path("state/cm/demo/deploy.json")).unwrap();
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 1);
    has(&log, &format!("the deploy of v0.123.0 failed at {both}"));

    // A silent forge stops the clock, and does not hide the other check.
    fs::write(rig.path("state/cm/demo/deploy.json"), &before).unwrap();
    let silent = rig.path("home/gh/silent");
    fs::write(&silent, "").unwrap();
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 1);
    let line = has(&log, "no answer at step 5 (the probe)");
    assert!(line.ends_with(&format!("; waiting at {http}")), "{line}");
    fs::remove_file(&silent).unwrap();

    // A probe that ended badly ends the deploy at once, and the line names the other too.
    fs::write(rig.path("state/cm/demo/deploy.json"), &before).unwrap();
    forge.probe(&merge, "failure");
    let log = passes(&rig, &api, 1);
    let failed = format!("failed at step 5 (the probe): the probe run 610 ended failure; {http}");
    has(&log, &failed);
    assert_eq!(checks(&api), 0);
    // So does the one line posted once the rollback ends.
    *scene.health.lock().unwrap() = Some((200, json!({"version": "0.122.0"})));
    *scene.argo.lock().unwrap() = put_back(&back);
    passes(&rig, &api, 7);
    let told = deploy_told(&api);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains(&failed), "{told:?}");
    assert!(
        told[0].ends_with(&format!("its live check passed. {UNTIL}")),
        "{told:?}"
    );
}

#[test]
fn a_turn_the_settings_no_longer_declare_is_not_waited_for() {
    let rig = Rig::new();
    let (api, ..) = cut_off(&rig);
    declare(&rig, PROBE);
    let log = passes(&rig, &api, 1);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(checks(&api), 0);
}

#[test]
fn boot_refuses_a_turn_out_of_place_and_each_retired_key_by_name() {
    let rig = Rig::new();
    Forge::new(&rig);
    let (api, _) = serve_deploy(&rig, live(&sha(42)));
    let turn = turn_table(&api.url);
    let refused = |after: &str| {
        declare(&rig, after);
        boot_error(&rig, &api)
    };
    let (last, one) = ("must come last", "at most one");
    let why = refused(&format!("{turn}{PROBE}"));
    assert!(why.contains(last) && !why.contains(one), "{why}");
    let why = refused(&format!("{turn}{turn}"));
    assert!(why.contains(one) && !why.contains(last), "{why}");
    let why = refused(&format!("{turn}{turn}{PROBE}"));
    assert!(why.contains(one) && why.contains(last), "{why}");
    let why = refused(&format!("{AFTER}\nkind = \"ping\"\n"));
    assert!(why.contains("`http`, `probe`, `turn`"), "{why}");

    declare(&rig, "");
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let old = "probe_workflow = \"probe.yml\"\ncheck_url = \"https://gateway.example.net\"\n\
               check_secret_file = \"check-secret\"\ncheck_text = \"ping\"\n";
    // Off or on, and all in one refusal with what else is wrong.
    for enabled in ["enabled = true", "enabled = false"] {
        rig.settings(&format!(
            "{}{old}{turn}{PROBE}",
            text.replace("enabled = true", enabled)
        ));
        let why = boot_error(&rig, &api);
        for (key, kind, new) in [
            ("probe_workflow", "probe", "workflow"),
            ("check_url", "turn", "url"),
            ("check_secret_file", "turn", "secret_file"),
            ("check_text", "turn", "text"),
        ] {
            let says = format!(
                "[release.dekopon.deploy]: {key} is gone: write it as `{new}` of a check of kind \
                 \"{kind}\" in [[release.dekopon.deploy.after]]"
            );
            assert!(why.contains(&says), "{why}");
        }
        assert!(why.contains(last), "{why}");
    }
    for row in ["gone", "dekopon"] {
        rig.settings(&format!("{text}{}", client_table(row)));
        let why = boot_error(&rig, &api);
        assert!(
            why.contains(&format!("row {row:?} names no other release")),
            "{why}"
        );
    }
    assert!(deploy_writes(&rig).is_empty());
}

const DOCUMENT: &str = "openapi/api.json";
const SERVES: &str = "api/openapi.json";

fn client_table(row: &str) -> String {
    format!(
        "\n[release.dekopon.deploy.client]\nrow = \"{row}\"\ndocument = \"{DOCUMENT}\"\n\
         serves = \"{SERVES}\"\n"
    )
}

/// An API document whose routes answer 200 with no body.
fn api_document(routes: &[&str]) -> String {
    let paths: serde_json::Map<String, Value> = routes
        .iter()
        .map(|route| {
            let get = json!({"get": {"responses": {"200": {"description": "ok"}}}});
            ((*route).to_owned(), get)
        })
        .collect();
    json!({"openapi": "3.1.0", "paths": paths, "x-cm-grants":{"format":1}}).to_string()
}

/// Has the deploy wait for the row `client`, which has no ready release yet, and v0.123.0 serve
/// `/v1/old` and `/v1/new`.
fn wait_for_client(rig: &Rig, forge: &Forge) {
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!(
        "{text}{}\n[release.client]\nrepository = \"{OTHER}\"\nevery = 6\n\
         workflow = \"release.yml\"\ntag_prefix = \"client-\"\njobs = [\"attest\"]\n\
         card_prefix = \"card/\"\n",
        client_table("client")
    ));
    forge.contents(
        REPO,
        SERVES,
        "v0.123.0",
        &api_document(&["/v1/old", "/v1/new"]),
    );
}

/// The client's row released `client-<version>`, built from a document of `routes`.
fn client_released(rig: &Rig, forge: &Forge, version: &str, routes: &[&str]) {
    let tag = format!("client-{version}");
    forge.contents(OTHER, DOCUMENT, &tag, &api_document(routes));
    client_ready(rig, version);
}

/// `release.json` says the client's row released `client-<version>`.
fn client_ready(rig: &Rig, version: &str) {
    if !rig.path("state/cm/demo/release.json").exists() {
        fs::create_dir_all(rig.path("state/cm/demo")).unwrap();
        write_journal(rig, "release", &json!({"releases": {}}));
    }
    let mut releases = journal(rig, "release");
    releases["client"] = json!({"repository": OTHER, "ended": [
        {"version": version, "source": sha(60), "ending": "released",
            "tags": [format!("client-{version}")], "untold": null},
        // A later attempt that failed left no release.
        {"version": "9.0.0", "source": sha(61), "ending": "failed", "untold": null}]});
    write_journal(rig, "release", &json!({"releases": releases}));
}

/// The status and reason of the deploy's hold.
fn hold_stands(rig: &Rig) -> [String; 2] {
    let client = &journal(rig, "deploy")["dekopon"]["client"];
    ["status", "reason"].map(|key| client[key].as_str().unwrap().to_owned())
}

#[test]
fn a_deploy_waits_for_a_client_release_that_reads_what_it_serves() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    // v0.123.0 answers 202 on a route the first client has only a 200 for.
    let (api, _) = serve_deploy(&rig, live(&merge));
    wait_for_client(&rig, &forge);
    let mut serves: Value = serde_json::from_str(&api_document(&["/v1/old"])).unwrap();
    serves["paths"]["/v1/old"]["get"]["responses"]["202"] = json!({"description": "later"});
    forge.contents(REPO, SERVES, "v0.123.0", &serves.to_string());

    let log = passes(&rig, &api, 2);
    let holding = "holding the deploy of v0.123.0, with nothing opened, until a released client can read it: ";
    has(&log, &format!("{holding}client has no ready release yet"));
    assert_eq!(hold_stands(&rig)[0], "unknown");

    client_released(&rig, &forge, "0.4.0", &["/v1/old"]);
    let log = passes(&rig, &api, 3);
    let why = "client-0.4.0, the newest ready release of client, cannot read v0.123.0: GET \
               /v1/old 202: the API may answer so, and this cm has no such answer";
    has(&log, &format!("{holding}{why}"));
    assert_eq!(hold_stands(&rig), ["false", why]);
    // Each tag's file is read once a loop.
    let reads = |path: &str| {
        let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
        calls.lines().filter(|call| call.contains(path)).count()
    };
    assert_eq!(reads(&format!("{DOCUMENT}?ref=client-0.4.0")), 1);
    assert_eq!(reads(&format!("{SERVES}?ref=v0.123.0")), 1);

    // Two hours of it is a stalled deploy, over client releases that change only the reason.
    stuck::two_hours_on(&rig, 1, "step");
    client_released(&rig, &forge, "0.4.1", &["/v1/old"]);
    let log = passes(&rig, &api, 1);
    has(&log, "client-0.4.1, the newest");
    let told: Vec<Value> = stuck::told_stuck(&rig)
        .into_iter()
        .filter(|entry| entry["part"] == "deploy")
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        (&told[0]["state"], &told[0]["version"]),
        (&json!("stalled"), &json!("0.123.0"))
    );
    assert!(deploy_writes(&rig).is_empty());

    client_released(&rig, &forge, "0.5.0", &["/v1/old"]);
    let mut reading: Value = serde_json::from_str(&api_document(&["/v1/old"])).unwrap();
    reading["paths"]["/v1/old"]["get"]["responses"]["202"] = json!({"description": "later"});
    forge.contents(OTHER, DOCUMENT, "client-0.5.0", &reading.to_string());
    let log = passes(&rig, &api, 1);
    assert!(!log.contains("holding the deploy"), "{log}");
    assert_eq!(deploy_writes(&rig)[0], dispatch(&sha(40)));
    assert_eq!(hold_stands(&rig)[0], "true");
    // A client that can no longer read it holds nothing once the deploy has been sent.
    client_released(&rig, &forge, "0.6.0", &["/v1/old", "/v1/gone"]);
    let log = passes(&rig, &api, 4);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
}

fn document_workflow(rig: &Rig) -> String {
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace(
        "[release.dekopon.deploy.client]",
        "[release.dekopon.deploy.client]\nworkflow = \"fetch.yml\"",
    ));
    format!("repos/{OTHER}/actions/workflows/fetch.yml/runs?per_page=50")
}

#[test]
fn a_client_mismatch_dispatches_the_document_workflow_again_after_ten_minutes() {
    let rig = Rig::new();
    let (forge, after, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    wait_for_client(&rig, &forge);
    client_released(&rig, &forge, "0.4.0", &["/v1/gone"]);
    // With no workflow configured, the same mismatch starts nothing.
    passes(&rig, &api, 1);
    assert!(writes(&rig).is_empty());
    let path = document_workflow(&rig);
    let fetch = format!("workflow run fetch.yml -R {OTHER} --ref main");
    let listed = |status, age, event| {
        let created = rfc3339(unix_now() - age);
        json!({"status": status, "created_at": created, "event": event})
    };
    forge.answer(&path, json!({"workflow_runs": []}));
    let recent = json!({"workflow_runs": [listed("completed", 0, "workflow_dispatch")]});
    // Fetching the document leaves the deploy repository unchanged.
    after.main_at(&sha(40));
    after.deploy_runs(&[]);
    after.answer(&path, recent.clone());
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig), [fetch.as_str()]);

    // The first run left an earlier document in the queue. Restart while still held.
    passes(&rig, &api, 2);
    forge.answer(
        &path,
        json!({"workflow_runs": [listed("completed", 570, "workflow_run")]}),
    );
    passes(&rig, &api, 1);
    let old = listed("completed", 601, "workflow_run");
    forge.answer(
        &path,
        json!({"workflow_runs": [old, listed("in_progress", 900, "workflow_dispatch")]}),
    );
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig), [fetch.as_str()]);

    forge.answer(&path, json!({"workflow_runs": [old]}));
    forge.after().answer(&path, recent);
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig), [fetch.clone(), fetch]);
}

#[test]
fn the_document_workflow_needs_a_mismatch_and_a_refusal_keeps_the_hold() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    wait_for_client(&rig, &forge);
    let path = document_workflow(&rig);
    forge.answer(&path, json!({"workflow_runs": []}));
    passes(&rig, &api, 1);
    client_ready(&rig, "0.4.0");
    passes(&rig, &api, 1);
    assert!(writes(&rig).is_empty());

    client_released(&rig, &forge, "0.4.0", &["/v1/gone"]);
    let hold = forge.hold(&path);
    let runner = start(&rig, &api);
    hold.terminate(&runner);
    runner.finish();
    assert!(writes(&rig).is_empty());

    forge.answer(
        &path,
        json!({"workflow_runs": [{"status": "completed", "created_at": "bad"}]}),
    );
    let log = passes(&rig, &api, 1);
    assert!(has(&log, "holding the deploy").contains("invalid created_at"));
    assert!(writes(&rig).is_empty());

    forge.answer(&path, json!({"workflow_runs": []}));
    let error = forge.0.join("write-error");
    fs::write(&error, "workflow disabled (HTTP 422)").unwrap();
    let log = passes(&rig, &api, 1);
    let line = has(&log, "holding the deploy of v0.123.0");
    assert!(line.contains("cannot read v0.123.0"), "{line}");
    assert!(line.contains("workflow disabled (HTTP 422)"), "{line}");
    assert_eq!(hold_stands(&rig)[0], "false");
    assert!(deploy_writes(&rig).is_empty());
    fs::remove_file(error).unwrap();
    client_released(&rig, &forge, "0.5.0", &["/v1/old"]);
    let before = writes(&rig).len();
    passes(&rig, &api, 1);
    assert_eq!(&writes(&rig)[before..], [dispatch(&sha(40))]);
}

#[test]
fn a_client_that_needs_routes_the_release_lacks_holds_the_deploy() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    wait_for_client(&rig, &forge);
    let needs = [
        "/v1/a", "/v1/b", "/v1/c", "/v1/d", "/v1/e", "/v1/f", "/v1/g", "/v1/old",
    ];
    client_released(&rig, &forge, "0.4.0", &needs);
    let log = passes(&rig, &api, 2);
    let line = has(&log, "holding the deploy of v0.123.0");
    assert!(
        line.contains("GET /v1/a: the API has no such route; GET /v1/b: ")
            && line.ends_with("GET /v1/e: the API has no such route; and 2 more"),
        "{line}"
    );
    assert!(deploy_writes(&rig).is_empty());
}

#[test]
fn a_client_document_that_does_not_read_is_unknown_and_holds_the_deploy() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    wait_for_client(&rig, &forge);
    client_ready(&rig, "0.4.0");
    let at = format!("{DOCUMENT} at client-0.4.0 in {OTHER}");
    let holds = |saw: &str| {
        let log = passes(&rig, &api, 1);
        let line = has(&log, "holding the deploy of v0.123.0");
        assert!(line.contains(saw), "{line}");
        assert_eq!(hold_stands(&rig)[0], "unknown");
        assert!(deploy_writes(&rig).is_empty());
    };
    holds(&format!("there is no {at}"));
    forge.contents(OTHER, DOCUMENT, "client-0.4.0", "<html>");
    holds(&format!("{at} is not JSON: "));
    // Another file's JSON would refuse nothing.
    forge.contents(OTHER, DOCUMENT, "client-0.4.0", "{\"name\": \"client\"}");
    holds(&format!("{at} is no OpenAPI document"));
    let silent = forge.file(
        &format!("repos/{OTHER}/contents/{DOCUMENT}?ref=client-0.4.0"),
        "error",
    );
    fs::write(&silent, "error connecting to api.example.net").unwrap();
    holds(&format!("reading {at}: "));
    fs::remove_file(&silent).unwrap();
    client_released(&rig, &forge, "0.4.0", &["/v1/old"]);
    passes(&rig, &api, 1);
    assert_eq!(deploy_writes(&rig)[0], dispatch(&sha(40)));
}

#[test]
fn a_rollback_waits_for_no_client() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&new(), &old());
    let (api, _) = serve_deploy(&rig, argo);
    wait_for_client(&rig, &forge);
    client_released(&rig, &forge, "0.4.0", &["/v1/old"]);
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 3 (the pods)");
    client_released(&rig, &forge, "0.5.0", &["/v1/gone"]);
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    has(&log, "dispatched ship for example-");
}

fn refuses_single_release_file(file: &str, old: Value) {
    let rig = Rig::new();
    Forge::new(&rig);
    let (api, _) = serve_deploy(&rig, live(&sha(42)));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let (no_deploy, _) = settings.split_once("[release.dekopon.deploy]").unwrap();
    let (no_release, _) = settings.split_once("[release.dekopon]").unwrap();
    fs::create_dir_all(rig.path("state/cm/demo")).unwrap();
    let path = rig.path(&format!("state/cm/demo/{file}"));
    let bytes = serde_json::to_vec_pretty(&old).unwrap();
    fs::write(&path, &bytes).unwrap();
    for tables in [settings.as_str(), no_deploy, no_release] {
        rig.settings(tables);
        let why = boot_error(&rig, &api);
        assert!(
            why.contains(file) && why.contains("single-release"),
            "{why}"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(!rig.path("home/gh-calls").exists());
    }
}

#[test]
fn boot_refuses_single_release_state_without_changing_it() {
    refuses_single_release_file(
        "release.json",
        json!({"repository": REPO, "pending": null, "flight": null, "held": null, "ended": []}),
    );
}

#[test]
fn boot_refuses_single_deploy_state_without_changing_it() {
    refuses_single_release_file(
        "deploy.json",
        json!({"flight": null, "ended": [{"tag": "v0.123.0", "untold": null}], "cards": []}),
    );
}

// Additional releases share the app and checks, but each owns three different lines.
fn beside(rig: &Rig, forge: &Forge, names: &[&str]) {
    let mut settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let first = settings.find("[release.dekopon]").unwrap();
    let row = settings[first..]
        .lines()
        .take_while(|line| !line.starts_with("[release.") || line.starts_with("[release.dekopon"))
        .filter(|line| !line.starts_with("owner_cards"))
        .collect::<Vec<_>>()
        .join("\n");
    for name in names {
        for entry in fs::read_dir(&forge.0).unwrap() {
            let entry = entry.unwrap();
            let file = entry.file_name().into_string().unwrap();
            if file.contains("example-app") {
                fs::copy(
                    entry.path(),
                    forge.0.join(file.replace("example-app", name)),
                )
                .unwrap();
            }
        }
        let mut copy = row
            .replace("release.dekopon", &format!("release.{name}"))
            .replace(
                &format!("repository = \"{REPO}\""),
                &format!("repository = \"example-org/{name}\""),
            );
        for key in ["appVersion:", "chartVersion:", "image:"] {
            copy = copy.replace(key, &format!("{name}-{key}"));
        }
        settings.push_str(&format!("\n{copy}\n"));
    }
    rig.settings(&settings);
}

fn weather(names: &[&str], previous: bool) -> Vec<String> {
    names
        .iter()
        .flat_map(|name| {
            lines(previous)
                .into_iter()
                .map(move |line| format!("{name}-{line}"))
        })
        .collect()
}

fn together(names: &[&str], previous: bool) -> Vec<String> {
    let mut all = lines(previous);
    all.extend(weather(names, previous));
    all
}
const BOTH: &[&str] = &["rain", "wind"];

#[test]
fn three_rows_share_a_ship_and_a_live_check_then_the_fourth_goes() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    beside(&rig, &forge, BOTH);
    // Only the second row's image is missing. All rows ask the same turn.
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let (main, rain) = settings.split_once("[release.rain]").unwrap();
    rig.settings(&format!(
        "{main}[release.rain]{}",
        rain.replacen(
            "ghcr.io/example-org/example-app",
            "ghcr.io/example-org/rain",
            1
        )
    ));
    forge.answer(
        "repos/example-org/rain/releases/tags/v0.123.0",
        json!({
            "body":format!("## Container images\n- `ghcr.io/example-org/rain:v0.123.0@{}`\n",new())
        }),
    );
    forge.pins_at(&merge, &together(BOTH, false).join("\n"));
    let first = expected(&sha(40), together(BOTH, false), &[], None);
    let log = passes(&rig, &api, 3);
    assert_eq!(deploy_writes(&rig), std::slice::from_ref(&first), "{log}");
    assert!(has(&log, "waiting at step 3").contains("example-org/rain"));
    beside(&rig, &forge, &["snow"]);
    passes(&rig, &api, 2);
    assert_eq!(deploy_writes(&rig), std::slice::from_ref(&first));
    scene.argo.lock().unwrap().tree["nodes"][1]["images"]
        .as_array_mut()
        .unwrap()
        .push(json!(format!("ghcr.io/example-org/rain@{}", new())));
    passes(&rig, &api, 5);
    assert_eq!(checks(&api), 1);
    let reports = word::said(&api);
    let rows = reports.last().unwrap()["releases"].as_array().unwrap();
    assert_eq!(
        rows.iter().filter(|r| r["live"] == "0.123.0").count(),
        3,
        "{rows:?}"
    );
    assert_eq!(
        deploy_writes(&rig),
        [
            first,
            expected(&merge, weather(&["snow"], false), &[], None)
        ]
    );
}

#[test]
fn a_client_hold_leaves_the_other_rows_free() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    beside(&rig, &forge, BOTH);
    wait_for_client(&rig, &forge);
    let log = passes(&rig, &api, 1);
    has(&log, "holding the deploy");
    assert_eq!(
        deploy_writes(&rig),
        [expected(&sha(40), weather(BOTH, false), &[], None)]
    );
}

#[test]
fn a_partial_ship_takes_the_omitted_row_along_next_time() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    beside(&rig, &forge, BOTH);
    let two = together(&["rain"], false).join("\n");
    forge.pins_at(&merge, &two);
    let log = passes(&rig, &api, 6);
    has(&log, "/actions/runs/502");
    assert_eq!(checks(&api), 1);
    let reports = word::said(&api);
    let rows = reports.last().unwrap()["releases"].as_array().unwrap();
    assert_eq!(rows.iter().filter(|r| r["live"] == "0.123.0").count(), 2);
    assert!(stuck::told_stuck(&rig).is_empty());
    let later = sha(45);
    forge.main_at(&later);
    forge.pins_at(&later, &two);
    passes(&rig, &api, 2);
    assert_eq!(deploy_writes(&rig).len(), 1);
    beside(&rig, &forge, &["snow"]);
    passes(&rig, &api, 1);
    assert_eq!(
        deploy_writes(&rig)[1],
        expected(&later, weather(&["snow", "wind"], false), &[], None)
    );
}

#[test]
fn a_failed_ship_waits_across_restarts_for_main_to_move_or_a_rerun() {
    for rerun in [true, false] {
        let rig = Rig::new();
        let (forge, merged, merge) = ready(&rig);
        let (api, _) = serve_deploy(&rig, live(&merge));
        merged.main_at(&sha(40));
        merged.deploy_runs(&[ship_run(502, &sha(40), Some("failure"))]);
        let log = passes(&rig, &api, 3);
        has(&log, "ended failure without a deploy");
        passes(&rig, &api, 2);
        assert!(stuck::told_stuck(&rig).is_empty());
        assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
        if rerun {
            let mut run = ship_run(502, &sha(40), Some("success"));
            run["run_attempt"] = json!(2);
            forge.deploy_runs(&[run]);
            forge.main_at(&merge);
            let log = passes(&rig, &api, 4);
            has(&log, "deployed v0.123.0");
            assert_eq!(checks(&api), 1);
            assert_eq!(deploy_writes(&rig).len(), 1);
        } else {
            forge.main_at(&sha(43));
            forge.pins_at(&sha(43), &pins(true));
            passes(&rig, &api, 1);
            assert_eq!(
                deploy_writes(&rig),
                [dispatch(&sha(40)), dispatch(&sha(43))]
            );
        }
    }
}

#[test]
fn a_green_run_without_a_merge_needs_new_inputs() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    merged.main_at(&sha(40));
    passes(&rig, &api, 3);
    forge.main_at(&sha(43));
    forge.pins_at(&sha(43), &pins(true));
    passes(&rig, &api, 2);
    assert_eq!(deploy_writes(&rig).len(), 1);
    next_released(&rig);
    passes(&rig, &api, 1);
    assert!(deploy_writes(&rig)[1].contains("0.124.0"));
}

#[test]
fn a_red_run_that_merged_is_checked() {
    let rig = Rig::new();
    let (_, merged, merge) = ready(&rig);
    merged.deploy_runs(&[ship_run(502, &sha(40), Some("failure"))]);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 5);
    has(&log, "deployed v0.123.0");
    assert_eq!(checks(&api), 1);
    assert_eq!(deploy_writes(&rig).len(), 1);
}

#[test]
fn a_persons_pin_is_checked_once_and_never_rolled_back_or_resent() {
    for probe in ["success", "failure"] {
        let rig = Rig::new();
        let (forge, _, merge) = ready(&rig);
        forge.main_at(&sha(44));
        forge.parent_of(&sha(44), &merge);
        forge.pins_at(&sha(44), &pins(false));
        forge.probe(&merge, probe);
        let (api, _) = serve_deploy(&rig, live(&merge));
        passes(&rig, &api, 5);
        assert!(deploy_writes(&rig).is_empty());
        if probe == "success" {
            assert_eq!(checks(&api), 1);
            assert!(stuck::told_stuck(&rig).is_empty());
            forge.main_at(&sha(40));
            passes(&rig, &api, 2);
            assert!(deploy_writes(&rig).is_empty());
            assert!(
                word::said(&api).last().unwrap()["releases"][0]
                    .get("live")
                    .is_none()
            );
            next_released(&rig);
            passes(&rig, &api, 1);
            assert!(deploy_writes(&rig)[0].contains("0.124.0"));
        } else {
            assert!(!stuck::told_stuck(&rig).is_empty());
        }
    }
}

#[test]
fn one_revert_restores_only_the_rows_changed_by_the_squash() {
    for (person, disable) in [(true, false), (false, false), (false, true)] {
        let rig = Rig::new();
        let (forge, merged, merge) = ready(&rig);
        let (api, scene) = serve_deploy(&rig, live(&merge));
        beside(&rig, &forge, BOTH);
        let mut before = together(BOTH, true);
        forge.pins_at(&sha(40), &before.join("\n"));
        let changed = if person {
            before = together(&["rain"], true);
            before.extend(weather(&["wind"], false));
            forge.pins_at(&sha(41), &before.join("\n"));
            forge.squash(&merge, &sha(41), 502, unix_now());
            &["rain"][..]
        } else {
            BOTH
        };
        forge.pins_at(&merge, &together(BOTH, false).join("\n"));
        merged.probe(&merge, "failure");
        let back = rollback_after(&rig, &merge);
        merged.after().pins_at(&back, &before.join("\n"));
        let log = passes(&rig, &api, 3);
        assert_eq!(
            deploy_writes(&rig),
            [
                expected(&sha(40), together(BOTH, false), &[], None),
                expected(&merge, together(changed, true), &[], Some(&merge))
            ],
            "{log}"
        );
        *scene.argo.lock().unwrap() = put_back(&back);
        passes(&rig, &api, 5);
        assert_eq!(deploy_writes(&rig).len(), 2);
        if !person {
            let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
            let ack = if disable {
                "enabled = false"
            } else {
                "enabled = true\npast = \"0.123.0\""
            };
            rig.settings(&text.replacen("enabled = true", ack, 1));
            let log = passes(&rig, &api, 1);
            assert_eq!(
                deploy_writes(&rig).last(),
                Some(&expected(&back, weather(BOTH, false), &[], None)),
                "{log}"
            );
        }
    }
}

#[test]
fn upgrade_waits_for_an_old_merge_and_finishes_live_or_reships_a_rollback() {
    for stage in ["open", "merge", "live", "rollback", "review"] {
        let rig = Rig::new();
        let (forge, _, merge) = ready(&rig);
        let (api, _) = serve_deploy(&rig, live(&merge));
        let mut flight = json!({"core":"v0.123.0","chart_version":"1.4.1","digest":new(),"lines":lines(false),"branch":BRANCH,"pull":7,
            "stage":{"run":{"action":stage,"head":sha(41),"base":sha(40),"at":unix_now()}}});
        forge.pull_on(BRANCH, 7, &sha(41), None, unix_now());
        let title = format!("deploy {BRANCH} merge {}", sha(41));
        match stage {
            "live" => {
                flight["stage"] = json!({"live":{"merge":merge,"since":unix_now(),"refreshed":false,"terminated":false}})
            }
            "merge" => forge.deploy_runs(&[run(502, &title, None, 1)]),
            "review" => {
                flight["stage"] = json!({"pull":{"base":sha(40),"since":unix_now()}});
                flight["waits"] = json!({"pull":7,"files":["example.yml"],"since":unix_now()});
                forge.pull_on(BRANCH, 7, &sha(41), Some(&merge), unix_now());
            }
            "rollback" => {
                flight["stage"] =
                    json!({"pull":{"base":sha(40),"since":unix_now(),"after":"open"}});
                flight["back"] = json!({"core":"v0.123.0","lines":lines(false),"how":"rollback","merge":merge,"failed":"at step 3"});
                flight["core"] = json!("v0.122.0");
                flight["lines"] = json!(lines(true));
            }
            _ => (),
        }
        fs::create_dir_all(rig.path("state/cm/demo")).unwrap();
        write_journal(
            &rig,
            "deploy",
            &json!({"releases":{"dekopon":{"flight":flight}}}),
        );
        forge.main_at(&merge);
        forge.probe(&merge, "success");
        if stage == "merge" {
            passes(&rig, &api, 2);
            assert_eq!(checks(&api), 0);
            forge.deploy_runs(&[run(502, &title, Some("success"), 1)]);
            forge.pull_on(BRANCH, 7, &sha(44), Some(&merge), unix_now());
        }
        if stage == "review" {
            let mut log = passes(&rig, &api, 1);
            next_released(&rig);
            log.push_str(&passes(&rig, &api, 3));
            has(
                &log,
                &format!("deployed v0.123.0 (chart 1.4.1, {}) at {merge}", new()),
            );
        } else if stage == "rollback" {
            passes(&rig, &api, 1);
            assert_eq!(deploy_writes(&rig), [dispatch_back(&merge)]);
        } else {
            let log = passes(&rig, &api, 5);
            assert!(deploy_writes(&rig).is_empty());
            assert_eq!(checks(&api), 1, "{stage}: {log}");
            assert!(stuck::told_stuck(&rig).is_empty());
        }
    }
}

#[test]
fn quiet_release_tips_still_compare_pins_with_one_shared_read() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (_api, _) = serve_deploy(&rig, live(&merge));
    beside(&rig, &forge, BOTH);
    forge.answer("tips", tips(&[20; 3]));
    forge.main_at(&merge);
    forge.pins_at(&merge, &together(BOTH, false).join("\n"));
    let passed =
        json!({"ended":[{"tag":"v0.123.0","passed":{"digest":new(),"chart_version":"1.4.1"}}]});
    fs::create_dir_all(rig.path("state/cm/demo")).unwrap();
    write_journal(
        &rig,
        "deploy",
        &json!({"releases":{"dekopon":passed,"rain":passed,"wind":passed}}),
    );
    minute_passes(&rig, 4, |pass, _, calls| {
        if pass == 3 {
            assert_eq!(calls.lines().count(), 3, "{calls}");
            assert!(
                calls.contains("query ReleaseTips")
                    && calls.contains("git/ref/heads/main")
                    && calls.contains("contents/apps/example/pins.yaml")
            );
            assert!(deploy_writes(&rig).is_empty());
            next_released(&rig);
        }
        if pass == 4 {
            assert!(!calls.contains(&runs_path(REPO)), "{calls}");
            assert!(deploy_writes(&rig)[0].contains("0.124.0"));
        }
    });
}

#[test]
fn one_app_can_ship_while_another_is_checking_live() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, _) = serve_deploy(&rig, argo);
    passes(&rig, &api, 3);
    beside(&rig, &forge, &["rain"]);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let (original, other) = text.split_once("[release.rain]").unwrap();
    rig.settings(&format!(
        "{original}[release.rain]{}",
        other.replace(
            "\"example-parent\", \"example\"",
            "\"example-parent\", \"weather\""
        )
    ));
    let log = passes(&rig, &api, 1);
    has(&log, "waiting at step 3");
    let writes = deploy_writes(&rig);
    assert_eq!(writes.len(), 2, "{log}");
    assert!(writes[1].contains("branch=weather-") && writes[1].contains("rain-image:"));
}

#[test]
fn a_premerge_failure_is_one_hold_since_the_release_was_ready() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    merged.main_at(&sha(40));
    merged.deploy_runs(&[ship_run(502, &sha(40), Some("failure"))]);
    passes(&rig, &api, 1);
    let since = unix_now() - 3 * 3600;
    let mut released = journal(&rig, "release");
    released["dekopon"]["ended"][0]["at"] = json!(since);
    write_journal(&rig, "release", &json!({"releases":released}));
    passes(&rig, &api, 2);
    let first = stuck::told_stuck(&rig);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["state"], "stalled");
    assert_eq!(stuck::status(&rig)["releases"][0]["since"], since);
    assert!(first[0]["what"].as_str().unwrap().contains("502"));
    let head = sha(43);
    forge.main_at(&head);
    forge.pins_at(&head, &pins(true));
    forge
        .after()
        .deploy_runs(&[ship_run(503, &head, Some("failure"))]);
    passes(&rig, &api, 1);
    assert_eq!(stuck::told_stuck(&rig), first);
    passes(&rig, &api, 2);
    assert_eq!(deploy_writes(&rig).len(), 2);
    assert_eq!(stuck::told_stuck(&rig), first);
}

#[test]
fn a_schema_move_on_another_row_stops_the_whole_revert_and_names_that_row() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    beside(&rig, &forge, &["rain"]);
    forge.contents("example-org/rain", SCHEMA, "v0.123.0", "4");
    forge.pins_at(&sha(40), &together(&["rain"], true).join("\n"));
    forge.pins_at(&merge, &together(&["rain"], false).join("\n"));
    merged.probe(&merge, "failure");
    let log = passes(&rig, &api, 5);
    let notice = has(&log, "No rollback");
    assert!(
        notice.contains("[release.rain.deploy]")
            && notice.contains("[release.dekopon.deploy]")
            && notice.contains("enabled = false"),
        "{notice}"
    );
    assert_eq!(deploy_writes(&rig).len(), 1);
    assert_eq!(
        journal(&rig, "deploy")["rain"]["cards"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

fn shared_unmerged_rollback(rig: &Rig, changed: &str, probe: &str) -> (StandIn, String, String) {
    let (forge, merged, merge) = ready(rig);
    let (api, scene) = serve_deploy(rig, live(&merge));
    beside(rig, &forge, BOTH);
    forge.pins_at(&sha(40), &together(BOTH, true).join("\n"));
    forge.pins_at(&merge, &together(BOTH, false).join("\n"));
    merged.probe(&merge, "failure");
    let at = sha(48);
    let failed = merged.after();
    unmerged_rollback(&failed, &merge, &at, changed);
    failed.probe(&at, probe);
    passes(rig, &api, 4);
    *scene.argo.lock().unwrap() = live(&at);
    (api, merge, at)
}

fn shared_notices(rig: &Rig, api: &StandIn, merge: &str) -> Vec<String> {
    next_released(rig);
    has(&passes(rig, api, 3), "not deploying v0.124.0");
    assert_eq!(
        deploy_writes(rig),
        [
            expected(&sha(40), together(BOTH, false), &[], None),
            expected(merge, together(BOTH, true), &[], Some(merge)),
        ]
    );
    assert_eq!(checks(api), 0);
    let told = deploy_told(api);
    assert_eq!(told.len(), 3, "{told:?}");
    let kept = journal(rig, "deploy");
    for (name, repo) in [
        ("dekopon", REPO),
        ("rain", "example-org/rain"),
        ("wind", "example-org/wind"),
    ] {
        let ended = &kept[name]["ended"][0];
        assert_eq!(ended["tag"], "v0.123.0");
        assert_eq!(ended["failed"]["merged"], true);
        let line = ended["failed"]["line"].as_str().unwrap();
        assert!(
            line.starts_with(&format!("{repo}: the deploy of v0.123.0 failed at step 4")),
            "{line}"
        );
        assert!(line.contains(&format!("it merged as {merge}.")), "{line}");
        assert!(told.iter().any(|t| t == line), "{told:?}");
    }
    told
}

#[test]
fn an_unmerged_rollback_reports_each_rows_pins_when_the_shared_probe_fails() {
    let rig = Rig::new();
    let changed = together(BOTH, false)
        .join("\n")
        .replace("wind-appVersion: 0.123.0", "wind-appVersion: 0.124.0");
    let (api, merge, at) = shared_unmerged_rollback(&rig, &changed, "failure");
    passes(&rig, &api, 3);
    for line in shared_notices(&rig, &api, &merge) {
        let version = if line.starts_with("example-org/wind:") {
            "v0.124.0"
        } else {
            "v0.123.0"
        };
        assert!(line.contains(&format!(
            "Main pins {version} at {at}: its live check failed at step 4 (the probe): the probe run 610 ended failure"
        )), "{line}");
    }
}

#[test]
fn an_unmerged_rollback_names_the_unreadable_row_in_each_notice() {
    let rig = Rig::new();
    let changed = together(BOTH, false)
        .join("\n")
        .replace("wind-appVersion: 0.123.0", "");
    let (api, merge, at) = shared_unmerged_rollback(&rig, &changed, "success");
    for line in shared_notices(&rig, &api, &merge) {
        assert!(
            line.contains(&format!(
                "The pins for wind on main at {at} do not read as a release. Nothing was checked"
            )),
            "{line}"
        );
    }
}

#[test]
fn an_unmerged_rollback_detects_only_a_siblings_digest_changing() {
    let rig = Rig::new();
    let changed = together(BOTH, false).join("\n").replace(
        &format!("wind-image: {}", new()),
        &format!("wind-image: {}", digest(0xee)),
    );
    let (api, merge, at) = shared_unmerged_rollback(&rig, &changed, "success");
    let log = passes(&rig, &api, 2);
    assert!(has(&log, "waiting at step 3").contains(&digest(0xee)));
    assert!(deploy_told(&api).is_empty());
    ends_in(&rig, 0);
    passes(&rig, &api, 2);
    for line in shared_notices(&rig, &api, &merge) {
        assert!(
            line.contains(&format!(
                "Main pins v0.123.0 at {at}: its live check failed at step 3"
            )),
            "{line}"
        );
        assert!(line.contains(&digest(0xee)), "{line}");
    }
}

#[test]
fn disabling_the_first_row_keeps_the_shared_run_and_rollback() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    beside(&rig, &forge, BOTH);
    forge.pins_at(&sha(40), &together(BOTH, true).join("\n"));
    forge.pins_at(&merge, &together(BOTH, false).join("\n"));
    merged.main_at(&sha(40));
    merged.deploy_runs(&[ship_run(502, &sha(40), None)]);
    passes(&rig, &api, 1);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replacen("enabled = true", "enabled = false", 1));
    passes(&rig, &api, 2);
    assert_eq!(deploy_writes(&rig).len(), 1);
    forge.main_at(&merge);
    forge.deploy_runs(&[ship_run(502, &sha(40), Some("success"))]);
    forge.probe(&merge, "failure");
    passes(&rig, &api, 2);
    assert_eq!(
        deploy_writes(&rig)[1],
        expected(&merge, together(BOTH, true), &[], Some(&merge))
    );
}

#[test]
fn a_persons_put_back_during_the_check_survives_past_on_a_sibling() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    beside(&rig, &forge, BOTH);
    forge.pins_at(&merge, &together(BOTH, false).join("\n"));
    merged.probe(&merge, "failure");
    let back = sha(43);
    merged.main_at(&back);
    merged.parent_of(&back, &merge);
    merged.pins_at(&back, &together(BOTH, true).join("\n"));
    merged.probe(&back, "success");
    passes(&rig, &api, 3);
    *scene.argo.lock().unwrap() = put_back(&back);
    passes(&rig, &api, 4);
    assert_eq!(checks(&api), 1);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replacen("enabled = true", "enabled = true\npast = \"0.123.0\"", 1));
    passes(&rig, &api, 2);
    assert_eq!(deploy_writes(&rig).len(), 1);
}

#[test]
fn a_withdrawn_release_stays_off_the_page_while_others_wait() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    forge.main_at(&merge);
    forge.probe(&merge, "success");
    passes(&rig, &api, 4);
    assert_eq!(checks(&api), 1);
    forge.main_at(&sha(40));
    passes(&rig, &api, 1);
    beside(&rig, &forge, &["rain"]);
    merged.main_at(&sha(40));
    merged.deploy_runs(&[ship_run(502, &sha(40), None)]);
    passes(&rig, &api, 2);
    assert!(
        word::said(&api).last().unwrap()["releases"][0]
            .get("live")
            .is_none()
    );
    next_released(&rig);
    forge.deploy_runs(&[ship_run(502, &sha(40), Some("failure"))]);
    wait_for_client(&rig, &forge);
    let log = passes(&rig, &api, 3);
    has(&log, "holding the deploy of v0.124.0");
    assert!(
        word::said(&api).last().unwrap()["releases"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("live").is_none())
    );
}

#[test]
fn a_client_hold_keeps_its_clock_while_a_sibling_deploys() {
    let rig = Rig::new();
    let (forge, merged, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    beside(&rig, &forge, BOTH);
    wait_for_client(&rig, &forge);
    merged.deploy_runs(&[ship_run(502, &sha(40), None)]);
    passes(&rig, &api, 1);
    stuck::two_hours_on(&rig, 1, "step");
    passes(&rig, &api, 2);
    assert!(
        stuck::told_stuck(&rig)
            .iter()
            .any(|e| e["state"] == "stalled"
                && e["what"].as_str().unwrap().contains("a released client"))
    );
}

#[test]
fn a_deploy_waits_on_grant_format_alone() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    wait_for_client(&rig, &forge);
    client_released(&rig, &forge, "0.4.0", &["/v1/old"]);
    let mut doc: Value = serde_json::from_str(&api_document(&["/v1/old"])).unwrap();
    doc["x-cm-grants"]["format"] = json!(2);
    forge.contents(REPO, SERVES, "v0.123.0", &doc.to_string());
    let log = passes(&rig, &api, 3);
    has(&log, "x-cm-grants.format");
    assert!(deploy_writes(&rig).is_empty());
}

#[test]
fn a_newer_workload_includes_the_source_of_a_release_that_stamps_the_api() {
    shared_workload(false);
}

#[test]
fn live_waits_keep_the_time_pending_cards_read_the_workload() {
    shared_workload(true);
}

fn shared_workload(pending: bool) {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    word::wanted_release(&forge);
    let mut wait = word::fact("running", "live", "dekopon");
    wait["version"] = json!("0.122.0");
    let mut current = word::fact("current", "live", "dekopon");
    current["version"] = json!("0.123.0");
    let mut app = live(&merge);
    app.tree["nodes"][1]["images"] = json!([IMAGE]);
    let (api, scene) = if pending {
        let mut published = word::fact("published", "released", "dekopon");
        published["version"] = json!("0.123.0");
        word::publications(
            &forge,
            REPO,
            json!([{"tagName":"v0.123.0","isDraft":false}]),
        );
        let mut landed = word::fact("landed", "live", "dekopon");
        landed["commit"] = json!(sha(10));
        word::tag(&forge, "0.121.0", 1, 0, "On main");
        word::compare(&forge, REPO, 10, 1, &[]);
        serve_report(
            &rig,
            app,
            vec![],
            json!([published, wait, current, landed]),
            Some(true),
        )
    } else {
        let mut rain = current.clone();
        rain["key"] = json!("rain");
        rain["row"] = json!("rain");
        rain["repo"] = json!("example-org/rain");
        let served = serve_with_facts(&rig, app, vec![], json!([wait, current, rain]));
        beside(&rig, &forge, &["rain"]);
        served
    };
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace("enabled = true", "enabled = false"));
    let publication = pending.then(|| forge.hold(&word::publication_path(REPO)));
    let comparison = forge.hold(&word::comparison_path(REPO, 10, 30));
    let runner = start(&rig, &api);
    if let Some(publication) = publication {
        // Only pending reporting can read the pods while the first wait is blocked.
        publication.entered();
        calls(&api, "/resource-tree", 1);
        thread::sleep(Duration::from_secs(1));
        publication.release();
    }
    comparison.entered();
    assert_eq!(requests(&api, "/resource-tree").len(), 1);
    scene.argo.lock().unwrap().tree["nodes"][1]["images"] = json!([IMAGE.replace("123", "121")]);
    thread::sleep(Duration::from_secs(1));
    comparison.release();
    calls(&api, FACTS, 4);
    runner.stop();

    let reports = word::reports(&api);
    let first = &reports[0];
    let next = &reports[1];
    let requests = api.requests();
    for pass in requests
        .split(|r| r.path == FACTS && r.method == "PUT")
        .take(2)
    {
        let trees = pass
            .iter()
            .filter(|r| r.path.ends_with("/resource-tree"))
            .count();
        assert_eq!(trees, if pending { 1 } else { 2 });
    }
    let first_live = usize::from(pending);
    assert_eq!(
        first["readings"][first_live]["reason"],
        format!("includes {}", sha(10))
    );
    let at = first["at"].as_u64().unwrap();
    let pass = first["pass"].as_u64().unwrap();
    // Even a lower pass number wins if another loop saw the rollback a second later.
    let rollback = (at + 1, pass - 1);
    let mut keys = vec!["running", "current"];
    if pending {
        assert_eq!(first["rows"][0]["pending_cards"], json!([]));
        keys.push("landed");
    } else {
        let rain = &first["readings"][2];
        assert_eq!(rain["seen"], "0.121.0", "{rain}");
        assert!(rain["offset"].as_u64().unwrap() >= 1, "{rain}");
    }
    for (i, key) in keys.into_iter().enumerate() {
        let yes = &first["readings"][first_live + i];
        let no = &next["readings"][first_live + i];
        assert_eq!(yes["key"], key);
        assert_eq!(yes["answer"], "yes", "{yes}");
        assert_eq!(yes["seen"], "0.123.0");
        assert_eq!(yes["offset"], 0, "{yes}");
        assert!(
            rollback > (at + yes["offset"].as_u64().unwrap(), pass),
            "{yes}"
        );
        assert_eq!(no["key"], key);
        assert_eq!(no["answer"], "no", "{no}");
        assert_eq!(no["seen"], "0.121.0");
    }
}

#[test]
fn a_cached_workload_failure_keeps_its_start_and_reason() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut wait = word::fact("running", "live", "dekopon");
    wait["version"] = json!("0.123.0");
    let mut landed = word::fact("landed", "live", "dekopon");
    landed["commit"] = json!(sha(10));
    let mut app = live(&merge);
    app.tree = Value::Null;
    let (api, _) = serve_with_facts(&rig, app, vec![], json!([wait, landed]));
    let tree = api.hold(1, |r| r.path.ends_with("/resource-tree"));
    let runner = rig.run(&api, "60");
    calls(&api, "/resource-tree", 1);
    thread::sleep(Duration::from_secs(1));
    drop(tree);
    calls(&api, FACTS, 2);
    runner.stop();
    assert_eq!(requests(&api, "/resource-tree").len(), 1);
    let reports = word::reports(&api);
    let readings = reports[0]["readings"].as_array().unwrap();
    assert_eq!(readings.len(), 2);
    for reading in readings {
        assert_eq!(reading["answer"], "unknown", "{reading}");
        assert!(reading["reason"].as_str().unwrap().contains("500"));
        assert_eq!(reading["offset"], 0, "{reading}");
    }
}

#[test]
fn a_paused_deploy_still_reads_chart_images_and_wanted_hotfixes() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let mut live_now = word::fact("running", "live", "dekopon");
    live_now["version"] = json!("0.123.0");
    let mut hotfix = word::fact("hotfix", "live", "dekopon");
    hotfix["version"] = json!("0.122.0");
    word::wanted_hotfix(&forge);
    word::publications(
        &forge,
        REPO,
        json!([
            {"tagName":"v0.123.0","isDraft":false,"description":format!("## Container images\n- {IMAGE}-1.4.1@{}",new())}
        ]),
    );
    let (api, _) = serve_with_facts(&rig, live(&merge), vec![], json!([live_now, hotfix]));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(
        &settings
            .replace("enabled = true", "enabled = false")
            .replace("example-app:v{core}", "example-app:v{core}-{chart}"),
    );
    passes(&rig, &api, 1);
    let report = &word::reports(&api)[0];
    assert_eq!(report["rows"][0]["kinds"], json!(["released", "live"]));
    assert_eq!(report["readings"][0]["answer"], "yes", "{report}");
    assert_eq!(report["readings"][1]["answer"], "no", "{report}");
}

#[test]
fn pending_cards_follow_the_serving_build_across_tags_rollouts_and_rollback() {
    use release_paths::{Did::*, main_line};

    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    advance(&forge); // v0.123.0 pinned, v0.122.0 still serving.
    let (api, scene) = serve_report(&rig, put_back(&merge), vec![], json!([]), Some(true));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(
        &settings
            .replace("enabled = true", "enabled = false")
            .replace(
                "[release.dekopon]",
                r#"[release.dekopon]
paths = ["src/", "!src/tool/"]
also_counts = ["bump/"]"#,
            ),
    );
    word::publications(
        &forge,
        REPO,
        json!([
            {"tagName":"v0.122.0","isDraft":false,"description":format!("## Container images\n- {}@{}",IMAGE.replace("123","122"),old())},
            {"tagName":"v0.123.0","isDraft":false,"description":format!("## Container images\n- {IMAGE}@{}",new())}
        ]),
    );
    word::tag(&forge, "0.122.0", 10, 9, "On main");
    word::tag(
        &forge,
        "0.123.0",
        30,
        20,
        &format!("Release 0.123.0 publish {}", sha(20)),
    );
    forge.answer(
        &format!("repos/{REPO}/pulls/5"),
        json!({"head":{"ref":"card/demo/one"}}),
    );
    forge.answer(
        &format!("repos/{REPO}/pulls/6"),
        json!({"head":{"ref":"card/other/away"}}),
    );
    let mut commits = vec![
        (29, GitReverted(28)),
        (28, From("card/demo/restored")),
        (27, From("card/demo/tool")),
        (26, From("card/other/foreign")),
        (25, From("bump/demo/ordinary")),
        (24, Titled),
        (23, Landed),
        (22, Landed),
        (21, From("topic/demo/ordinary")),
        (20, Merged),
        (19, From("card/DEMO/A")),
    ];
    let history = |commits: &[_]| {
        let mut nodes = main_line(commits, 10);
        let foreign = nodes
            .iter_mut()
            .find(|node| node["oid"] == sha(23))
            .unwrap();
        foreign["message"] = json!(
            foreign["message"]
                .as_str()
                .unwrap()
                .replace("#5", "#6")
                .replace("one~", "away~")
        );
        let rest = nodes.split_off(5);
        forge.history(
            &format!("-at-{}", sha(10)),
            &sha(9),
            nodes.clone(),
            Some("next"),
        );
        forge.history("", &sha(20), nodes, Some("next"));
        forge.history("-next", &sha(20), rest, None);
    };
    history(&commits);
    for id in 19..=31 {
        forge.files(id, &["src/lib.rs"]);
    }
    forge.files(27, &["src/tool/main.rs"]);
    let check = |argo, expected: Option<Value>| {
        *scene.argo.lock().unwrap() = argo;
        let n = word::reports(&api).len();
        let log = passes(&rig, &api, 1);
        let report = &word::reports(&api)[n];
        assert_eq!(report["readings"], json!([]));
        assert_eq!(
            report["rows"][0].get("pending_cards"),
            expected.as_ref(),
            "{report} {log}"
        );
    };
    check(put_back(&merge), Some(json!(["A", "one"])));
    check(live(&merge), Some(json!(["one"])));
    word::tag(&forge, "0.124.0", 29, 28, "On main");
    let mut current = live(&merge);
    current.tree["nodes"][1]["images"] = json!([IMAGE.replace("123", "124")]);
    check(current, Some(json!([])));
    check(put_back(&merge), Some(json!(["A", "one"])));
    commits.insert(0, (31, Reverted(29)));
    history(&commits);
    check(put_back(&merge), Some(json!(["A", "one", "restored"])));
    // A missing file list would silently drop a card from an otherwise valid row.
    forge.answer(
        &format!("repos/{REPO}/commits/{}?per_page=100", sha(28)),
        json!([{}]),
    );
    check(put_back(&merge), None);
}

#[test]
fn pending_cards_decode_merged_and_direct_child_branches() {
    use release_paths::{Did::*, main_line};

    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    advance(&forge);
    let mut app = live(&merge);
    app.tree["nodes"][1]["images"] = json!([IMAGE]);
    let (api, _) = serve_report(&rig, app, vec![], json!([]), Some(true));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace("enabled = true", "enabled = false"));
    word::tag(
        &forge,
        "0.123.0",
        30,
        20,
        &format!("Release 0.123.0 publish {}", sha(20)),
    );
    let mut nodes = main_line(
        &[
            (23, From("card/other/parent%7Eaway")),
            (22, Landed),
            (21, From("card/demo/parent%7Echild%2Eone")),
        ],
        20,
    );
    nodes[1]["message"] = json!(
        nodes[1]["message"]
            .as_str()
            .unwrap()
            .replace("one~ship", "Parent~Child.two~ship")
    );
    forge.history("", &sha(20), nodes, None);
    let pull = format!("repos/{REPO}/pulls/5");
    forge.answer(
        &pull,
        json!({"head":{"ref":"card/demo/parent%7Echild%2Etwo"}}),
    );
    let log = passes(&rig, &api, 1);
    let report = &word::reports(&api)[0];
    assert_eq!(
        report["rows"][0]["pending_cards"],
        json!(["parent~child.one", "Parent~Child.two"]),
        "{report} {log}"
    );
    // An adopted branch without an epoch cannot establish where the card belongs.
    forge.answer(&pull, json!({"head":{"ref":"card/adopted"}}));
    let n = word::reports(&api).len();
    let log = passes(&rig, &api, 1);
    let report = &word::reports(&api)[n];
    assert_eq!(
        report["rows"][0].get("pending_cards"),
        None,
        "{report} {log}"
    );
    assert!(
        log.contains("no epoch in card branch name adopted"),
        "{log}"
    );
}

#[test]
fn pending_cards_credit_an_adopted_merge() {
    adopted_pull(release_paths::Did::From("card/demo/draft"));
}

#[test]
fn pending_cards_credit_an_adopted_direct_landing() {
    adopted_pull(release_paths::Did::Landed);
}

fn adopted_history(forge: &Forge, scene: &Scene, landing: release_paths::Did, recorded: u32) {
    use release_paths::{Did::*, main_line};

    let mut nodes = main_line(
        &[
            (24, From("card/other/foreign")),
            (23, From("card/demo/PEAR")),
            (22, From("card/demo/pear")),
            (21, landing),
        ],
        20,
    );
    if matches!(landing, Landed) {
        nodes[3]["message"] = json!(
            nodes[3]["message"]
                .as_str()
                .unwrap()
                .replace("one~ship", "orchard~ship")
        );
        forge.answer(
            &format!("repos/{REPO}/pulls/5"),
            json!({"head":{"ref":"card/demo/draft"}}),
        );
    }
    forge.history("", &sha(20), nodes, None);
    *scene.endings.lock().unwrap() = vec![
        json!({"card":"draft","lane":"build","state":"cancelled","replaced_by":["orchard"],"merge_commit":sha(21)}),
        json!({"card":"orchard","lane":"build","state":"shipped","merge_commit":sha(recorded),"archived_at":10}),
    ];
}

fn adopted_pull(landing: release_paths::Did) {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    advance(&forge);
    let mut app = live(&merge);
    app.tree["nodes"][1]["images"] = json!([IMAGE]);
    let (api, scene) = serve_report(&rig, app, vec![], json!([]), Some(true));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace("enabled = true", "enabled = false"));
    word::tag(&forge, "0.123.0", 20, 19, "On main");
    word::tag(&forge, "0.124.0", 24, 23, "On main");
    adopted_history(&forge, &scene, landing, 21);
    let check = |expected: Value| {
        let n = word::reports(&api).len();
        let log = passes(&rig, &api, 1);
        let report = &word::reports(&api)[n];
        assert_eq!(report["readings"], json!([]));
        assert_eq!(
            report["rows"][0]["pending_cards"], expected,
            "{report} {log}"
        );
    };
    check(json!(["orchard", "pear"]));
    scene.argo.lock().unwrap().tree["nodes"][1]["images"] = json!([IMAGE.replace("123", "124")]);
    check(json!([]));
}

#[test]
fn unknown_pending_cards_leave_other_rows_and_wait_readings_intact() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let mut wait = word::fact("live", "live", "dekopon");
    wait["version"] = json!("0.123.0");
    let mut app = live(&merge);
    app.tree["nodes"][1]["images"] = json!([IMAGE]);
    let (api, scene) = serve_report(&rig, app.clone(), vec![], json!([wait]), Some(true));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let repo = word::cm_repo();
    rig.settings(&format!(
        r#"{}
[release.runner]
repository = "{repo}"
workflow = "release.yml"
tag_prefix = "cm-"
every = 6
card_prefix = "card/"
jobs = ["build"]

[release.tool]
repository = "{REPO}"
workflow = "tool.yml"
bump = "patch"
tag_prefix = "tool-"
every = 6
card_prefix = "card/"
jobs = ["build"]
"#,
        settings.replace("enabled = true", "enabled = false")
    ));
    forge.history_for(
        repo,
        "",
        &sha(9),
        line(&[(sha(11), "card/demo/runner-change")], &sha(10)),
        None,
    );
    forge.answer(
        &format!("repos/{repo}/commits/refs/tags/cm-0.122.0"),
        json!({"sha":sha(10),"parents":[{"sha":sha(9)}],"commit":{"message":"On main"}}),
    );
    word::tag(&forge, "0.123.0", 99, 20, "Unrelated fix");
    let check = |expected: &str, cards: Option<Value>| {
        let before = argo_calls(&api, "GET", "/api/v1/applications/example/resource-tree");
        let n = word::reports(&api).len();
        let mut cmd = rig.cmd(&api);
        cmd.env("CM_RUN_VERSION", "0.122.0")
            .env("CM_TEST_FACTS_MS", "1500");
        let runner = rig.run_with(cmd, "60");
        let report = until(|| word::reports(&api).get(n).cloned());
        let log = text(&runner.stop()).1;
        assert_eq!(
            argo_calls(&api, "GET", "/api/v1/applications/example/resource-tree"),
            before + 1
        );
        assert_eq!(report["readings"][0]["answer"], expected, "{report} {log}");
        let rows = &report["rows"];
        assert_eq!(
            rows[0].get("pending_cards"),
            cards.as_ref(),
            "{report} {log}"
        );
        assert_eq!(
            rows[1]["pending_cards"],
            json!(["runner-change"]),
            "{report} {log}"
        );
        assert_eq!(rows[2]["name"], "tool");
        assert_eq!(rows[2].get("pending_cards"), None);
        log
    };
    let log = check("yes", None);
    assert!(
        log.contains(&format!(
            "release source for {} on main's first-parent line",
            sha(99)
        )),
        "{log}"
    );
    scene.argo.lock().unwrap().tree = Value::Null;
    assert!(check("unknown", None).contains("500"));
    *scene.argo.lock().unwrap() = app;
    word::tag(&forge, "0.123.0", 20, 19, "On main");
    let held = forge.hold(&format!("repos/{REPO}/commits/refs/tags/v0.123.0"));
    let reports = word::reports(&api);
    let runner = rig.run(&api, "60");
    held.entered();
    runner.stop();
    assert_eq!(word::reports(&api), reports);
    assert!(check("yes", None).contains("timed out"));
    held.release();
    check("yes", Some(json!([])));
    adopted_history(&forge, &scene, release_paths::Did::Landed, 25);
    let log = check("yes", None);
    assert!(log.contains("disagrees with card orchard"), "{log}");
    scene.endings.lock().unwrap()[1]["merge_commit"] = json!(sha(21));
    let before = requests(&api, "/ended").len();
    check("yes", Some(json!(["orchard", "pear"])));
    // Both live rows use the same two pages, read afresh for this report.
    assert_eq!(requests(&api, "/ended").len(), before + 2);
    scene.endings.lock().unwrap().clear();
    scene.argo.lock().unwrap().app["status"]["health"]["status"] = json!("Progressing");
    forge.history(
        "",
        &sha(20),
        line(&[(sha(21), "card/demo/next")], &sha(20)),
        None,
    );
    check("no", Some(json!(["next"])));
    scene.argo.lock().unwrap().tree["nodes"][1]["images"] =
        json!([IMAGE, IMAGE.replace("123", "122")]);
    check("no", None);
}
