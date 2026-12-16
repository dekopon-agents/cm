//! The deploy of a ready release: the same `gh` as the release's, answering for the deploy
//! repository too, with Argo CD and the gateway's check transport on the stand-in. The check
//! transport checks the signature, headers and body as the gateway does.

use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use super::*;

const DEPLOY: &str = "example-org/example-deploy";
const BRANCH: &str = "pins/example-0.123.0";
const IMAGE: &str = "ghcr.io/example-org/example-app:v0.123.0";
const SECRET: &str = "s3cret";
const TEXT: &str = "deploy check: answer with one word";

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
#[derive(Clone, Copy)]
enum Turn {
    Answered,
    Failed,
    Busy,
    Never,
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
    tree: Value,
}

struct Scene {
    argo: Arc<Mutex<Argo>>,
    turn: Arc<Mutex<Turn>>,
}

fn parent(revision: &str) -> Value {
    json!({"metadata": {"name": "homelab"},
        "spec": {"source": {"repoURL": "https://git.example.net/deploy.git", "path": "apps",
            "targetRevision": "main"}},
        "status": {"sync": {"status": "Synced", "revision": revision},
            "health": {"status": "Healthy"}}})
}

/// The deployed app: the spec names chart 1.4.1, the operation `op_chart`.
fn app(sync: &str, revision: &str, health: &str, phase: &str, op_chart: &str) -> Value {
    let sources = |chart: &str| {
        json!([
            {"repoURL": "https://charts.example.net", "chart": "example-app",
                "targetRevision": chart, "helm": {"valueFiles": ["$values/example.yaml"]}},
            {"repoURL": "https://git.example.net/deploy.git", "targetRevision": "main",
                "ref": "values"}
        ])
    };
    json!({"metadata": {"name": "example"},
        "spec": {"sources": sources("1.4.1")},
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

/// Argo with everything deployed at `merge`.
fn live(merge: &str) -> Argo {
    Argo {
        parent: parent(merge),
        refreshed: None,
        app: deployed(merge),
        terminated: None,
        tree: tree(&new(), &new()),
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

fn serve_deploy(rig: &Rig, argo: Argo) -> (StandIn, Scene) {
    let state = rig.basic(vec![]);
    let scene = Scene {
        argo: Arc::new(Mutex::new(argo)),
        turn: Arc::new(Mutex::new(Turn::Answered)),
    };
    let (argo, turn) = (scene.argo.clone(), scene.turn.clone());
    let api = StandIn::start_with(move |req, _| {
        let path = req.path.as_str();
        if path == "/hook" {
            return Reply::Answer(200, "ok".to_owned());
        }
        if path == "/webhooks/check" {
            if let Err(status) = verified(req) {
                return Reply::Answer(status, String::new());
            }
            let body = |outcome: &str| json!({"outcome": outcome}).to_string();
            return match *turn.lock().unwrap() {
                Turn::Answered => Reply::Answer(200, body("answered")),
                Turn::Failed => Reply::Answer(
                    502,
                    json!({"outcome": "failed", "errorType": "model"}).to_string(),
                ),
                Turn::Busy => Reply::Answer(503, body("busy")),
                Turn::Never => Reply::Disconnect,
            };
        }
        if let Some(rest) = path.strip_prefix("/api/v1/applications/") {
            if req.header("authorization") != Some("Bearer t0ken")
                || req.header("x-proxy-id") != Some("abc")
            {
                return Reply::Answer(401, String::new());
            }
            let mut argo = argo.lock().unwrap();
            let shown = match (req.method.as_str(), rest) {
                ("GET", "homelab?refresh=normal") => {
                    if let Some(refreshed) = argo.refreshed.take() {
                        argo.parent = refreshed;
                    }
                    argo.parent.clone()
                }
                ("GET", "homelab") => argo.parent.clone(),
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

[release.deploy]
enabled = true
repository = "{DEPLOY}"
workflow = "deploy.yml"
file = "apps/example/pins.yaml"
branch = "pins/example-{{core}}"
lines = ["appVersion: {{core}}", "chartVersion: {{chart}}", "image: {{digest}}"]
render_check = "render"
probe_workflow = "probe.yml"
image = "ghcr.io/example-org/example-app:v{{core}}"
argo_url = "{url}"
argo_token_file = "argo-token"
argo_header_files = ["proxy-header"]
argo_apps = ["homelab", "example"]
check_url = "{url}/webhooks/check"
check_secret_file = "check-secret"
check_text = "{TEXT}"
"#,
            url = api.url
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
            &format!(
                "repos/{DEPLOY}/actions/workflows/deploy.yml/runs?event=workflow_dispatch&per_page=50"
            ),
            json!({"total_count": runs.len(), "workflow_runs": runs}),
        );
    }

    /// The pull request from the branch, open at `head`, or merged as `merge`.
    fn pull(&self, head: &str, merge: Option<&str>) {
        let pull = json!({"number": 7, "state": if merge.is_some() { "closed" } else { "open" },
            "merged_at": merge.map(|_| "2026-12-16T03:00:00Z"),
            "merge_commit_sha": merge.unwrap_or("0000000000000000000000000000000000000abc"),
            "head": {"ref": BRANCH, "sha": head}});
        self.answer(
            &format!("repos/{DEPLOY}/pulls?head=example-org:{BRANCH}&state=all&per_page=10"),
            json!([pull]),
        );
    }

    fn render(&self, head: &str, conclusion: &str) {
        self.answer(
            &format!("repos/{DEPLOY}/commits/{head}/check-runs?check_name=render&per_page=100"),
            json!({"total_count": 1, "check_runs": [{"id": 70, "name": "render",
                "status": "completed", "conclusion": conclusion}]}),
        );
    }

    fn probe(&self, merge: &str, conclusion: &str) {
        self.answer(
            &format!(
                "repos/{DEPLOY}/actions/workflows/probe.yml/runs?event=push&head_sha={merge}&per_page=10"
            ),
            json!({"total_count": 1, "workflow_runs": [run(610, "probe", Some(conclusion), 1)]}),
        );
    }
}

fn deploy_run(id: u64, action: &str, head: &str, conclusion: Option<&str>) -> Value {
    run(
        id,
        &format!("deploy {BRANCH} {action} {head}"),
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
/// `main` at `sha(40)`. The open dispatch opens pull request 7 at `sha(41)`, its render check
/// passing; the merge dispatch merges it as `sha(42)`, its probe passing. Returns the forge as
/// it is after the open, and the merge commit.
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
    (forge, opened, merge)
}

/// Moves `seconds` back the deploy's `field` in `deploy.json`, in the stage in flight.
fn backdate(rig: &Rig, field: &str, seconds: u64) {
    let path = rig.path("state/cm/demo/deploy.json");
    let mut kept: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let stage = kept["flight"]["stage"].as_object_mut().unwrap();
    let (_, inner) = stage.iter_mut().next().unwrap();
    let at = inner[field].as_u64().unwrap();
    inner[field] = json!(at - seconds);
    fs::write(&path, kept.to_string()).unwrap();
}

#[test]
fn a_ready_release_is_opened_merged_checked_live_and_deployed() {
    let rig = Rig::new();
    let (_, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let log = passes(&rig, &api, 5);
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
fn main_moving_between_open_and_merge_updates_once_then_merges_the_new_head() {
    let rig = Rig::new();
    let (_, opened, merge) = ready(&rig);
    let (moved, rebased) = (sha(43), sha(44));
    opened.main_at(&moved);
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
    after.pull(&rebased, Some(&merge));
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
        "waiting at step 1 (the parent app): homelab is Synced at",
    );
    assert_eq!(
        argo_calls(&api, "GET", "/api/v1/applications/homelab?refresh=normal"),
        0
    );
    backdate(&rig, "since", 61);
    let log = passes(&rig, &api, 4);
    has(&log, "refreshed the parent app homelab");
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(
        argo_calls(&api, "GET", "/api/v1/applications/homelab?refresh=normal"),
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
    backdate(&rig, "since", 31 * 60);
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
    backdate(&rig, "since", 31 * 60);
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
    assert!(told(&api).iter().any(|t| t.contains("errorType model")));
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
