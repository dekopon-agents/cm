//! The raise of the oldest client the app accepts: a deploy of its own, after the release's, that
//! changes the line `minClient` alone. v0.123.0 serves `/v1/old` and `/v1/new`; the client's row
//! has released 0.30.0, which calls a route the app lacks, 0.31.0, cut by hand, and 0.32.0.
//! `main` pins 0.29.0. `CM_RUN_VERSION` says which cm the loop is, and the clock is the time
//! `deploy.json` keeps, moved back.

use super::*;

const HOUR: u64 = 60 * 60;
const READS: &[&str] = &["/v1/old"];
const GONE: &[&str] = &["/v1/old", "/v1/gone"];

/// `main` before the raise, after it and after its rollback.
fn before() -> String {
    sha(50)
}
fn merge() -> String {
    sha(52)
}
fn back() -> String {
    sha(56)
}

/// The pin file of v0.123.0, or v0.122.0 when `old`, with `client` the oldest accepted.
fn pinned(old: bool, client: &str) -> String {
    format!("{}minClient: {client}\n", pins(old))
}

fn raise(client: &str, head: &str, rollback: bool) -> String {
    let mut pins = lines(false);
    pins.push(format!("minClient: {client}"));
    expected(head, pins, &[], rollback.then_some(head))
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

fn stage(forge: &Forge, client: &str, number: u64, [base, merge]: [&str; 2]) {
    let merged = forge.after();
    merged.deploy_runs(&[ship_run(number, base, Some("success"))]);
    merged.squash(merge, base, number, unix_now());
    merged.probe(merge, "success");
    merged.main_at(merge);
    merged.pins_at(merge, &pinned(false, client));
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
    stage(&forge, "0.31.0", 9, [&before(), &merge()]);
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
fn a_client_sorted_after_the_app_reads_before_the_minimum_version_check() {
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
        json!({"workflow_runs":[run(803, &format!("0.33.0 publish {}", sha(71)), None, 1)]}),
    );
    let mut command = rig.cmd(&api);
    command.env("CM_RUN_VERSION", "0.32.0");
    let runner = rig.run_with(command, "60");
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    has_line(
        &log,
        &format!("{OTHER}: waiting for the publish run 803 of 0.33.0"),
    );
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    let (reads, deploy) = calls
        .split_once(&format!("repos/{DEPLOY}/git/ref/heads/main"))
        .unwrap();
    let tags = format!("repos/{OTHER}/git/matching-refs/tags/client-");
    assert!(
        reads.contains(&runs_path(OTHER)) && reads.contains(&tags),
        "{calls}"
    );
    assert!(deploy.contains(&tags), "{calls}");
    assert_eq!(writes(&rig), [raise("0.31.0", &before(), false)]);
}

#[test]
fn six_hours_after_the_loop_first_ran_a_client_its_row_ships_complete() {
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
    let writes = vec![raise("0.31.0", &before(), false)];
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
    until(|| (deploy_writes(&rig).len() == 1).then_some(()));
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
    let hold = forge.hold(&format!("repos/{DEPLOY}/git/ref/heads/main"));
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
    assert_eq!(deploy_writes(&rig)[0], raise("0.31.0", &before(), false));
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
    assert_eq!(deploy_writes(&rig)[0], raise("0.31.0", &before(), false));
}

#[test]
fn a_loop_on_an_older_client_still_checks_a_merged_raise_and_puts_it_back() {
    let rig = Rig::new();
    let (forge, api, scene) = failing(&rig);
    stage(&forge, "0.29.0", 10, [&merge(), &back()]);
    passes_as(&rig, &api, 4, "0.30.0");
    let writes = deploy_writes(&rig);
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(writes[1], raise("0.29.0", &merge(), true));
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
    assert_eq!(deploy_writes(&rig).len(), 1);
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
    assert_eq!(first, Some(raise("0.32.0", &before(), false)));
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

    let unknown = "v0.123.0, the newest release deployed, is not known to have passed";
    change(&rig, |kept| {
        kept["ended"] = json!([{"tag": "v0.123.0", "untold": null, "failed": null}]);
    });
    waits("0.32.0", unknown);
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
    assert_eq!(deploy_writes(&rig)[0], raise("0.31.0", &before(), false));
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
    let mut writes = vec![dispatch(&sha(40))];
    assert_eq!(deploy_writes(&rig), writes);

    scene.argo.lock().unwrap().tree = tree(&new(), &new());
    let log = passes_as(&rig, &api, 5, "0.32.0");
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    writes.push(raise("0.31.0", &released, false));
    assert_eq!(deploy_writes(&rig), writes);
}

#[test]
fn a_raise_whose_live_check_fails_puts_the_old_line_back_and_is_not_tried_again() {
    let rig = Rig::new();
    let (forge, api, scene) = failing(&rig);
    stage(&forge, "0.29.0", 10, [&merge(), &back()]);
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
        raise("0.31.0", &before(), false),
        raise("0.29.0", &merge(), true),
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
        kept["ended"][0]["failed"] = json!({"line": "it failed", "at": 1,"merged":true});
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
    writes.push(raise("0.32.0", &back(), false));
    assert_eq!(deploy_writes(&rig), writes);
}

#[test]
fn a_release_ready_during_a_raise_is_deployed_after_it_and_leaves_the_line_alone() {
    let rig = Rig::new();
    let (forge, api, scene) = deployed(&rig);
    ran(&rig, &[("0.32.0", 7 * HOUR)]);
    scene.argo.lock().unwrap().tree = tree(&old(), &old());
    let log = passes_as(&rig, &api, 4, "0.32.0");
    has(&log, "waiting at step 3 (the pods)");
    let mut writes = deploy_writes(&rig);
    assert_eq!(writes.len(), 1);
    forge.pins_at(&merge(), &pinned(true, "0.31.0"));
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
    writes.push(dispatch(&merge()));
    assert_eq!(deploy_writes(&rig), writes);
}

#[test]
fn boot_refuses_a_client_line_without_its_hole() {
    let rig = Rig::new();
    let forge = Forge::new(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge()));
    declare_raise(&rig, &forge);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let line = "line = \"minClient: {client}\"\n";
    let refused = |from: &str, to: &str| {
        assert!(text.contains(from));
        rig.settings(&text.replace(from, to));
        boot_error(&rig, &api)
    };
    let why = refused(line, "line = \"minClient: 0.31.0\"\n");
    assert!(why.contains("line must hold {client}"), "{why}");
}

#[test]
fn a_raise_restores_an_unchanged_chart_beside_a_git_revision() {
    let rig = Rig::new();
    let (forge, api, _) = deployed(&rig);
    ran(&rig, &[("0.32.0", 7 * HOUR)]);
    let replace = |text: String| text.replace("chartVersion:", "targetRevision:");
    rig.settings(&replace(
        fs::read_to_string(rig.path("settings.toml")).unwrap(),
    ));
    for (f, at, client) in [
        (&forge, before(), "0.29.0"),
        (&forge.after(), merge(), "0.31.0"),
    ] {
        f.pins_at(
            &at,
            &format!("targetRevision: main\n{}", replace(pinned(false, client))),
        );
    }
    forge.after().probe(&merge(), "failure");
    let log = passes_as(&rig, &api, 4, "0.32.0");
    let mut pins: Vec<_> = lines(false).into_iter().map(replace).collect();
    pins.push("minClient: 0.29.0".into());
    assert_eq!(
        deploy_writes(&rig).last(),
        Some(&expected(&merge(), pins, &[], Some(&merge()))),
        "{log}"
    );
}

#[test]
fn a_settled_client_needs_no_tag_read_on_a_quiet_pass() {
    let rig = Rig::new();
    let (forge, _api, _) = deployed(&rig);
    let mut releases = journal(&rig, "release");
    releases["client"]["ended"].as_array_mut().unwrap().pop();
    write_journal(&rig, "release", &json!({"releases":releases}));
    forge.answer(&runs_path(OTHER), json!({"workflow_runs":[]}));
    forge.history_for(
        OTHER,
        "",
        &sha(69),
        line(&[(sha(70), "release")], &sha(69)),
        None,
    );
    forge.answer("tips", tips(&[20, 70]));
    forge.pins_at(&before(), &pinned(false, "0.31.0"));
    ran(&rig, &[("0.32.0", 7 * HOUR)]);
    minute_passes_as(&rig, 4, "0.32.0", |pass, _, calls| {
        if pass == 4 {
            assert_eq!(calls.lines().count(), 3, "{calls}");
        }
    });
}
