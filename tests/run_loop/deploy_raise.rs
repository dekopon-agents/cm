//! The raise of the oldest client the app accepts: a deploy of its own, after the release's, that
//! changes the line `minClient` alone. v0.123.0 serves `/v1/old` and `/v1/new`; the client's row
//! has released 0.30.0, which calls a route the app lacks, 0.31.0, cut by hand, and 0.32.0.
//! `main` pins 0.29.0. `CM_RUN_VERSION` says which cm the loop is, and the clock is the time
//! `deploy.json` keeps, moved back.

use super::*;

const HOUR: u64 = 60 * 60;
const READS: &[&str] = &["/v1/old"];
const GONE: &[&str] = &["/v1/old", "/v1/gone"];

/// `main` before the raise, the raise's head and merge, and its rollback's.
fn before() -> String {
    sha(50)
}
fn head() -> String {
    sha(51)
}
fn merge() -> String {
    sha(52)
}
fn back_head() -> String {
    sha(55)
}
fn back() -> String {
    sha(56)
}

fn branch(client: &str) -> String {
    format!("pins/min-client-{client}")
}

/// The pin file of v0.123.0, or v0.122.0 when `old`, with `client` the oldest accepted.
fn pinned(old: bool, client: &str) -> String {
    format!("{}minClient: {client}\n", pins(old))
}

fn raise(action: &str, client: &str, head: &str, rollback: bool) -> String {
    format!(
        "workflow run deploy.yml -R {DEPLOY} --ref main -f action={action} \
         -f file=apps/example/pins.yaml -f branch={} -f lines=[\"minClient: {client}\"] \
         -f expected_head={head} -f rollback={rollback}",
        branch(client)
    )
}

/// Adds the client's row, with the raise in the deploy's `client` table.
fn declare_raise(rig: &Rig, forge: &Forge) {
    wait_for_client(rig, forge);
    let serves = format!("serves = \"{SERVES}\"\n");
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace(
        &serves,
        &format!(
            "{serves}line = \"minClient: {{client}}\"\nbranch = \"pins/min-client-{{client}}\"\n"
        ),
    ));
}

/// The client's row has a tag for each of `clients`, with a GitHub release and a document of its
/// routes; one with no routes has neither. `release.json` knows 0.32.0 alone.
fn clients(rig: &Rig, forge: &Forge, clients: &[(&str, &[&str])]) {
    let refs: Vec<Value> = clients
        .iter()
        .map(|(version, routes)| {
            let tag = format!("client-{version}");
            if !routes.is_empty() {
                forge.contents(OTHER, DOCUMENT, &tag, &api_document(routes));
                forge.answer(
                    &format!("repos/{OTHER}/releases/tags/{tag}"),
                    json!({"tag_name": tag, "body": null}),
                );
            }
            json!({"ref": format!("refs/tags/{tag}"), "object": {"sha": sha(70), "type": "commit"}})
        })
        .collect();
    forge.answer(
        &format!("repos/{OTHER}/git/matching-refs/tags/client-"),
        json!([refs]),
    );
    client_ready(rig, "0.32.0");
}

fn change(rig: &Rig, change: impl FnOnce(&mut Value)) {
    let mut kept = journal(rig, "deploy");
    change(&mut kept["dekopon"]);
    write_journal(rig, "deploy", &json!({"releases": kept}));
}

/// The loop first ran each version that many seconds ago.
fn ran(rig: &Rig, versions: &[(&str, u64)]) {
    let list: Vec<Value> = versions
        .iter()
        .map(|(version, ago)| json!({"version": version, "since": unix_now() - ago}))
        .collect();
    change(rig, |kept| kept["ran"] = json!(list));
}

/// What the status file says of the deploy: the client's own row has a failed release.
fn stuck_deploys(rig: &Rig) -> Vec<Value> {
    let mut told = stuck::told_stuck(rig);
    told.retain(|entry| entry["part"] == "deploy");
    told
}

/// `n` passes of a loop that is cm `version`.
fn passes_as(rig: &Rig, api: &StandIn, n: usize, version: &str) -> String {
    let mut command = rig.cmd(api);
    command.env("CM_RUN_VERSION", version);
    passes_by(rig, api, n, command)
}

/// The write after the next opens pull request `number` of `client` at `head`, from `main` at
/// `base`; the one after it merges it as `merge`.
fn stage(forge: &Forge, client: &str, number: u64, [base, head, merge]: [&str; 3]) {
    let branch = branch(client);
    let open = deploy_run_on(&branch, number * 100, "open", base, Some("success"));
    let opened = forge.after();
    opened.deploy_runs(std::slice::from_ref(&open));
    opened.pull_on(&branch, number, head, None, unix_now());
    opened.render(head, "success");
    let merged = opened.after();
    let run = deploy_run_on(&branch, number * 100 + 1, "merge", head, Some("success"));
    merged.deploy_runs(&[run, open]);
    merged.pull_on(&branch, number, head, Some(merge), unix_now());
    merged.probe(merge, "success");
    merged.main_at(merge);
    merged.pins_at(merge, &pinned(false, client));
    merged.parent_of(merge, base);
}

/// v0.123.0 deployed and its live check passed, `main` at [`before`], and the raise to 0.31.0
/// staged. The loop has run nothing yet.
fn deployed(rig: &Rig) -> (Forge, StandIn, Scene) {
    deployed_beside(rig, vec![])
}

fn deployed_beside(rig: &Rig, lanes: Vec<Value>) -> (Forge, StandIn, Scene) {
    let (forge, ..) = ready(rig);
    fs::remove_dir_all(forge.0.join("after")).unwrap();
    let (api, scene) = serve_deploy_beside(rig, live(&merge()), lanes);
    declare_raise(rig, &forge);
    clients(
        rig,
        &forge,
        &[("0.30.0", GONE), ("0.31.0", READS), ("0.32.0", READS)],
    );
    forge.main_at(&before());
    forge.pins_at(&before(), &pinned(false, "0.29.0"));
    stage(&forge, "0.31.0", 9, [&before(), &head(), &merge()]);
    let passed = json!({"chart_version": "1.4.1", "digest": new()});
    let ended = json!([{"tag": "v0.123.0", "untold": null, "passed": passed}]);
    write_journal(
        rig,
        "deploy",
        &json!({"releases": {"dekopon": {"flight": null, "ended": ended}}}),
    );
    (forge, api, scene)
}

/// The raise's live check, at a deployed app that is not healthy, with its 30 minutes spent.
fn failing(rig: &Rig) -> (Forge, StandIn, Scene) {
    let (forge, api, scene) = deployed(rig);
    ran(rig, &[("0.32.0", 7 * HOUR)]);
    scene.argo.lock().unwrap().app = app("Synced", &merge(), "Degraded", "Succeeded", "1.4.1");
    let log = passes_as(rig, &api, 4, "0.32.0");
    has(&log, "waiting at step 2 (the deployed app)");
    ends_in(rig, 0);
    (forge, api, scene)
}

#[test]
fn a_client_sorted_after_the_app_reads_after_the_minimum_version_check() {
    let rig = Rig::new();
    let (forge, api, _) = deployed(&rig);
    ran(&rig, &[("0.32.0", 7 * HOUR)]);
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(
        &settings
            .replace("[release.client]", "[release.sdk]")
            .replace("row = \"client\"", "row = \"sdk\""),
    );
    forge.answer(
        &runs_path(OTHER),
        json!({"workflow_runs":[run(803, &format!("0.33.0 preview {}", sha(71)), None, 1)]}),
    );
    let mut command = rig.cmd(&api);
    command.env("CM_RUN_VERSION", "0.32.0");
    let runner = rig.run_with(command, "60");
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    has_line(
        &log,
        &format!("{OTHER}: waiting for the preview run 803 of 0.33.0"),
    );
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    let (before, after) = calls.split_once(&runs_path(OTHER)).unwrap();
    let tags = format!("repos/{OTHER}/git/matching-refs/tags/client-");
    assert!(before.contains(&tags) && after.contains(&tags), "{calls}");
}

#[test]
fn six_hours_after_the_loop_first_ran_a_client_its_line_alone_is_raised() {
    let rig = Rig::new();
    let (_, api, scene) = deployed(&rig);
    // An app of one chart, still as it was: its parent has not synced the raise.
    {
        let mut argo = scene.argo.lock().unwrap();
        argo.parent = parent(&before());
        argo.app = chart_app("1.4.1", "1.4.1", "replicas: 2");
    }
    let waits = "this loop has not run a newer cm for 6 hours";
    let since = |ago: u64| {
        change(&rig, |kept| {
            kept["ran"][0]["since"] = json!(unix_now() - ago);
        });
    };
    has(&passes_as(&rig, &api, 2, "0.31.0"), waits);
    // A restart, then a handoff to a newer cm: the first one's time goes on.
    since(6 * HOUR - 120);
    has(&passes_as(&rig, &api, 2, "0.31.0"), waits);
    has(&passes_as(&rig, &api, 2, "0.32.0"), waits);
    assert!(deploy_writes(&rig).is_empty());
    let versions = journal(&rig, "deploy")["dekopon"]["ran"].clone();
    assert_eq!(versions[0]["version"], "0.31.0");
    assert_eq!(versions[1]["version"], "0.32.0");

    since(6 * HOUR);
    let log = passes_as(&rig, &api, 5, "0.32.0");
    has(&log, "waiting at step 1 (the parent app)");
    // Its spec has the raise, and it was last compared with the values before it.
    {
        let mut argo = scene.argo.lock().unwrap();
        argo.parent = parent(&merge());
        argo.app = chart_app("1.4.1", "1.4.1", "replicas: 1");
    }
    let log = passes_as(&rig, &api, 2, "0.32.0");
    has(
        &log,
        "Argo CD has not compared it with the sources the spec names now",
    );
    let writes = vec![
        raise("open", "0.31.0", &before(), false),
        raise("merge", "0.31.0", &head(), false),
    ];
    assert_eq!(deploy_writes(&rig), writes);
    scene.argo.lock().unwrap().app = chart_app("1.4.1", "1.4.1", "replicas: 2");
    let log = passes_as(&rig, &api, 3, "0.32.0");
    let line = format!(
        "{REPO}: raised the oldest client v0.123.0 accepts to 0.31.0, at {}",
        merge()
    );
    has(&log, &line);
    assert!(told(&api).contains(&line));
    assert_eq!(checks(&api), 1);

    // Done: the line is as new, and the release and its raise each stay done.
    let log = passes_as(&rig, &api, 2, "0.32.0");
    has(
        &log,
        "not raising the oldest accepted client: it is 0.31.0, and this loop has not run a newer cm",
    );
    assert_eq!(deploy_writes(&rig), writes);
    let kept = &journal(&rig, "deploy")["dekopon"];
    assert_eq!(kept["ended"].as_array().unwrap().len(), 1);
    assert_eq!(kept["raised"][0]["tag"], "0.31.0");
    assert!(stuck_deploys(&rig).is_empty());
}

/// A loop that is cm 0.32.0, for seven hours by now, with a worker that runs until let go.
fn start_with_a_worker(rig: &Rig, api: &StandIn) -> Runner {
    ran(rig, &[("0.32.0", 7 * HOUR)]);
    drain::hold_workers(rig);
    let mut command = rig.cmd(api);
    command.env("CM_RUN_VERSION", "0.32.0");
    let runner = start_by(rig, command);
    drain::held(rig, api);
    runner
}

#[test]
fn a_drain_goes_on_with_the_raise_in_flight() {
    let rig = Rig::new();
    let (_, api, scene) = deployed_beside(&rig, vec![lane("build", &["card-1"], 1, 0)]);
    // Its live check asks no turn, so the drain can see it to its end.
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace(&turn_table(&api.url), ""));
    scene.argo.lock().unwrap().parent = parent(&before());
    let runner = start_with_a_worker(&rig, &api);
    until(|| (deploy_writes(&rig).len() == 2).then_some(()));
    drain::drain(&runner, &api);
    scene.argo.lock().unwrap().parent = parent(&merge());
    let raised = format!("{REPO}: raised the oldest client v0.123.0 accepts to 0.31.0");
    until(|| told(&api).last()?.starts_with(&raised).then_some(()));
    drain::let_go(&rig);
    runner.finish();
}

#[test]
fn a_drain_that_begins_during_a_read_opens_no_raise() {
    let rig = Rig::new();
    let (forge, api, _) = deployed(&rig);
    ran(&rig, &[("0.32.0", 7 * HOUR)]);
    let hold = forge.hold(&deploy_runs_path());
    let mut command = rig.cmd(&api);
    command.env("CM_RUN_VERSION", "0.32.0");
    let runner = start_by(&rig, command);
    hold.terminate(&runner);
    let log = text(&runner.finish()).1;
    assert!(deploy_writes(&rig).is_empty(), "{log}");
    passes_as(&rig, &api, 1, "0.32.0");
    assert!(!deploy_writes(&rig).is_empty());
}

#[test]
fn a_drain_begins_no_raise_and_the_next_loop_does() {
    let rig = Rig::new();
    let (forge, api, _) = deployed_beside(&rig, vec![lane("build", &["card-1"], 1, 0)]);
    forge.pins_at(&before(), &pinned(true, "0.29.0"));
    let runner = start_with_a_worker(&rig, &api);
    drain::more_passes(&api, 2);
    drain::drain(&runner, &api);
    // All it waits for holds from here on.
    forge.pins_at(&before(), &pinned(false, "0.29.0"));
    drain::more_passes(&api, 3);
    drain::let_go(&rig);
    let log = text(&runner.finish()).1;
    has(&log, "not raising the oldest accepted client: main at");
    assert!(deploy_writes(&rig).is_empty(), "{log}");
    passes_as(&rig, &api, 1, "0.32.0");
    assert_eq!(
        deploy_writes(&rig)[0],
        raise("open", "0.31.0", &before(), false)
    );
}

#[test]
fn the_time_on_a_newer_client_counts_after_a_step_back_to_the_value() {
    let rig = Rig::new();
    let (_, api, _) = deployed(&rig);
    ran(&rig, &[("0.32.0", 5 * HOUR)]);
    let log = passes_as(&rig, &api, 2, "0.31.0");
    has(&log, "this loop has not run a newer cm for 6 hours");
    assert!(deploy_writes(&rig).is_empty());
    // An hour later, 0.31.0 or newer has run for six.
    change(&rig, |kept| {
        let since = &mut kept["ran"][0]["since"];
        *since = json!(since.as_u64().unwrap() - HOUR);
    });
    passes_as(&rig, &api, 1, "0.31.0");
    assert_eq!(
        deploy_writes(&rig)[0],
        raise("open", "0.31.0", &before(), false)
    );
}

#[test]
fn an_open_raise_is_not_merged_by_a_loop_that_went_back_to_an_older_client() {
    let rig = Rig::new();
    let (forge, api, _) = deployed(&rig);
    ran(&rig, &[("0.32.0", 7 * HOUR)]);
    Forge(forge.0.join("after")).answer(
        &format!(
            "repos/{DEPLOY}/commits/{}/check-runs?check_name=render&per_page=100",
            head()
        ),
        json!({"total_count": 1, "check_runs": [{"id": 70, "name": "render",
            "status": "in_progress", "conclusion": null}]}),
    );
    passes_as(&rig, &api, 3, "0.32.0");
    let mut writes = vec![raise("open", "0.31.0", &before(), false)];
    assert_eq!(deploy_writes(&rig), writes);

    // The render passes, and later `main` moves too: neither is acted on by the older loop, nor
    // by a newer one until its six hours are over again.
    let moved = sha(57);
    forge.pins_at(&moved, &pinned(false, "0.29.0"));
    forge.render(&head(), "success");
    for main in [before(), moved] {
        forge.main_at(&main);
        for version in ["0.30.0", "0.32.0"] {
            let log = passes_as(&rig, &api, 2, version);
            has(
                &log,
                "the raise to 0.31.0 waits unmerged: this loop has not run cm 0.31.0 or newer \
                 for 6 hours since it last ran an older one; close its pull request to let the \
                 next release go first",
            );
            assert_eq!(deploy_writes(&rig), writes, "{main} {version}");
        }
    }
    // A release may wait behind it, so it is told once it stands for two hours.
    let clock = &stuck::status(&rig)["release_clocks"]["dekopon"][1];
    assert_eq!(clock["step"]["version"], "0.31.0");

    forge.main_at(&before());
    ran(&rig, &[("0.32.0", 6 * HOUR)]);
    passes_as(&rig, &api, 1, "0.32.0");
    writes.push(raise("merge", "0.31.0", &head(), false));
    assert_eq!(deploy_writes(&rig), writes);
}

#[test]
fn a_loop_on_an_older_client_still_checks_a_merged_raise_and_puts_it_back() {
    let rig = Rig::new();
    let (forge, api, scene) = failing(&rig);
    stage(&forge, "0.29.0", 10, [&merge(), &back_head(), &back()]);
    passes_as(&rig, &api, 4, "0.30.0");
    let writes = deploy_writes(&rig);
    assert_eq!(writes.len(), 4, "{writes:?}");
    assert_eq!(writes[3], raise("merge", "0.29.0", &back_head(), true));
    *scene.argo.lock().unwrap() = live(&back());
    let log = passes_as(&rig, &api, 4, "0.30.0");
    has(&log, "Rolled back to `minClient: 0.29.0`, merged as");
}

#[test]
fn a_tag_the_releases_own_deploy_judged_counts_only_with_a_github_release() {
    let rig = Rig::new();
    let (forge, _, released) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&released));
    declare_raise(&rig, &forge);
    // The deploy goes once 0.32.0 reads its document, and its jobs passed: no more is asked.
    clients(&rig, &forge, &[("0.30.0", GONE), ("0.32.0", &[])]);
    forge.contents(OTHER, DOCUMENT, "client-0.32.0", &api_document(READS));
    forge.pins_at(&sha(40), &pinned(true, "0.29.0"));
    forge.pins_at(&released, &pinned(false, "0.29.0"));
    write_journal(
        &rig,
        "deploy",
        &json!({"releases": {"dekopon": {"flight": null}}}),
    );
    ran(&rig, &[("0.32.0", 9 * HOUR)]);
    // One loop does both, so what the deploy judged is at hand for the raise.
    let log = passes_as(&rig, &api, 9, "0.32.0");
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    has(
        &log,
        "client-0.30.0, the newest release of client, cannot read v0.123.0",
    );
    assert_eq!(deploy_writes(&rig).len(), 2);
}

#[test]
fn the_value_is_the_oldest_release_that_reads_it_with_every_later_one() {
    let rig = Rig::new();
    let (forge, api, _) = deployed(&rig);
    let kept = journal(&rig, "deploy");
    let opens = |tags: &[(&str, &[&str])]| {
        clients(&rig, &forge, tags);
        write_journal(&rig, "deploy", &json!({"releases": kept}));
        ran(&rig, &[("0.40.0", 7 * HOUR)]);
        fs::remove_file(rig.path("home/gh-calls")).ok();
        let log = passes_as(&rig, &api, 1, "0.40.0");
        (deploy_writes(&rig).into_iter().next(), log)
    };
    // None when the newest cannot, though older ones can.
    let (none, log) = opens(&[("0.30.0", READS), ("0.31.0", READS), ("0.33.0", GONE)]);
    assert_eq!(none, None);
    has(
        &log,
        "client-0.33.0, the newest release of client, cannot read v0.123.0: GET /v1/gone: the \
         API has no such route",
    );
    // A tag with no GitHub release is no release, and one between that cannot read it stops there.
    let (first, _) = opens(&[
        ("0.30.0", READS),
        ("0.31.0", GONE),
        ("0.32.0", READS),
        ("0.33.0", READS),
        ("0.34.0", &[]),
    ]);
    assert_eq!(first, Some(raise("open", "0.32.0", &before(), false)));
}

#[test]
fn nothing_is_raised_until_all_it_waits_for_holds() {
    let rig = Rig::new();
    let (forge, api, _) = deployed(&rig);
    let kept = journal(&rig, "deploy");
    let waits = |version: &str, why: &str| {
        let log = passes_as(&rig, &api, 2, version);
        has(
            &log,
            &format!("not raising the oldest accepted client: {why}"),
        );
        assert!(deploy_writes(&rig).is_empty(), "{why}");
        // It waits for hours, and nobody is woken for it.
        let clock = &stuck::status(&rig)["release_clocks"]["dekopon"][1];
        assert_eq!(clock["step"], Value::Null, "{why}");
    };
    let not_run = "this loop has not run cm 0.31.0 or newer for 6 hours";
    ran(&rig, &[("0.30.0", 9 * HOUR)]);
    waits("0.30.0", not_run);
    ran(&rig, &[("0.30.0", 9 * HOUR), ("0.31.0", 6 * HOUR - 120)]);
    waits("0.31.0", not_run);
    // Back to an older one for a moment: the six hours start again.
    ran(&rig, &[("0.30.0", 40 * HOUR), ("0.31.0", 30 * HOUR)]);
    waits("0.30.0", not_run);
    waits("0.31.0", not_run);

    ran(&rig, &[("0.32.0", 9 * HOUR)]);
    for newer in ["0.31.0", "0.31.5"] {
        forge.pins_at(&before(), &pinned(false, newer));
        waits("0.32.0", &format!("it is {newer}, and every release since"));
    }
    forge.pins_at(&before(), &pinned(false, "0.32.0"));
    waits(
        "0.32.0",
        "it is 0.32.0, and this loop has not run a newer cm",
    );
    forge.pins_at(&before(), &pins(false));
    waits(
        "0.32.0",
        "apps/example/pins.yaml on example-org/example-deploy at",
    );
    // A person put the release before back.
    forge.pins_at(&before(), &pinned(true, "0.29.0"));
    waits(
        "0.32.0",
        &format!("main at {} no longer pins v0.123.0", before()),
    );
    forge.pins_at(&before(), &pinned(false, "0.29.0"));

    // An entry from before the live check was recorded, and a failed one, passed nothing.
    let unknown = "v0.123.0, the newest release deployed, is not known to have passed";
    for failed in [Value::Null, json!({"line": "it failed", "at": 1})] {
        change(&rig, |kept| {
            kept["ended"] = json!([{"tag": "v0.123.0", "untold": null, "failed": failed}]);
        });
        waits("0.32.0", unknown);
    }
    write_journal(&rig, "deploy", &json!({"releases": kept}));
    ran(&rig, &[("0.32.0", 9 * HOUR)]);

    // A document the forge does not give says nothing: 0.32.0 is not the oldest for it.
    forge.answer(
        &format!("repos/{OTHER}/contents/{DOCUMENT}?ref=client-0.31.0"),
        json!({"encoding": "none", "content": ""}),
    );
    let log = passes_as(&rig, &api, 2, "0.32.0");
    let unread = has(&log, "encoded none");
    let named = format!("reading {DOCUMENT} at client-0.31.0 in {OTHER}: ");
    assert!(unread.contains(&named), "{unread}");
    assert!(deploy_writes(&rig).is_empty());

    forge.contents(OTHER, DOCUMENT, "client-0.31.0", &api_document(READS));
    passes_as(&rig, &api, 1, "0.32.0");
    assert_eq!(
        deploy_writes(&rig)[0],
        raise("open", "0.31.0", &before(), false)
    );
}

#[test]
fn a_release_is_deployed_without_the_line_and_raised_after() {
    let rig = Rig::new();
    let (forge, _, released) = ready(&rig);
    let mut argo = live(&released);
    argo.tree = tree(&old(), &old());
    let (api, scene) = serve_deploy(&rig, argo);
    declare_raise(&rig, &forge);
    clients(&rig, &forge, &[("0.31.0", READS), ("0.32.0", READS)]);
    forge.pins_at(&sha(40), &pinned(true, "0.29.0"));
    forge.pins_at(&released, &pinned(false, "0.29.0"));
    write_journal(
        &rig,
        "deploy",
        &json!({"releases": {"dekopon": {"flight": null}}}),
    );
    ran(&rig, &[("0.32.0", 9 * HOUR)]);
    let log = passes_as(&rig, &api, 5, "0.32.0");
    has(&log, "waiting at step 3 (the pods)");
    let mut writes = vec![dispatch("open", &sha(40)), dispatch("merge", &sha(41))];
    assert_eq!(deploy_writes(&rig), writes);

    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    let log = passes_as(&rig, &api, 5, "0.32.0");
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    writes.push(raise("open", "0.31.0", &released, false));
    assert_eq!(deploy_writes(&rig), writes);
}

#[test]
fn a_raise_whose_live_check_fails_puts_the_old_line_back_and_is_not_tried_again() {
    let rig = Rig::new();
    let (forge, api, scene) = failing(&rig);
    stage(&forge, "0.29.0", 10, [&merge(), &back_head(), &back()]);
    let log = passes_as(&rig, &api, 3, "0.32.0");
    has(
        &log,
        "the raise of its oldest accepted client to 0.31.0 failed at step 2 (the deployed app)",
    );
    has(
        &log,
        "putting back `minClient: 0.29.0` after `minClient: 0.31.0`",
    );
    *scene.argo.lock().unwrap() = live(&back());
    let log = passes_as(&rig, &api, 6, "0.32.0");
    let mut writes = vec![
        raise("open", "0.31.0", &before(), false),
        raise("merge", "0.31.0", &head(), false),
        raise("open", "0.29.0", &merge(), true),
        raise("merge", "0.29.0", &back_head(), true),
    ];
    assert_eq!(deploy_writes(&rig), writes);
    let line = has(&log, "Rolled back to `minClient: 0.29.0`, merged as");
    assert!(
        line.ends_with(&format!("{}: its live check passed.", back())),
        "{line}"
    );
    let told: Vec<String> = told(&api)
        .into_iter()
        .filter(|told| told.contains("the raise of"))
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(line.ends_with(&told[0]), "{line}");
    let stuck = stuck_deploys(&rig);
    assert_eq!(stuck.len(), 1, "{stuck:?}");
    let named = ["state", "version"].map(|key| stuck[0][key].as_str().unwrap());
    assert_eq!(named, ["failed", "0.31.0"]);

    let log = passes_as(&rig, &api, 3, "0.32.0");
    has(
        &log,
        "the raise to 0.31.0 failed, and is not tried again for that version",
    );
    assert_eq!(deploy_writes(&rig), writes);
    // A release that fails after it is told beside it, not in its place: the raise would be told
    // again as new once another release deploys.
    let kept = journal(&rig, "deploy");
    change(&rig, |kept| {
        kept["ended"][0]["failed"] = json!({"line": "it failed", "at": 1});
        kept["ended"][0]["passed"] = Value::Null;
    });
    passes_as(&rig, &api, 1, "0.32.0");
    let both = stuck_deploys(&rig);
    assert_eq!(both.len(), 2, "{both:?}");
    assert_eq!(both[0]["version"], "0.123.0");
    assert_eq!(both[1], stuck[0]);
    write_journal(&rig, "deploy", &json!({"releases": kept}));
    // Another value is another raise.
    forge.contents(OTHER, DOCUMENT, "client-0.31.0", &api_document(GONE));
    passes_as(&rig, &api, 1, "0.32.0");
    writes.push(raise("open", "0.32.0", &back(), false));
    assert_eq!(deploy_writes(&rig), writes);
}

#[test]
fn a_release_ready_during_a_raise_is_deployed_after_it_and_leaves_the_line_alone() {
    let rig = Rig::new();
    let (_, api, scene) = deployed(&rig);
    ran(&rig, &[("0.32.0", 7 * HOUR)]);
    scene.argo.lock().unwrap().tree = tree(&old(), &old());
    let log = passes_as(&rig, &api, 4, "0.32.0");
    has(&log, "waiting at step 3 (the pods)");
    let mut writes = deploy_writes(&rig);
    assert_eq!(writes.len(), 2);
    // The raise is of v0.122.0, and v0.123.0 is the release that became ready.
    change(&rig, |kept| {
        kept["ended"][0]["tag"] = json!("v0.122.0");
        kept["flight"]["core"] = json!("v0.122.0");
    });
    let log = passes_as(&rig, &api, 2, "0.32.0");
    has(&log, "waiting at step 3 (the pods)");
    assert_eq!(deploy_writes(&rig), writes);

    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    let log = passes_as(&rig, &api, 4, "0.32.0");
    has(&log, "raised the oldest client v0.122.0 accepts to 0.31.0");
    writes.push(dispatch("open", &merge()));
    assert_eq!(deploy_writes(&rig), writes);
}

#[test]
fn a_line_a_person_moved_during_a_raise_is_never_lowered() {
    // Before the merge: the pull request is left open.
    let rig = Rig::new();
    let (forge, api, _) = deployed(&rig);
    ran(&rig, &[("0.32.0", 7 * HOUR)]);
    let moved = sha(57);
    let by_hand = |forge: &Forge| {
        forge.main_at(&moved);
        forge.pins_at(&moved, &pinned(false, "0.33.0"));
        forge.parent_of(&moved, &merge());
    };
    by_hand(&Forge(forge.0.join("after")));
    let log = passes_as(&rig, &api, 4, "0.32.0");
    let kept = format!("main at {moved} no longer pins v0.123.0 with an older client in that line");
    has(&log, &format!("{kept}; pull request 9 is left as it is"));
    let open = raise("open", "0.31.0", &before(), false);
    assert_eq!(deploy_writes(&rig), vec![open]);

    // After it, when its live check fails: nothing is put back.
    let rig = Rig::new();
    let (forge, api, _) = failing(&rig);
    by_hand(&forge);
    let log = passes_as(&rig, &api, 4, "0.32.0");
    let gone = "no longer holds `minClient: 0.31.0`: nothing was put back.";
    has(&log, &format!("main at {moved} {gone}"));
    assert_eq!(deploy_writes(&rig).len(), 2);
    assert_eq!(journal(&rig, "deploy")["dekopon"]["flight"], Value::Null);

    // While its rollback is open: that is left open too.
    let rig = Rig::new();
    let (forge, api, _) = failing(&rig);
    stage(&forge, "0.29.0", 10, [&merge(), &back_head(), &back()]);
    by_hand(&Forge(forge.0.join("after")));
    let log = passes_as(&rig, &api, 5, "0.32.0");
    has(&log, &format!("main at {moved} {gone}"));
    let writes = deploy_writes(&rig);
    assert_eq!(writes.len(), 3);
    assert_eq!(writes[2], raise("open", "0.29.0", &merge(), true));
}

#[test]
fn a_release_put_back_by_hand_drops_the_raise_open_for_the_one_it_replaced() {
    let rig = Rig::new();
    let (forge, api, _) = deployed(&rig);
    ran(&rig, &[("0.32.0", 7 * HOUR)]);
    let (older, again) = (sha(57), sha(58));
    let opened = Forge(forge.0.join("after"));
    opened.main_at(&older);
    opened.pins_at(&older, &pinned(true, "0.29.0"));
    let log = passes_as(&rig, &api, 4, "0.32.0");
    let line = format!(
        "{REPO}: the raise of its oldest accepted client to 0.31.0 is dropped: main at {older} no \
         longer pins v0.123.0 with an older client in that line; pull request 9 is left as it is"
    );
    has(&log, &line);
    assert_eq!(told(&api).iter().filter(|told| **told == line).count(), 1);
    has(&log, &format!("main at {older} no longer pins v0.123.0"));
    let mut writes = vec![raise("open", "0.31.0", &before(), false)];
    assert_eq!(deploy_writes(&rig), writes);
    // It did not fail: nobody is woken, and it opens again once the release is back.
    assert!(stuck_deploys(&rig).is_empty());
    forge.main_at(&again);
    forge.pins_at(&again, &pinned(false, "0.29.0"));
    passes_as(&rig, &api, 1, "0.32.0");
    writes.push(raise("open", "0.31.0", &again, false));
    assert_eq!(deploy_writes(&rig)[..2], writes);
}

#[test]
fn boot_refuses_a_line_or_a_branch_alone_or_without_its_hole() {
    let rig = Rig::new();
    let forge = Forge::new(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge()));
    declare_raise(&rig, &forge);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let (line, branch) = (
        "line = \"minClient: {client}\"\n",
        "branch = \"pins/min-client-{client}\"\n",
    );
    let refused = |from: &str, to: &str| {
        assert!(text.contains(from));
        rig.settings(&text.replace(from, to));
        boot_error(&rig, &api)
    };
    let why = refused(line, "");
    assert!(why.contains("branch needs line beside it"), "{why}");
    let why = refused(branch, "");
    assert!(why.contains("line needs branch beside it"), "{why}");
    let why = refused(line, "line = \"minClient: 0.31.0\"\n");
    assert!(why.contains("line must hold {client}"), "{why}");
    let why = refused(branch, "branch = \"pins/min-client\"\n");
    assert!(why.contains("branch must hold {client}"), "{why}");
}
