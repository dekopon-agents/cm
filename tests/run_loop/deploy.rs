//! The deploy of a ready release: the same `gh` as the release's, answering for the deploy
//! repository too, with Argo CD and the gateway's check transport on the stand-in. The check
//! transport checks the signature, headers and body as the gateway does. A failed live check
//! puts back the release before it, v0.122.0 on chart 1.4.0 and the old digest, on the branch
//! `pins/example-0.122.0`.

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use sha2::{Digest, Sha256};

use super::*;

#[path = "deploy_config.rs"]
mod config;
#[path = "release_each.rs"]
mod each;
#[path = "deploy_raise.rs"]
mod raise;

const DEPLOY: &str = "example-org/example-deploy";
const BRANCH: &str = "pins/example-0.123.0";
const BACK: &str = "pins/example-0.122.0";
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
#[derive(Clone)]
enum Turn {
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
    /// The deployed app once its operation was terminated.
    terminated: Option<Value>,
    /// `null` when the resource tree cannot be read.
    tree: Value,
    /// Another origin every application read is redirected to.
    moved: Option<String>,
    fault: Option<Fault>,
}

struct Scene {
    argo: Arc<Mutex<Argo>>,
    turn: Arc<Mutex<Turn>>,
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
        {"kind": "Pod", "name": "example-app-7c9d", "images": [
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
        terminated: None,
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
        terminated: None,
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
    let state = rig.basic(lanes);
    let scene = Scene {
        argo: Arc::new(Mutex::new(argo)),
        turn: Arc::new(Mutex::new(Turn::Answered)),
        health: Arc::new(Mutex::new(Some((200, json!({"version": "0.123.0"}))))),
    };
    let (argo, turn) = (scene.argo.clone(), scene.turn.clone());
    let health = scene.health.clone();
    let api = StandIn::start_with(move |req, _| {
        let path = req.path.as_str();
        if path == "/hook" {
            return Reply::Answer(200, "ok".to_owned());
        }
        if req.method == "PUT" && path.starts_with("/v1/epochs/demo/cards/") {
            let card = path.rsplit('/').next().unwrap();
            let written = json!({"repeated": false, "receipt": {"kind": "created", "card": card},
                "opened": []});
            return Reply::Answer(200, written.to_string());
        }
        if path == "/webhooks/check" {
            if let Err(status) = verified(req) {
                return Reply::Answer(status, String::new());
            }
            let body = |outcome: &str| json!({"outcome": outcome}).to_string();
            return match turn.lock().unwrap().clone() {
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
                ("DELETE", "example/operation") => {
                    if let Some(terminated) = argo.terminated.take() {
                        argo.app = terminated;
                    }
                    json!({})
                }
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

    /// What gh prints for the comparison's `--jq .status`.
    fn compare(&self, main: &str, head: &str, status: &str) {
        let path = format!("repos/{DEPLOY}/compare/{main}...{head}");
        fs::write(self.file(&path, "json"), status).unwrap();
    }

    fn deploy_runs(&self, runs: &[Value]) {
        self.answer(
            &deploy_runs_path(),
            json!({"total_count": runs.len(), "workflow_runs": runs}),
        );
    }

    /// The pull request from the branch, open at `head`, or merged as `merge` now.
    fn pull(&self, head: &str, merge: Option<&str>) {
        self.pull_merged(head, merge, unix_now());
    }

    /// The pull request from the branch, open at `head`, or merged as `merge` at `at`.
    fn pull_merged(&self, head: &str, merge: Option<&str>, at: u64) {
        self.pull_on(BRANCH, 7, head, merge, at);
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
            json!({"sha": sha, "parents": [{"sha": parent, "url": "https://api.example.net/x"}]}),
        );
    }

    fn render(&self, head: &str, conclusion: &str) {
        self.render_run(head, "completed", Some(conclusion));
    }

    fn render_run(&self, head: &str, status: &str, conclusion: Option<&str>) {
        self.answer(
            &format!("repos/{DEPLOY}/commits/{head}/check-runs?check_name=render&per_page=100"),
            json!({"total_count": 1, "check_runs": [{"id": 70, "name": "render",
                "status": status, "conclusion": conclusion}]}),
        );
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

fn deploy_run(id: u64, action: &str, head: &str, conclusion: Option<&str>) -> Value {
    deploy_run_on(BRANCH, id, action, head, conclusion)
}

fn deploy_run_on(
    branch: &str,
    id: u64,
    action: &str,
    head: &str,
    conclusion: Option<&str>,
) -> Value {
    run(
        id,
        &format!("deploy {branch} {action} {head}"),
        conclusion,
        1,
    )
}

fn dispatch(action: &str, head: &str) -> String {
    format!(
        "workflow run deploy.yml -R {DEPLOY} --ref main -f action={action} \
         -f file=apps/example/pins.yaml -f branch={BRANCH} \
         -f lines=[\"appVersion: 0.123.0\",\"chartVersion: 1.4.1\",\"image: {}\"] \
         -f expected_head={head} -f rollback=false",
        new()
    )
}

/// A dispatch of the rollback to v0.122.0.
fn dispatch_back(action: &str, head: &str) -> String {
    format!(
        "workflow run deploy.yml -R {DEPLOY} --ref main -f action={action} \
         -f file=apps/example/pins.yaml -f branch={BACK} \
         -f lines=[\"appVersion: 0.122.0\",\"chartVersion: 1.4.0\",\"image: {}\"] \
         -f expected_head={head} -f rollback=true",
        old()
    )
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
/// image's digest beside a `-debug` image that shares its prefix; the deploy repository's
/// `main` at `sha(40)`, pinning v0.122.0. The open dispatch opens pull request 7 at `sha(41)`,
/// its render check passing; the merge dispatch merges it as `sha(42)` on `main`, its probe
/// passing. Both releases declare store schema 3. Above v0.122.0, main landed the cards `w` of the
/// epoch `older` and `z` of `demo`, the release's source, and `later` above it. Returns the forge as it is after the open,
/// and the merge commit.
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
    let (main, head, merge) = (sha(40), sha(41), sha(42));
    forge.main_at(&main);
    forge.deploy_runs(&[]);
    forge.pins_at(&main, &pins(true));
    forge.pins_at(&merge, &pins(false));
    forge.parent_of(&merge, &main);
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
    let opened = forge.after();
    opened.deploy_runs(&[deploy_run(501, "open", &main, Some("success"))]);
    opened.pull(&head, None);
    opened.render(&head, "success");
    let merged = opened.after();
    merged.deploy_runs(&[
        deploy_run(502, "merge", &head, Some("success")),
        deploy_run(501, "open", &main, Some("success")),
    ]);
    merged.pull(&head, Some(&merge));
    merged.probe(&merge, "success");
    merged.main_at(&merge);
    (forge, opened, merge)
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
fn a_release_in_the_deploy_target_reads_after_the_deploy_dispatch() {
    let rig = Rig::new();
    let (_, opened, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let repo = DEPLOY.to_ascii_uppercase();
    rig.settings(&format!(
        r#"{settings}
[release.pins]
repository = "{repo}"
workflow = "release.yml"
tag_prefix = "v"
every = 1
card_prefix = "card/"
jobs = ["build"]
"#
    ));
    let preview = preview_run(901, &sha(40), None);
    opened.answer(&runs_path(&repo), json!({"workflow_runs":[preview]}));
    opened.answer(
        &format!("repos/{repo}/git/matching-refs/tags/v"),
        json!([[{"ref":"refs/tags/v0.122.0","object":{"sha":sha(39),"type":"commit"}}]]),
    );
    let log = one_pass(&rig, &api);
    has_line(
        &log,
        &format!("{repo}: waiting for the preview run 901 of 0.123.0"),
    );
    assert_eq!(writes(&rig), [dispatch("open", &sha(40))]);
}

#[test]
fn a_ready_release_is_opened_merged_checked_live_and_deployed() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 5);
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert!(
        !calls.contains(&format!("repos/{DEPLOY}/compare/")),
        "{calls}"
    );
    assert_eq!(
        deploy_writes(&rig),
        vec![dispatch("open", &sha(40)), dispatch("merge", &sha(41))]
    );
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
    assert_eq!(deploy_writes(&rig).len(), 2);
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
fn a_drain_goes_on_with_the_deploy_in_flight() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    drain::hold_workers(&rig);
    let build = lane("build", &["card-1"], 1, 0);
    let (api, scene) = serve_deploy_beside(&rig, argo, vec![build]);
    let runner = start(&rig, &api);
    drain::held(&rig, &api);
    until(|| (deploy_writes(&rig).len() == 2).then_some(()));
    drain::drain(&runner, &api);
    // Every check holds from here on but the turn. The drain asks none, and however long it
    // lasts takes nothing from the minutes left.
    let (before, since) = (spent(&rig), Instant::now());
    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    drain::more_passes(&api, 20);
    let lasted = since.elapsed();
    drain::let_go(&rig);
    let log = text(&runner.finish()).1;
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
            let hold = forge.hold(&deploy_runs_path());
            runner = start(&rig, &api);
            hold.terminate(&runner);
        }
        let log = text(&runner.finish()).1;
        assert!(deploy_writes(&rig).is_empty(), "{posting}: {log}");
        passes(&rig, &api, 1);
        assert_eq!(deploy_writes(&rig)[0], dispatch("open", &sha(40)));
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
    let log = passes(&rig, &api, 2);
    assert!(!log.contains(AGAIN), "{log}");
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
        let (forge, merge) = earlier_merge(&rig);
        advance(&forge);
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
    let (_, opened, merge) = ready(&rig);
    let merged = Forge(opened.0.join("after"));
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
    assert_eq!(
        deploy_writes(&rig),
        vec![dispatch("open", &sha(40)), dispatch("merge", &sha(41))]
    );
}

#[test]
fn only_a_later_revision_on_mains_first_parent_line_counts() {
    let rig = Rig::new();
    let (_, opened, merge) = ready(&rig);
    let merged = Forge(opened.0.join("after"));
    let (side, later, head) = (sha(43), sha(44), sha(45));
    merged.main_at(&head);
    merged.answer(
        &format!("repos/{DEPLOY}/commits/{head}"),
        json!({"sha": head, "parents": [{"sha": later}, {"sha": side}]}),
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
    let (_, opened, merge) = ready(&rig);
    let merged = Forge(opened.0.join("after"));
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
    has(&log, "checking the release it pins, v0.122.0");
    assert_eq!(checks(&api), 0);
    *scene.argo.lock().unwrap() = put_back(&later);
    let log = passes(&rig, &api, 3);
    has(
        &log,
        &format!("main had already gone back to v0.122.0, at {later}: its live check passed"),
    );
    assert_eq!(
        deploy_writes(&rig),
        vec![dispatch("open", &sha(40)), dispatch("merge", &sha(41))]
    );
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
    let (_, opened, merge) = ready(&rig);
    let merged = Forge(opened.0.join("after"));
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
    assert_eq!(
        deploy_writes(&rig).last(),
        Some(&dispatch_back("open", &restored))
    );
}

#[test]
fn an_open_that_picked_up_newer_main_merges_without_an_update() {
    let rig = Rig::new();
    let (_, opened, merge) = ready(&rig);
    opened.main_at(&sha(43));
    opened.compare(&sha(43), &sha(41), "ahead");
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 5);
    assert_eq!(
        deploy_writes(&rig),
        [dispatch("open", &sha(40)), dispatch("merge", &sha(41))]
    );
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(checks(&api), 1);
}

#[test]
fn an_open_that_picked_up_newer_main_still_needs_a_green_render() {
    let rig = Rig::new();
    let (forge, opened, merge) = ready(&rig);
    let head = sha(41);
    opened.main_at(&sha(43));
    opened.compare(&sha(43), &head, "ahead");
    opened.render_run(&head, "in_progress", None);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 2);
    has(&log, &format!("waiting for the render check on {head}"));
    assert_eq!(deploy_writes(&rig), [dispatch("open", &sha(40))]);

    forge.render(&head, "failure");
    let log = passes(&rig, &api, 2);
    has(&log, &format!("the render check on {head} ended failure"));
    assert_eq!(deploy_writes(&rig), [dispatch("open", &sha(40))]);
}

#[test]
fn an_unreadable_comparison_leaves_the_green_pull_open() {
    let rig = Rig::new();
    let (forge, opened, merge) = ready(&rig);
    let (main, head) = (sha(43), sha(41));
    opened.main_at(&main);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 2);
    let line = has(&log, &format!("compare/{main}...{head}"));
    assert!(line.contains("HTTP 404"), "{line}");
    assert_eq!(deploy_writes(&rig), [dispatch("open", &sha(40))]);

    forge.compare(&main, &head, "unknown");
    let log = passes(&rig, &api, 1);
    has(&log, "unexpected status \"unknown\"");
    assert_eq!(deploy_writes(&rig), [dispatch("open", &sha(40))]);

    forge.compare(&main, &head, "ahead");
    let log = passes(&rig, &api, 4);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(
        deploy_writes(&rig),
        [dispatch("open", &sha(40)), dispatch("merge", &head)]
    );
}

/// Main moves once the pull request of `ready` is open, so an update comes before the merge.
/// Returns the head the update leaves.
fn main_moves(rig: &Rig, opened: &Forge, merge: &str) -> String {
    let (moved, rebased) = (sha(43), sha(44));
    opened.main_at(&moved);
    opened.compare(&moved, &sha(41), "diverged");
    // The merge comes after an update now.
    fs::rename(opened.0.join("after"), rig.path("merged")).unwrap();
    let updated = opened.after();
    updated.deploy_runs(&[
        deploy_run(503, "update", &sha(41), Some("success")),
        deploy_run(501, "open", &sha(40), Some("success")),
    ]);
    updated.pull(&rebased, None);
    updated.render(&rebased, "success");
    fs::rename(rig.path("merged"), updated.0.join("after")).unwrap();
    let after = Forge(updated.0.join("after"));
    after.deploy_runs(&[
        deploy_run(504, "merge", &rebased, Some("success")),
        deploy_run(503, "update", &sha(41), Some("success")),
    ]);
    after.pull(&rebased, Some(merge));
    rebased
}

#[test]
fn main_moving_between_open_and_merge_updates_once_then_merges_the_new_head() {
    let rig = Rig::new();
    let (_, opened, merge) = ready(&rig);
    let rebased = main_moves(&rig, &opened, &merge);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 6);
    assert_eq!(
        deploy_writes(&rig),
        vec![
            dispatch("open", &sha(40)),
            dispatch("update", &sha(41)),
            dispatch("merge", &rebased),
        ]
    );
    has(&log, &format!("{REPO}: deployed v0.123.0"));
}

#[test]
fn an_update_that_picked_up_newer_main_waits_for_the_new_heads_render() {
    let rig = Rig::new();
    let (forge, opened, merge) = ready(&rig);
    let head = main_moves(&rig, &opened, &merge);
    let updated = Forge(opened.0.join("after"));
    updated.main_at(&sha(45));
    updated.compare(&sha(45), &head, "ahead");
    // The old head is still green.
    updated.render_run(&head, "in_progress", None);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 3);
    has(&log, &format!("waiting for the render check on {head}"));
    let mut writes = vec![dispatch("open", &sha(40)), dispatch("update", &sha(41))];
    assert_eq!(deploy_writes(&rig), writes);

    forge.render(&head, "success");
    let log = passes(&rig, &api, 4);
    writes.push(dispatch("merge", &head));
    assert_eq!(deploy_writes(&rig), writes);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(checks(&api), 1);
}

#[test]
fn a_deploy_run_in_flight_for_the_branch_is_waited_for_and_nothing_dispatched() {
    let rig = Rig::new();
    let (forge, _, _) = ready(&rig);
    forge.deploy_runs(&[deploy_run(499, "open", &sha(39), None)]);
    let (api, _) = serve_deploy(&rig, live(&sha(42)));
    let log = passes(&rig, &api, 3);
    has(
        &log,
        &format!("deploy run 499 for {BRANCH} is queued or running; waiting for it"),
    );
    assert_eq!(deploy_writes(&rig), Vec::<String>::new());
}

#[test]
fn an_open_run_made_elsewhere_is_followed_to_its_pull_request_and_not_made_again() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    // An open at main's head, queued before the loop's first deploy pass.
    forge.deploy_runs(&[deploy_run(499, "open", &sha(40), None)]);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 3);
    has(
        &log,
        &format!("deploy run 499 for {BRANCH} is queued or running; waiting for it"),
    );
    // It succeeds, and its pull request shows, with no write of the loop's.
    advance(&forge);
    forge.deploy_runs(&[deploy_run(499, "open", &sha(40), Some("success"))]);
    let log = passes(&rig, &api, 5);
    assert_eq!(deploy_writes(&rig), vec![dispatch("merge", &sha(41))]);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
}

#[test]
fn an_open_run_already_made_for_the_head_is_followed_not_made_again() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    // The open at main's head succeeded before the loop's first deploy pass.
    advance(&forge);
    forge.deploy_runs(&[deploy_run(499, "open", &sha(40), Some("success"))]);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 5);
    has(&log, "the open run 499 was already made; following it");
    assert_eq!(deploy_writes(&rig), vec![dispatch("merge", &sha(41))]);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
}

/// The first open succeeds with no open pull. Main has moved since the merge, and Argo
/// and the probe still show the merge itself.
fn earlier_merge(rig: &Rig) -> (Forge, String) {
    let (forge, opened, merge) = ready(rig);
    let main = sha(43);
    forge.main_at(&main);
    forge.parent_of(&main, &merge);
    forge.pins_at(&main, &pins(false).replace("replicas: 1", "replicas: 2"));
    forge.probe(&merge, "success");
    opened.deploy_runs(&[deploy_run(501, "open", &main, Some("success"))]);
    opened.pull_merged(&sha(41), Some(&merge), unix_now() - 6 * 3600);
    (forge, merge)
}

/// Argo uses targetRevision for both the chart version and the two Git branches.
fn chart_and_git_sources(rig: &Rig, forge: &Forge, merge: &str) -> String {
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace("chartVersion: {chart}", "targetRevision: {chart}"));
    let manifest = format!(
        "spec:
  sources:
    - chart: example-app
      targetRevision: 1.4.1
      helm:
        values: |
          appVersion: 0.123.0
          image: {}
          replicas: 1
    - repoURL: https://git.example.net/deploy.git
      targetRevision: main
      ref: values
    - repoURL: https://git.example.net/deploy.git
      targetRevision: main
      path: config
",
        new()
    );
    forge.pins_at(merge, &manifest);
    let later = manifest.replace("replicas: 1", "replicas: 2");
    forge.pins_at(&sha(43), &later);
    later
}

#[test]
fn an_earlier_merge_is_checked_live_once_after_a_successful_open() {
    for dispatched in [true, false] {
        let rig = Rig::new();
        let (forge, merge) = earlier_merge(&rig);
        let writes = if dispatched {
            vec![dispatch("open", &sha(43)).replace("chartVersion", "targetRevision")]
        } else {
            advance(&forge);
            vec![]
        };
        let (api, _) = serve_deploy(&rig, live(&merge));
        chart_and_git_sources(&rig, &forge, &merge);
        let log = passes(&rig, &api, 4);
        let line = format!(
            "{REPO}: deployed v0.123.0 (chart 1.4.1, {}) at {merge}",
            new()
        );
        has(&log, &line);
        passes(&rig, &api, 1);
        let ended = &journal(&rig, "deploy")["dekopon"]["ended"];
        assert_eq!(ended.as_array().unwrap().len(), 1);
        assert_eq!(ended[0]["passed"]["digest"], new());
        assert!(stuck::told_stuck(&rig).is_empty());
        assert_eq!(told(&api).iter().filter(|t| **t == line).count(), 1);
        assert_eq!(checks(&api), 1);
        assert_eq!(argo_calls(&api, "GET", "/api/v1/applications/example"), 1);
        let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
        let reads = |at: &str| {
            calls
                .matches(&format!("contents/apps/example/pins.yaml?ref={at}"))
                .count()
        };
        assert_eq!(reads(&merge), 1);
        assert_eq!(reads(&sha(43)), 2);
        assert_eq!(deploy_writes(&rig), writes);
    }
}

/// A restart must still show the failure, with no merge or rollback dispatch.
fn still_failed(rig: &Rig, api: &StandIn, why: &str) {
    passes(rig, api, 2);
    let entries = stuck::told_stuck(rig);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["part"], "deploy");
    assert_eq!(entries[0]["state"], "failed");
    assert!(
        entries[0]["what"].as_str().unwrap().contains(why),
        "{entries:?}"
    );
    assert!(!told(api).iter().any(|t| t.contains("deployed v0.123.0")));
    assert!(deploy_writes(rig).is_empty());
}

fn no_pull(change: impl FnOnce(&Rig, &Forge, &str)) {
    let rig = Rig::new();
    let (forge, merge) = earlier_merge(&rig);
    advance(&forge);
    let (api, _) = serve_deploy(&rig, live(&merge));
    change(&rig, &forge, &merge);
    has(&passes(&rig, &api, 3), "no pull request is open");
    still_failed(&rig, &api, "no pull request is open");
    assert_eq!(checks(&api), 0);
}

#[test]
fn an_earlier_merge_needs_a_merge_time_even_with_a_commit_on_the_closed_pull() {
    no_pull(|_, forge, merge| {
        forge.answer(
            &format!("repos/{DEPLOY}/pulls?head=example-org:{BRANCH}&state=all&per_page=10"),
            json!([{"number": 7, "state": "closed", "merged_at": null,
                "merge_commit_sha": merge, "head": {"ref": BRANCH, "sha": sha(41)}}]),
        );
    });
}

#[test]
fn an_earlier_merge_needs_the_release_pins_at_both_commits() {
    no_pull(|_, forge, merge| forge.pins_at(merge, &pins(true)));
    no_pull(|_, forge, _| forge.pins_at(&sha(43), &pins(false).replace(&new(), &old())));
    no_pull(|rig, forge, merge| {
        let later = chart_and_git_sources(rig, forge, merge);
        forge.pins_at(&sha(43), &later.replace("1.4.1", "1.4.0"));
    });
    no_pull(|rig, forge, merge| {
        let later = chart_and_git_sources(rig, forge, merge);
        forge.pins_at(
            &sha(43),
            &format!("{later}    - chart: other\n      targetRevision: 1.4.0\n"),
        );
    });
    no_pull(|_, forge, _| {
        let changed = pins(false).replace(&new(), &old());
        forge.pins_at(
            &sha(43),
            &format!("{changed}sidecar:\n  image: {}\n", new()),
        );
    });
    no_pull(|rig, _, _| {
        let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
        rig.settings(&text.replace(", \"image: {digest}\"", ""));
    });
}

#[test]
fn an_earlier_merge_is_not_taken_up_after_a_followed_update() {
    let rig = Rig::new();
    let (forge, merge) = earlier_merge(&rig);
    advance(&forge);
    forge.deploy_runs(&[deploy_run(502, "update", &sha(41), None)]);
    let (api, _) = serve_deploy(&rig, live(&merge));
    has(&passes(&rig, &api, 2), "deploy run 502");
    forge.deploy_runs(&[deploy_run(502, "update", &sha(41), Some("success"))]);
    still_failed(&rig, &api, "no pull request is open");
    assert_eq!(checks(&api), 0);
}

#[test]
fn an_earlier_merge_that_fails_its_probe_after_a_restart_is_never_rolled_back() {
    let rig = Rig::new();
    let (forge, merge) = earlier_merge(&rig);
    advance(&forge);
    forge.answer(&probe_runs(&merge), json!({"workflow_runs": []}));
    let (api, _) = serve_deploy(&rig, live(&merge));
    has(&passes(&rig, &api, 3), "waiting at step 4");
    forge.probe(&merge, "failure");
    let why = format!(
        "the probe run 610 ended failure. No rollback was attempted for earlier merge {merge}."
    );
    has(&passes(&rig, &api, 2), &why);
    still_failed(&rig, &api, &why);
    assert_eq!(checks(&api), 0);
}

#[test]
fn an_earlier_merge_needs_the_pins_on_main_even_after_the_turn() {
    let rig = Rig::new();
    let (forge, merge) = earlier_merge(&rig);
    advance(&forge);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let held = hold_the_turn(&rig, &api);
    let runner = start(&rig, &api);
    until(|| (!held.lock().unwrap().is_empty()).then_some(()));
    forge.pins_at(&sha(44), &pins(false).replace(&new(), &old()));
    forge.main_at(&sha(44));
    answer_the_turn(&held);
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 3);
    runner.stop();
    still_failed(
        &rig,
        &api,
        &format!("main at {} no longer confirms the release's pins", sha(44)),
    );
}

#[test]
fn a_merge_that_rebuilds_the_branch_checks_the_pull_requests_merge_after_restart() {
    let rig = Rig::new();
    let (forge, opened, merge) = ready(&rig);
    opened
        .after()
        .deploy_runs(&[deploy_run(502, "merge", &sha(41), None)]);
    let (api, _) = serve_deploy(&rig, live(&merge));
    passes(&rig, &api, 3);
    assert_eq!(
        deploy_writes(&rig).last(),
        Some(&dispatch("merge", &sha(41)))
    );

    forge.pull(&sha(44), Some(&merge));
    forge.deploy_runs(&[deploy_run(502, "merge", &sha(41), Some("success"))]);
    let log = passes(&rig, &api, 4);
    has(
        &log,
        &format!("deployed v0.123.0 (chart 1.4.1, {}) at {merge}", new()),
    );
    assert_eq!(checks(&api), 1);
}

#[test]
fn an_older_merge_at_the_dispatched_head_cannot_count_for_an_unmerged_pull() {
    for state in ["open", "closed"] {
        let rig = Rig::new();
        let (_, opened, merge) = ready(&rig);
        opened.after().answer(
            &format!("repos/{DEPLOY}/pulls?head=example-org:{BRANCH}&state=all&per_page=10"),
            json!([
                {"number": 7, "state": state, "merged_at": null,
                 "merge_commit_sha": sha(43), "head": {"sha": sha(41)}},
                {"number": 6, "state": "closed", "merged_at": rfc3339(unix_now()),
                 "merge_commit_sha": merge, "head": {"sha": sha(41)}}
            ]),
        );
        let (api, _) = serve_deploy(&rig, live(&merge));
        let log = passes(&rig, &api, 4);
        has(
            &log,
            &format!("the merge run succeeded and no pull request from {BRANCH} is merged"),
        );
        assert_eq!(checks(&api), 0);
    }
}

#[test]
fn a_finished_open_and_a_running_merge_for_the_branch_follow_the_merge() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    // The open at main's head succeeded and the merge of its pull request is running.
    forge.deploy_runs(&[
        deploy_run(502, "merge", &sha(41), None),
        deploy_run(501, "open", &sha(40), Some("success")),
    ]);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 3);
    has(
        &log,
        &format!("deploy run 502 for {BRANCH} is queued or running; waiting for it"),
    );
    // The merge completes before the next pass.
    advance(&forge);
    advance(&forge);
    let log = passes(&rig, &api, 4);
    assert_eq!(deploy_writes(&rig), Vec::<String>::new());
    assert_eq!(checks(&api), 1);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
}

#[test]
fn a_failing_render_check_stops_before_the_merge_and_says_so() {
    let rig = Rig::new();
    let (_, opened, _) = ready(&rig);
    opened.render(&sha(41), "failure");
    let (api, _) = serve_deploy(&rig, live(&sha(42)));
    let log = passes(&rig, &api, 3);
    let line = format!(
        "{REPO}: the deploy of v0.123.0 failed: the render check on {} ended failure",
        sha(41)
    );
    has(&log, &line);
    assert_eq!(deploy_writes(&rig), vec![dispatch("open", &sha(40))]);
    assert!(told(&api).iter().any(|t| t.starts_with(&line)));
    let stuck = stuck::told_stuck(&rig);
    let [entry] = stuck.as_slice() else {
        panic!("{stuck:?}");
    };
    assert!(
        entry["what"].as_str().unwrap().starts_with(&line),
        "{entry}"
    );
    let named = ["release", "part", "state", "version"].map(|key| entry[key].as_str().unwrap());
    assert_eq!(named, ["dekopon", "deploy", "failed", "0.123.0"]);
    stuck::watched_once(&rig, "part=deploy");
}

#[test]
fn a_render_check_still_running_after_thirty_minutes_fails_the_deploy_once() {
    let rig = Rig::new();
    let (_, opened, merge) = ready(&rig);
    let head = sha(41);
    opened.render_run(&head, "in_progress", None);
    let (api, _) = serve_deploy(&rig, live(&merge));
    tell_failures(&rig);
    passes(&rig, &api, 2);

    backdate(&rig, "since", 29 * 60);
    let log = passes(&rig, &api, 1);
    has(&log, &format!("waiting for the render check on {head}"));
    assert!(told(&api).is_empty());

    backdate(&rig, "since", 2 * 60);
    let log = passes(&rig, &api, 1);
    let failure = format!(
        "{REPO}: the deploy of v0.123.0 failed: the render check on {head} \
         did not finish in 30 minutes"
    );
    has(&log, &failure);
    passes(&rig, &api, 1);
    assert_eq!(told(&api), [failure]);
    assert_eq!(deploy_writes(&rig), [dispatch("open", &sha(40))]);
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

#[test]
fn an_operation_stuck_on_the_old_chart_is_terminated_once_then_deployed() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    // Retrying on chart 1.4.0, its config check failing, while the spec names 1.4.1.
    argo.app = app("OutOfSync", &merge, "Degraded", "Running", "1.4.0");
    argo.terminated = Some(deployed(&merge));
    let (api, _) = serve_deploy(&rig, argo);
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "waiting at step 2 (the deployed app): example is OutOfSync",
    );
    assert_eq!(
        argo_calls(&api, "DELETE", "/api/v1/applications/example/operation"),
        0
    );
    backdate(&rig, "stuck", 121);
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "terminated the operation of example stuck on chart 1.4.0",
    );
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(
        argo_calls(&api, "DELETE", "/api/v1/applications/example/operation"),
        1
    );
    assert_eq!(checks(&api), 1);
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
    let (_, opened, merge) = ready(&rig);
    Forge(opened.0.join("after")).probe(&merge, "failure");
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "the deploy of v0.123.0 failed at step 4 (the probe): the probe run 610 ended failure",
    );
    assert_eq!(checks(&api), 0);
}

/// The live check through step 4 and the turn as the transport answers it: the deploy's line.
fn turn(answer: Turn, secret: &str) -> (String, StandIn) {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, live(&merge));
    *scene.turn.lock().unwrap() = answer;
    fs::write(rig.path("check-secret"), secret).unwrap();
    let log = passes(&rig, &api, 5);
    let line = deploy_lines(&log)
        .into_iter()
        .find(|l| l.contains(": deployed v0.123.0") || l.contains("the deploy of v0.123.0"))
        .unwrap_or_else(|| panic!("no outcome in:\n{log}"))
        .to_owned();
    assert_eq!(checks(&api), 1, "{log}");
    (line, api)
}

#[test]
fn a_turn_that_answered_passes_step_5() {
    let (line, _) = turn(Turn::Answered, "s3cret\n");
    assert!(line.contains("deployed v0.123.0"), "{line}");
}

#[test]
fn a_failed_turn_fails_step_5_naming_its_outcome_and_error_type() {
    let (line, api) = turn(Turn::Failed, "s3cret\n");
    assert!(
        line.ends_with(
            "failed at step 5 (one real turn): HTTP 502, outcome failed, errorType model"
        ),
        "{line}"
    );
    // The owner is told once the rollback the failure starts ends, not before.
    assert!(!told(&api).iter().any(|t| t.contains("errorType model")));
}

#[test]
fn a_busy_gateway_fails_step_5_as_busy() {
    let (line, _) = turn(Turn::Busy, "s3cret");
    assert!(
        line.ends_with("failed at step 5 (one real turn): busy (HTTP 503)"),
        "{line}"
    );
}

#[test]
fn a_wrong_secret_is_refused_and_fails_step_5() {
    let (line, _) = turn(Turn::Answered, "not-the-secret\n");
    assert!(
        line.ends_with("failed at step 5 (one real turn): refused (HTTP 401)"),
        "{line}"
    );
}

#[test]
fn a_transport_that_never_answers_fails_step_5_as_no_answer() {
    let (line, _) = turn(Turn::Never, "s3cret");
    assert!(
        line.contains("failed at step 5 (one real turn): no answer: "),
        "{line}"
    );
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
    has(
        &log,
        &format!(
            "{REPO}: the deploy of v0.123.0 failed: the release v0.123.0 names no digest for \
             {IMAGE} under Container images"
        ),
    );
    assert_eq!(deploy_writes(&rig), Vec::<String>::new());
}

#[test]
fn a_refused_dispatch_fails_the_deploy_once() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    fs::write(
        forge.0.join("write-error"),
        "could not create workflow dispatch event: HTTP 422: Unexpected inputs provided",
    )
    .unwrap();
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 3);
    has(
        &log,
        "the deploy of v0.123.0 failed: the forge refused the open dispatch: ",
    );
    assert_eq!(deploy_writes(&rig), vec![dispatch("open", &sha(40))]);
}

#[test]
fn a_dispatch_with_no_clear_answer_is_waited_for_then_fails_unseen() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    fs::write(forge.0.join("write-error"), "HTTP 502: Bad Gateway").unwrap();
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 3);
    has(&log, "the open dispatch got no clear answer");
    has(&log, "made the open dispatch at");
    assert_eq!(deploy_writes(&rig), vec![dispatch("open", &sha(40))]);
    backdate(&rig, "at", 31 * 60);
    let log = passes(&rig, &api, 2);
    has(
        &log,
        &format!(
            "the deploy of v0.123.0 failed: the open dispatch at {} showed no run in 30 minutes",
            sha(40)
        ),
    );
    assert_eq!(deploy_writes(&rig).len(), 1);
}

#[test]
fn an_answered_turn_with_an_error_type_beside_it_fails_step_5() {
    let (line, _) = turn(Turn::AnsweredWithError, "s3cret");
    assert!(
        line.ends_with(
            "failed at step 5 (one real turn): HTTP 200, outcome answered, errorType model"
        ),
        "{line}"
    );
}

#[test]
fn a_redirected_turn_is_not_followed_and_fails_step_5() {
    let elsewhere = StandIn::start(|_, _| (200, r#"{"outcome":"answered"}"#));
    let (line, _) = turn(
        Turn::Moved(format!("{}/webhooks/check", elsewhere.url)),
        "s3cret",
    );
    assert!(
        line.ends_with("failed at step 5 (one real turn): HTTP 307"),
        "{line}"
    );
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
fn an_unreadable_resource_tree_fails_at_step_3_once_the_30_minutes_pass() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let mut argo = live(&merge);
    argo.tree = Value::Null;
    let (api, _) = serve_deploy(&rig, argo);
    let log = passes(&rig, &api, 4);
    let cause = "Argo CD: /api/v1/applications/example/resource-tree answered HTTP 500";
    has(&log, &format!("waiting at step 3 (the pods): {cause}"));
    ends_in(&rig, 0);
    let log = passes(&rig, &api, 2);
    let line = format!("{REPO}: the deploy of v0.123.0 failed at step 3 (the pods): {cause}");
    has(&log, &line);
    has(&log, &format!("dispatched open of {BACK} at {merge}"));
    assert_eq!(checks(&api), 0);
}

#[test]
fn a_merge_an_hour_old_when_the_loop_first_sees_it_is_deployed() {
    let rig = Rig::new();
    let (_, opened, merge) = ready(&rig);
    Forge(opened.0.join("after")).pull_merged(&sha(41), Some(&merge), unix_now() - 60 * 60);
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
    let seen = requests(&api, DEMAND).len();
    calls(&api, DEMAND, seen + 3);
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
    let (_, opened, merge) = ready(&rig);
    // The merge run is still going.
    Forge(opened.0.join("after")).deploy_runs(&[deploy_run(502, "merge", &sha(41), None)]);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, _) = serve_deploy(&rig, argo);
    let runner = rig.run(&api, "1");
    until(|| (deploy_writes(&rig).len() == 2).then_some(()));
    let seen = requests(&api, DEMAND).len();
    calls(&api, DEMAND, seen + 7);
    // It merges as the hold begins, after the loop watched it for 6 seconds and more.
    hold(&rig, 6, || {
        let forge = Forge(rig.path("home/gh"));
        forge.pull(&sha(41), Some(&merge));
        forge.deploy_runs(&[deploy_run(502, "merge", &sha(41), Some("success"))]);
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
    let (_, opened, merge) = ready(&rig);
    let merged = Forge(opened.0.join("after"));
    // The pull request merged, and its run is still going.
    merged.deploy_runs(&[deploy_run(502, "merge", &sha(41), None)]);
    let mut argo = live(&merge);
    argo.tree = tree(&old(), &old());
    let (api, _) = serve_deploy(&rig, argo);
    let runner = rig.run(&api, "1");
    let forge = Forge(rig.path("home/gh"));
    until(|| (deploy_writes(&rig).len() == 2).then_some(()));
    let seen = requests(&api, DEMAND).len();
    calls(&api, DEMAND, seen + 5);
    forge.deploy_runs(&[deploy_run(502, "merge", &sha(41), Some("success"))]);
    let seen = requests(&api, DEMAND).len();
    calls(&api, DEMAND, seen + 3);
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

const AGAIN: &str = "the loop stopped while the turn was open; asking it once more";

#[test]
fn a_turn_cut_off_by_a_restart_is_asked_again_and_deploys() {
    let rig = Rig::new();
    let (api, _, settings, _) = cut_off(&rig);
    rig.settings(&settings);
    let log = passes(&rig, &api, 3);
    has(&log, AGAIN);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(checks(&api), 1);
}

#[test]
fn a_turn_cut_off_twice_fails_step_5() {
    let rig = Rig::new();
    let (api, _, _, kept) = cut_off(&rig);
    let log = passes(&rig, &api, 3);
    has(&log, AGAIN);
    has(&log, "waiting for the check's answer");
    let log = passes(&rig, &api, 2);
    has(
        &log,
        "the deploy of v0.123.0 failed at step 5 (one real turn): no answer: the loop stopped \
         again while the turn was open",
    );
    assert!(!log.contains(AGAIN), "{log}");
    assert_eq!(kept.lock().unwrap().len(), 2);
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
    kept.lock().unwrap().clear();
    let seen = requests(&api, DEMAND).len();
    calls(&api, DEMAND, seen + 4);
    fs::remove_dir(&part).unwrap();
    until(|| (deploy_writes(&rig).len() == 3).then_some(()));
    let log = text(&runner.stop()).1;
    assert!(!log.contains(AGAIN), "{log}");
    has(&log, "failed at step 5 (one real turn): no answer: ");
    assert_eq!(kept.lock().unwrap().len(), 0);
}

#[test]
fn a_gateway_still_busy_with_the_turn_cut_off_is_waited_for() {
    let rig = Rig::new();
    let (api, scene, settings, _) = cut_off(&rig);
    rig.settings(&settings);
    *scene.turn.lock().unwrap() = Turn::Busy;
    let runner = start(&rig, &api);
    until(|| (checks(&api) >= 2).then_some(()));
    *scene.turn.lock().unwrap() = Turn::Answered;
    until(|| {
        told(&api)
            .iter()
            .any(|line| line.contains("deployed v0.123.0"))
            .then_some(())
    });
    let log = text(&runner.stop()).1;
    has(
        &log,
        "waiting at step 5 (one real turn): busy (HTTP 503) after the loop stopped",
    );
}

#[test]
fn a_gateway_busy_until_the_minutes_run_out_fails_step_5() {
    let rig = Rig::new();
    let (api, scene, settings, _) = cut_off(&rig);
    rig.settings(&settings);
    *scene.turn.lock().unwrap() = Turn::Busy;
    ends_in(&rig, 6);
    let runner = rig.run(&api, "1");
    until(|| (deploy_writes(&rig).len() == 3).then_some(()));
    let log = text(&runner.stop()).1;
    has(&log, "waiting at step 5 (one real turn): busy (HTTP 503)");
    has(
        &log,
        "the deploy of v0.123.0 failed at step 5 (one real turn): ",
    );
    assert!(!log.contains("deployed v0.123.0"), "{log}");
}

#[test]
fn the_turn_is_held_no_longer_than_the_minutes_left() {
    let rig = Rig::new();
    let (api, scene, _) = waiting_at_the_pods(&rig);
    let _held = api.hold(1, |req| req.path == "/webhooks/check");
    // Ten seconds are left when the pods come right.
    ends_in(&rig, 10);
    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    let runner = rig.run(&api, "1");
    calls(&api, "/webhooks/check", 1);
    let sent = Instant::now();
    assert!(turn_open(&rig));
    let left = Duration::from_secs(LIVE_SECONDS) - spent(&rig);
    until(|| (!turn_open(&rig)).then_some(()));
    let elapsed = sent.elapsed();
    let log = text(&runner.stop()).1;
    assert_eq!(checks(&api), 1);
    has(&log, "sent the check's turn; waiting for its answer");
    has(
        &log,
        &format!(
            "the deploy of v0.123.0 failed at step 5 (one real turn): no answer: none within {left:?}"
        ),
    );
    // We see the request just after it was sent and the timeout on a later pass.
    assert!(
        elapsed + Duration::from_millis(500) >= left && elapsed <= left + Duration::from_secs(5),
        "turn ended after {elapsed:?} with {left:?} left"
    );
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

/// After the next write, the rollback's open run and its pull request 8 at `sha(45)`, its render
/// check passing; after the one after it, its merge run and the pull request merged as `sha(46)`
/// on `main`, its probe passing. Returns the rollback's merge commit.
fn rollback(rig: &Rig, merge: &str) -> String {
    stage_rollback(&Forge(rig.path("home/gh")), merge)
}

fn opened_rollback(forge: &Forge, merge: &str) -> Forge {
    let opened = forge.after();
    opened.deploy_runs(&[deploy_run_on(BACK, 511, "open", merge, Some("success"))]);
    opened.pull_on(BACK, 8, &sha(45), None, unix_now());
    opened.render(&sha(45), "success");
    opened
}

fn stage_rollback(forge: &Forge, merge: &str) -> String {
    let (head, back) = (sha(45), sha(46));
    let merged = opened_rollback(forge, merge).after();
    merged.deploy_runs(&[
        deploy_run_on(BACK, 512, "merge", &head, Some("success")),
        deploy_run_on(BACK, 511, "open", merge, Some("success")),
    ]);
    merged.pull_on(BACK, 8, &head, Some(&back), unix_now());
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
    // The rollback's merge run rebuilds pull request 8 after dispatch.
    Forge(rig.path("home/gh"))
        .after()
        .after()
        .pull_on(BACK, 8, &sha(47), Some(&back), unix_now());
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
        vec![
            dispatch("open", &sha(40)),
            dispatch("merge", &sha(41)),
            dispatch_back("open", &merge),
            dispatch_back("merge", &sha(45)),
        ]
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
    assert_eq!(deploy_writes(&rig).len(), 4, "{log}");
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
fn a_failed_rollback_merge_checks_the_new_release_on_main() {
    let rig = Rig::new();
    let (api, scene, merge) = failing_step_3(&rig);
    let forge = Forge(rig.path("home/gh"));
    let failed = opened_rollback(&forge, &merge).after();
    let main = sha(48);
    let image = digest(0xee);
    failed.deploy_runs(&[deploy_run_on(BACK, 512, "merge", &sha(45), Some("failure"))]);
    failed.main_at(&main);
    failed.pins_at(
        &main,
        &format!("appVersion: 0.124.0\nchartVersion: 1.4.2\nimage: {image}\n"),
    );
    failed.probe(&main, "success");
    // Keep the result of the merge dispatch out of sight until the restart.
    fs::write(failed.file(&deploy_runs_path(), "error"), "HTTP 503").unwrap();
    passes(&rig, &api, 3);
    assert_eq!(
        deploy_writes(&rig).last(),
        Some(&dispatch_back("merge", &sha(45)))
    );
    fs::remove_file(forge.file(&deploy_runs_path(), "error")).unwrap();
    *scene.argo.lock().unwrap() = Argo {
        app: app_on("1.4.2", "Synced", &main, "Healthy", "Succeeded", "1.4.2"),
        tree: tree(&image, &image),
        ..live(&main)
    };
    let log = passes(&rig, &api, 5);
    assert_eq!(checks(&api), 1, "{log}");
    next_released(&rig);
    has(&passes(&rig, &api, 2), &holds_the_next());
    assert_eq!(checks(&api), 1);
    let told = deploy_told(&api);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].ends_with(&format!(
            "main had already gone back to v0.124.0, at {main}: its live check passed. {UNTIL}"
        )),
        "{told:?}"
    );
    let kept = &journal(&rig, "deploy")["dekopon"];
    assert_eq!(kept["flight"], Value::Null);
    assert_eq!(kept["ended"][0]["tag"], "v0.123.0");
    assert_eq!(
        deploy_writes(&rig),
        [
            dispatch("open", &sha(40)),
            dispatch("merge", &sha(41)),
            dispatch_back("open", &merge),
            dispatch_back("merge", &sha(45)),
        ]
    );
}

#[test]
fn a_failed_rollback_merge_waits_for_main_then_reports_unchanged_pins_once() {
    let rig = Rig::new();
    let (api, _, merge) = failing_step_3(&rig);
    let forge = Forge(rig.path("home/gh"));
    let failed = opened_rollback(&forge, &merge).after();
    failed.deploy_runs(&[deploy_run_on(BACK, 512, "merge", &sha(45), Some("failure"))]);
    failed.main_at(&sha(48));
    failed.pins_at(&sha(48), &pins(false));
    let path = format!("repos/{DEPLOY}/git/ref/heads/main");
    fs::write(failed.file(&path, "error"), "HTTP 503").unwrap();
    has(&passes(&rig, &api, 5), "HTTP 503");
    assert!(deploy_told(&api).is_empty());
    assert_eq!(deploy_writes(&rig).len(), 4);

    fs::remove_file(forge.file(&path, "error")).unwrap();
    let log = passes(&rig, &api, 3);
    has(
        &log,
        "The rollback to v0.122.0 failed: the merge run 512 ended failure",
    );
    let told = deploy_told(&api);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].ends_with(&format!("v0.123.0 stays up and needs the owner. {UNTIL}")));
    assert_eq!(checks(&api), 0);
    assert_eq!(deploy_writes(&rig).len(), 4);
}

#[test]
fn a_failed_rollback_update_retries_the_pin_read_and_checks_main() {
    let rig = Rig::new();
    let (api, scene, merge) = failing_step_3(&rig);
    let forge = Forge(rig.path("home/gh"));
    let opened = opened_rollback(&forge, &merge);
    opened.main_at(&sha(47));
    opened.pins_at(&sha(47), &pins(false));
    opened.compare(&sha(47), &sha(45), "behind");
    let failed = opened.after();
    failed.deploy_runs(&[deploy_run_on(
        BACK,
        512,
        "update",
        &sha(45),
        Some("failure"),
    )]);
    let main = sha(48);
    failed.main_at(&main);
    failed.pins_at(&main, &pins(true));
    failed.probe(&main, "failure");
    let path = format!("repos/{DEPLOY}/contents/apps/example/pins.yaml?ref={main}");
    fs::write(failed.file(&path, "error"), "HTTP 503").unwrap();
    has(&passes(&rig, &api, 5), "HTTP 503");
    assert!(deploy_told(&api).is_empty());
    assert_eq!(
        deploy_writes(&rig).last(),
        Some(&dispatch_back("update", &sha(45)))
    );

    fs::remove_file(forge.file(&path, "error")).unwrap();
    *scene.argo.lock().unwrap() = put_back(&main);
    let log = passes(&rig, &api, 5);
    has(
        &log,
        &format!(
            "main had already gone back to v0.122.0, at {main}: its live check failed at step 4 \
             (the probe)"
        ),
    );
    assert_eq!(deploy_told(&api).len(), 1);
    assert_eq!(deploy_writes(&rig).len(), 4);
}

#[test]
fn a_failed_rollback_open_reports_unreadable_pins_on_main() {
    let rig = Rig::new();
    let (api, _, merge) = failing_step_3(&rig);
    let failed = Forge(rig.path("home/gh")).after();
    failed.deploy_runs(&[deploy_run_on(BACK, 511, "open", &merge, Some("failure"))]);
    let main = sha(48);
    failed.main_at(&main);
    failed.pins_at(&main, "replicas: 2\n");
    let log = passes(&rig, &api, 5);
    has(
        &log,
        &format!(
            "main at {main} no longer pins it, and what it pins does not read as a release: \
             nothing was checked, and the app needs the owner. {UNTIL}"
        ),
    );
    assert_eq!(deploy_told(&api).len(), 1);
    assert_eq!(checks(&api), 0);
    assert_eq!(deploy_writes(&rig).len(), 3);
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
        vec![
            dispatch("open", &sha(40)),
            dispatch("merge", &sha(41)),
            dispatch_back("open", &merge),
            dispatch_back("merge", &sha(45)),
        ]
    );
    assert_eq!(checks(&api), 0);
    assert_eq!(deploy_told(&api).len(), 1);
}

#[test]
fn a_probe_revert_already_on_main_is_checked_and_nothing_opened() {
    let rig = Rig::new();
    let (_, opened, merge) = ready(&rig);
    // The probe failed and reverted the pins on main as `sha(47)`, whose own probe passed.
    let merged = Forge(opened.0.join("after"));
    let reverted = sha(47);
    merged.probe(&merge, "failure");
    merged.main_at(&reverted);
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
            "main at {reverted} no longer pins the failed release; checking the release it pins, \
             v0.122.0"
        ),
    );
    *scene.argo.lock().unwrap() = put_back(&reverted);
    let log = passes(&rig, &api, 4);
    let line = format!(
        "{REPO}: the deploy of v0.123.0 failed at step 4 (the probe): the probe run 610 ended \
         failure; it merged as {merge}. main had already gone back to v0.122.0, at {reverted}: \
         its live check passed. {UNTIL}"
    );
    has(&log, &line);
    assert_eq!(deploy_told(&api), vec![line]);
    assert_eq!(
        deploy_writes(&rig),
        vec![dispatch("open", &sha(40)), dispatch("merge", &sha(41))]
    );
    assert_eq!(checks(&api), 1);
}

/// A deploy failing step 5, its turn failing, with an owner card folder and a plan token, and
/// the previous release declaring `was`.
fn across_a_schema_move(was: Option<&str>) -> (Rig, StandIn, String, PathBuf) {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    forge.schema("v0.122.0", was);
    forge.schema("v0.123.0", Some("4"));
    let (api, scene) = serve_deploy(&rig, live(&merge));
    *scene.turn.lock().unwrap() = Turn::Failed;
    let files = [
        ("cards/README", "cards\n"),
        ("demo/z.md", "z\n"),
        ("older/w.md", "w\n"),
    ];
    let ledger = repository(&rig.path("ledger"), &files);
    token(&rig.path("tokens"), "demo", "plan", None);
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
    assert_eq!(
        deploy_writes(&rig),
        vec![dispatch("open", &sha(40)), dispatch("merge", &sha(41))]
    );
    let created = requests(&api, &format!("/v1/epochs/demo/cards/{CARD}"));
    assert_eq!(created.len(), 1, "{log}");
    assert_eq!(created[0].json()["lane"], "disputes");
    let file = sh(
        &rig.path("ledger/origin.git"),
        &["show", &format!("main:cards/{CARD}.md")],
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
        "{REPO}: the deploy of v0.123.0 failed at step 5 (one real turn): HTTP 502, outcome \
         failed, errorType model; it merged as {merge}. No rollback: {moved}, and a release \
         refuses a newer store at start. v0.123.0 stays up; owner card {CARD}. {UNTIL}"
    );
    has(&log, &line);
    assert_eq!(deploy_told(&api), vec![line]);
    // Nothing more on later passes.
    passes(&rig, &api, 2);
    assert_eq!(deploy_writes(&rig).len(), 2);
    assert_eq!(
        requests(&api, &format!("/v1/epochs/demo/cards/{CARD}")).len(),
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
    let line = has(
        &log,
        "The rollback to v0.122.0 failed: the forge refused the open dispatch",
    );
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
        vec![
            dispatch("open", &sha(40)),
            dispatch("merge", &sha(41)),
            dispatch_back("open", &merge),
        ]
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
        assert_eq!(deploy_writes(&rig).len(), 4, "{log}");
        assert_eq!(stuck::status(&rig)["releases"], failed);
    }
    assert_eq!(deploy_told(&api).len(), 1);

    // The settings are read on each pass: the loop that held it deploys it.
    let runner = start(&rig, &api);
    go_past(&rig, "0.123.0");
    until(|| (deploy_writes(&rig).len() == 5).then_some(()));
    let log = text(&runner.stop()).1;
    has(
        &log,
        &format!("dispatched open of pins/example-0.124.0 at {back}"),
    );
}

#[test]
fn a_deploy_that_failed_before_its_merge_holds_no_later_release_back() {
    // As cm keeps it, and as one before `merged` did.
    for older in [false, true] {
        let rig = Rig::new();
        let (_, opened, _) = ready(&rig);
        opened.render(&sha(41), "failure");
        let (api, _) = serve_deploy(&rig, live(&sha(42)));
        passes(&rig, &api, 3);
        let mut kept = journal(&rig, "deploy");
        let failed = kept["dekopon"]["ended"][0]["failed"]
            .as_object_mut()
            .unwrap();
        assert!(!failed["line"].as_str().unwrap().contains("past = "));
        assert_eq!(failed.remove("merged"), Some(json!(false)));
        if older {
            write_journal(&rig, "deploy", &json!({"releases": kept}));
        }
        next_released(&rig);
        let log = passes(&rig, &api, 1);
        has(&log, "dispatched open of pins/example-0.124.0 at ");
    }
}

/// Tells the webhook of failures only.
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
    *scene.turn.lock().unwrap() = Turn::Failed;
    let log = passes(&rig, &api, 6);
    let line = format!(
        "{REPO}: the deploy of v0.123.0 failed at step 5 (one real turn): HTTP 502, outcome \
         failed, errorType model; it merged as {merge}. No rollback: v0.122.0 declares store \
         schema \"3\" and v0.123.0 declares \"4\", and a release refuses a newer store at start. \
         v0.123.0 stays up; owner card {CARD}. {UNTIL}"
    );
    has(&log, &line);
    has(
        &log,
        &format!("the owner card {CARD} was not filed, trying again next pass"),
    );
    assert_eq!(deploy_told(&api), vec![line]);
    let card = format!("/v1/epochs/demo/cards/{CARD}");
    assert_eq!(requests(&api, &card).len(), 0);
    // The next release, v0.124.0, waits for the settings to go past v0.123.0, and not for the card.
    next_released(&rig);
    let log = passes(&rig, &api, 1);
    has(&log, &holds_the_next());
    assert_eq!(deploy_writes(&rig).len(), 2);
    go_past(&rig, "0.123.0");
    let log = passes(&rig, &api, 1);
    has(
        &log,
        &format!("dispatched open of pins/example-0.124.0 at {merge}"),
    );
    let opened = deploy_writes(&rig);
    assert_eq!(opened.len(), 3, "{opened:?}");
    assert!(opened[2].contains("-f rollback=false"), "{}", opened[2]);
    // The text waits as cm 0.25.0 also kept it, with no name.
    let waiting = &journal(&rig, "deploy")["dekopon"]["cards"][0]["text"];
    assert!(!waiting.as_str().unwrap().contains("name = "), "{waiting}");
    // Once the folder and the token are there, the card is filed, once.
    let ledger = repository(&rig.path("ledger"), &[("cards/README", "cards\n")]);
    token(&rig.path("tokens"), "demo", "plan", None);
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
    names_itself(filed[0].json()["file"]["text"].as_str().unwrap(), CARD);
    assert_eq!(deploy_told(&api).len(), 1);
}

#[test]
fn main_moving_off_the_failed_release_while_the_rollback_is_open_is_checked_not_updated() {
    let rig = Rig::new();
    let (api, scene, merge) = failing_step_3(&rig);
    // The rollback's pull request opens; before it merges, a person puts v0.122.0 back on main.
    let reverted = sha(48);
    let opened = opened_rollback(&Forge(rig.path("home/gh")), &merge);
    opened.main_at(&reverted);
    opened.pins_at(&reverted, &pins(true));
    opened.probe(&reverted, "success");
    let log = passes(&rig, &api, 3);
    has(
        &log,
        "main moved off v0.123.0 while the rollback pull request 8 was open; leaving it as it is",
    );
    has(
        &log,
        &format!("main at {reverted} no longer pins the failed release"),
    );
    *scene.argo.lock().unwrap() = put_back(&reverted);
    let log = passes(&rig, &api, 4);
    let line = has(
        &log,
        &format!("main had already gone back to v0.122.0, at {reverted}: its live check passed."),
    )
    .to_owned();
    assert_eq!(deploy_told(&api).len(), 1, "{line}");
    assert_eq!(
        deploy_writes(&rig),
        vec![
            dispatch("open", &sha(40)),
            dispatch("merge", &sha(41)),
            dispatch_back("open", &merge),
        ]
    );
    assert_eq!(checks(&api), 1);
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
    let (forge, opened, merge) = ready(&rig);
    opened.after().probe(&merge, "failure");
    let back = rollback_after(&rig, &merge);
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
    assert_eq!(writes.len(), 4);
    for write in &writes[2..] {
        assert!(write.contains(&format!(r#"-f lines=["provider: v0.122.0@{}"]"#, old())));
        assert!(write.ends_with("-f rollback=true"));
    }
}

#[test]
fn two_providers_in_one_file_merge_in_turn_and_keep_both_lines() {
    let rig = Rig::new();
    let (forge, opened, first) = ready(&rig);
    let (second, later) = (sha(47), sha(48));
    let (api, _) = serve_deploy(&rig, no_chart(&later, &old()));
    provider(&rig, &forge, &first, "");
    // Both repositories release on the same pass, each with its own image.
    for entry in fs::read_dir(&forge.0).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if name.contains("example-app") {
            fs::copy(
                entry.path(),
                forge.0.join(name.replace("example-app", "other")),
            )
            .unwrap();
        }
    }
    let other = digest(0xab);
    forge.answer(
        &format!("repos/{OTHER}/releases/tags/v0.123.0"),
        json!({"body":format!("## Container images\n- `ghcr.io/{OTHER}:v0.123.0@{other}`\n")}),
    );
    let settings = another_deploy(&rig);
    let (one, two) = settings.split_once("[release.other]").unwrap();
    let two = two
        .replace("pins/example-", "pins/other-")
        .replace("provider:", "other:")
        .replace(&format!("ghcr.io/{REPO}"), &format!("ghcr.io/{OTHER}"));
    rig.settings(&format!("{one}[release.other]{two}"));

    // Both pulls render green on the same main. The first merge is not even listed yet.
    let branch = "pins/other-0.123.0";
    let (head, updated) = (sha(43), sha(44));
    fs::rename(opened.0.join("after"), rig.path("merged")).unwrap();
    let both = opened.after();
    both.deploy_runs(&[
        deploy_run(501, "open", &sha(40), Some("success")),
        deploy_run_on(branch, 503, "open", &sha(40), Some("success")),
    ]);
    both.pull_on(branch, 8, &head, None, unix_now());
    both.render(&head, "success");
    passes(&rig, &api, 3);
    has(
        &passes(&rig, &api, 1),
        "waiting for dekopon to merge its change to the same pin file",
    );
    assert_eq!(deploy_writes(&rig).len(), 3);

    fs::rename(rig.path("merged"), forge.0.join("after")).unwrap();
    advance(&forge);
    forge.compare(&first, &head, "diverged");
    let done = |id, action, at| deploy_run_on(branch, id, action, at, Some("success"));
    let update = forge.after();
    update.deploy_runs(&[done(504, "update", &head)]);
    update.pull_on(branch, 8, &updated, None, unix_now());
    update.render(&updated, "success");
    let merged = update.after();
    merged.deploy_runs(&[done(505, "merge", &updated)]);
    merged.pull_on(branch, 8, &updated, Some(&second), unix_now());
    merged.main_at(&later);
    merged.parent_of(&later, &second);
    merged.parent_of(&second, &first);
    let pin = format!("provider: v0.123.0@{}", new());
    let other_pin = format!("other: v0.123.0@{other}");
    merged.pins_at(&later, &format!("{pin}\n{other_pin}\n"));
    let log = passes(&rig, &api, 5);
    for repo in [REPO, OTHER] {
        has(&log, &format!("{repo}: deployed v0.123.0"));
    }
    let write = |action: &str, branch: &str, line: &str, at: &str| {
        format!(
            "workflow run deploy.yml -R {DEPLOY} --ref main -f action={action} \
             -f file=apps/example/pins.yaml -f branch={branch} -f lines=[\"{line}\"] \
             -f expected_head={at} -f rollback=false"
        )
    };
    assert_eq!(
        deploy_writes(&rig),
        [
            write("open", BRANCH, &pin, &sha(40)),
            write("open", branch, &other_pin, &sha(40)),
            write("merge", BRANCH, &pin, &sha(41)),
            write("update", branch, &other_pin, &head),
            write("merge", branch, &other_pin, &updated),
        ]
    );
}

#[test]
fn chartless_deploy_checks_and_rolls_back_without_a_schema_read() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, scene) = serve_deploy(&rig, no_chart(&merge, &new()));
    without_a_chart(&rig, &forge, &merge);
    forge.schema("v0.123.0", Some("4"));
    let back = stage_rollback(&forge.after().after(), &merge);
    *scene.turn.lock().unwrap() = Turn::Failed;
    let log = passes(&rig, &api, 6);
    assert_eq!(checks(&api), 1, "{log}");
    *scene.turn.lock().unwrap() = Turn::Answered;
    *scene.argo.lock().unwrap() = no_chart(&back, &old());
    let log = passes(&rig, &api, 5);
    has(
        &log,
        &format!("Rolled back to v0.122.0, merged as {back}: its live check passed"),
    );
    assert_eq!(checks(&api), 2);
    let expected = [
        dispatch("open", &sha(40)),
        dispatch("merge", &sha(41)),
        dispatch_back("open", &merge),
        dispatch_back("merge", &sha(45)),
    ]
    .map(|line| {
        line.replace("\"chartVersion: 1.4.1\",", "")
            .replace("\"chartVersion: 1.4.0\",", "")
    });
    assert_eq!(deploy_writes(&rig), expected);
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert!(
        !calls.contains("chart") && !calls.contains(SCHEMA),
        "{calls}"
    );
}

/// Another release beside the first, deployed to the same app: both ship the one image.
fn another_deploy(rig: &Rig) -> String {
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let (_, table) = text.split_once("[release.dekopon]").unwrap();
    format!(
        "{text}\n[release.other]{}",
        table
            .replace("release.dekopon.deploy", "release.other.deploy")
            .replace(REPO, OTHER)
            .replace(
                &format!("image = \"ghcr.io/{OTHER}:"),
                &format!("image = \"ghcr.io/{REPO}:")
            )
    )
}

fn write_journal(rig: &Rig, file: &str, value: &Value) {
    fs::write(
        rig.path(&format!("state/cm/demo/{file}.json")),
        value.to_string(),
    )
    .unwrap();
}

#[test]
fn identical_tags_have_separate_live_checks_and_ended_deploys() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    // Hold at the pods until both deploys are ready to send their turns.
    let mut stale = live(&merge);
    stale.tree = tree(&old(), &old());
    let (api, scene) = serve_deploy(&rig, stale);
    passes(&rig, &api, 3);
    *scene.argo.lock().unwrap() = live(&merge);
    let mut releases = journal(&rig, "release");
    releases["other"] = releases["dekopon"].clone();
    releases["other"]["repository"] = json!(OTHER);
    write_journal(&rig, "release", &json!({"releases": releases}));
    let mut deploys = journal(&rig, "deploy");
    deploys["other"] = deploys["dekopon"].clone();
    write_journal(&rig, "deploy", &json!({"releases": deploys}));
    let settings = another_deploy(&rig);
    rig.settings(&settings);
    let log = passes(&rig, &api, 3);
    for repo in [REPO, OTHER] {
        has(&log, &format!("{repo}: deployed v0.123.0"));
    }
    assert_eq!(checks(&api), 2);
    let mut deploys = journal(&rig, "deploy");
    for name in ["dekopon", "other"] {
        assert_eq!(deploys[name]["ended"][0]["tag"], "v0.123.0");
    }

    // Only the first release has deployed this tag in this restart.
    deploys.as_object_mut().unwrap().remove("other");
    write_journal(&rig, "deploy", &json!({"releases": deploys}));
    forge.answer(
        &format!("repos/{OTHER}/releases/tags/v0.123.0"),
        json!({"body":format!("## Container images\n- `{}@{}`\n", IMAGE, new())}),
    );
    rig.settings(&settings.replace("pins/example-", "pins/another-"));
    let log = passes(&rig, &api, 1);
    has(&log, "dispatched open of pins/another-0.123.0");
    let state = journal(&rig, "deploy");
    assert_eq!(state["dekopon"], deploys["dekopon"]);
    assert_eq!(state["other"]["flight"]["core"], "v0.123.0");
}

#[test]
fn same_tag_schema_moves_file_separate_owner_cards() {
    let (rig, api, merge, _) = across_a_schema_move(Some("3"));
    let forge = Forge(rig.path("home/gh"));
    // Let both deploys see the same failed probe on the next pass.
    forge
        .after()
        .after()
        .answer(&probe_runs(&merge), json!({"workflow_runs":[]}));
    passes(&rig, &api, 3);
    forge.probe(&merge, "failure");
    let mut deploys = journal(&rig, "deploy");
    deploys["other"] = deploys["dekopon"].clone();
    write_journal(&rig, "deploy", &json!({"releases":deploys}));
    forge.contents(OTHER, SCHEMA, "v0.122.0", "3");
    forge.contents(OTHER, SCHEMA, "v0.123.0", "4");
    rig.settings(&another_deploy(&rig));
    let log = passes(&rig, &api, 3);
    for name in ["dekopon", "other"] {
        let id = CARD.replace("dekopon", name);
        let file = sh(
            &rig.path("ledger/origin.git"),
            &["show", &format!("main:cards/{id}.md")],
        );
        names_itself(&file, &id);
        assert!(file.contains("step 4 (the probe)"), "{file}");
        assert_eq!(
            requests(&api, &format!("/v1/epochs/demo/cards/{id}")).len(),
            1,
            "{log}"
        );
    }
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
        let (forge, opened, merge) = ready(&rig);
        let mut argo = live(&merge);
        if !http && !probe {
            argo.tree = tree(&old(), &old());
        }
        if probe && !http {
            let merged = Forge(opened.0.join("after"));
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
    has(&log, &format!("dispatched open of {BACK} at {merge}"));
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
    stage_rollback(&Forge(rig.path("home/gh")).after().after(), merge)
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
    has(&log, &format!("dispatched open of {BACK} at {merge}"));
}

#[test]
fn every_unmet_check_is_named_with_its_reason() {
    let rig = Rig::new();
    let (forge, opened, merge) = ready(&rig);
    let merged = Forge(opened.0.join("after"));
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
    json!({"openapi": "3.1.0", "paths": paths}).to_string()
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
    assert_eq!(deploy_writes(&rig)[0], dispatch("open", &sha(40)));
    assert_eq!(hold_stands(&rig)[0], "true");
    // A client that can no longer read it holds nothing once the deploy is open.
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
    after.answer(&path, recent);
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
    assert_eq!(&writes(&rig)[before..], [dispatch("open", &sha(40))]);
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
    let silent = rig.path("home/gh/silent");
    fs::write(&silent, "").unwrap();
    holds(&format!("reading {at}: "));
    fs::remove_file(&silent).unwrap();
    client_released(&rig, &forge, "0.4.0", &["/v1/old"]);
    passes(&rig, &api, 1);
    assert_eq!(deploy_writes(&rig)[0], dispatch("open", &sha(40)));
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
    has(&log, &format!("dispatched open of {BACK} at {merge}"));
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
