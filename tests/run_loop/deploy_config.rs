//! The config a release's cards name, taken along by the deploy and back by its rollback.

use super::*;

const PINS: &str = "apps/example/pins.yaml";
const POLICY: &str = "apps/example/policy/new.yaml";
const SHARED: &str = "shared/policy.yaml";
const NOTHING: &str = "+++\ntitle = \"x\"\n+++\n\nNo config.\n";

fn naming(branch: &str) -> String {
    format!("+++\ntitle = \"x\"\n+++\n\nIt needs a grant.\n\nDeploy config: {branch}\n")
}

/// Has the loop read the files of the cards `z` and `w`, each holding the text given, if any.
fn card_files(rig: &Rig, z: Option<&str>, w: Option<&str>) -> PathBuf {
    let mut files = vec![("demo/README", "cards\n")];
    files.extend(z.map(|text| ("demo/z.md", text)));
    files.extend(w.map(|text| ("older/w.md", text)));
    let ledger = repository(&rig.path("ledger"), &files);
    settle(rig, |text| {
        text.replace(
            "webhook_file = \"hook-url\"",
            &format!(
                "webhook_file = \"hook-url\"\nowner_cards = {:?}",
                ledger.join("demo")
            ),
        )
    });
    ledger
}

fn settle(rig: &Rig, change: impl FnOnce(String) -> String) {
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&change(text));
}

/// Only a pull request that stays in `apps/example/policy/` merges by itself.
fn free(rig: &Rig) {
    settle(rig, |text| {
        text.replace(
            "store_schema = ",
            "config_free = [\"apps/example/policy/\"]\nstore_schema = ",
        )
    });
}

impl Forge {
    fn branch(&self, name: &str) {
        self.answer(
            &format!("repos/{DEPLOY}/git/ref/heads/{name}"),
            json!({"ref": format!("refs/heads/{name}"), "object": {"sha": sha(70), "type": "commit"}}),
        );
    }

    /// Pull request 7 changes `files`, each with the name it had before, if another.
    fn changes(&self, files: &[(&str, Option<&str>)]) {
        let files: Vec<Value> = files
            .iter()
            .map(|(name, was)| match was {
                Some(was) => json!({"filename": name, "previous_filename": was}),
                None => json!({"filename": name}),
            })
            .collect();
        self.answer(
            &format!("repos/{DEPLOY}/pulls/7/files?per_page=100"),
            json!([files]),
        );
    }
}

/// A dispatch of the deploy with `branches` as its config.
fn with_config(action: &str, head: &str, branches: &[&str]) -> String {
    format!("{} -f config={}", dispatch(action, head), json!(branches))
}

/// The deploy opens with the config of `z`, and its pull request changes `files`.
fn carrying(rig: &Rig, files: &[(&str, Option<&str>)]) -> (Forge, Forge, String, StandIn, Scene) {
    let (forge, opened, merge) = ready(rig);
    forge.branch("config/z");
    forge.changes(files);
    let (api, scene) = serve_deploy(rig, live(&merge));
    card_files(rig, Some(&naming("config/z")), Some(NOTHING));
    free(rig);
    (forge, opened, merge, api, scene)
}

/// The status file's entry on the one deploy it lists.
fn listed(rig: &Rig) -> Value {
    let told = stuck::told_stuck(rig);
    let [entry] = told.as_slice() else {
        panic!("{told:?}");
    };
    assert_eq!(entry["part"], "deploy");
    entry.clone()
}

#[test]
fn a_release_with_annotated_tags_is_opened_merged_checked_live_and_deployed() {
    let rig = Rig::new();
    let (forge, _, merge, api, _) = carrying(&rig, &[(PINS, None), (POLICY, None)]);
    let tags = ["v0.122.0", "v0.123.0"];
    for tag in tags {
        fs::write(
            forge.file(&format!("repos/{REPO}/commits/tags/{tag}"), "error"),
            format!("gh: No commit found for SHA: tags/{tag} (HTTP 422)\n"),
        )
        .unwrap();
    }

    let log = passes(&rig, &api, 5);
    has(
        &log,
        &format!(
            "{REPO}: deployed v0.123.0 (chart 1.4.1, {}) at {merge}",
            new()
        ),
    );
    assert_eq!(
        deploy_writes(&rig),
        [
            with_config("open", &sha(40), &["config/z"]),
            with_config("merge", &sha(41), &["config/z"]),
        ]
    );
    assert_eq!(checks(&api), 1);
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    for tag in tags {
        assert!(calls.contains(&format!("repos/{REPO}/commits/refs/tags/{tag}")));
    }
    assert!(!calls.contains("/commits/tags/"));
}

#[test]
fn config_in_the_free_files_merges_by_itself_and_a_rollback_reverts_the_merge() {
    let rig = Rig::new();
    let files = [(PINS, None), (POLICY, None)];
    let (_, _, merge, api, scene) = carrying(&rig, &files);
    scene.argo.lock().unwrap().tree = tree(&new(), &old());
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 3 (the pods)");
    let deploys = [
        with_config("open", &sha(40), &["config/z"]),
        with_config("merge", &sha(41), &["config/z"]),
    ];
    assert_eq!(deploy_writes(&rig), deploys);

    ends_in(&rig, 0);
    let back = rollback(&rig, &merge);
    passes(&rig, &api, 3);
    *scene.argo.lock().unwrap() = put_back(&back);
    // Nobody is asked: the files of the rollback's pull request are never read.
    let log = passes(&rig, &api, 4);
    has(
        &log,
        &format!("Rolled back to v0.122.0, merged as {back}: its live check passed."),
    );
    let reverts = |action, head: &str| format!("{} -f revert={merge}", dispatch_back(action, head));
    assert_eq!(
        deploy_writes(&rig)[2..],
        [reverts("open", &merge), reverts("merge", &sha(45))]
    );
}

#[test]
fn a_rollback_whose_revert_conflicts_fails_and_is_not_tried_again() {
    let rig = Rig::new();
    let (forge, _, merge, api, scene) = carrying(&rig, &[(PINS, None)]);
    scene.argo.lock().unwrap().tree = tree(&new(), &old());
    passes(&rig, &api, 4);
    ends_in(&rig, 0);
    let run = deploy_run_on(BACK, 511, "open", &merge, Some("failure"));
    forge.after().deploy_runs(&[run]);
    let log = passes(&rig, &api, 4);
    has(
        &log,
        &format!(
            "The rollback to v0.122.0 failed: the open run 511 ended failure, with the revert of \
             {merge}. Nothing more is tried: v0.123.0 stays up and needs the owner. {UNTIL}"
        ),
    );
    assert_eq!(deploy_writes(&rig).len(), 3);
}

#[test]
fn every_card_since_the_pinned_release_brings_its_config_and_an_update_sends_it_too() {
    let rig = Rig::new();
    let (forge, opened, merge) = ready(&rig);
    for branch in ["config/w", "config/z"] {
        forge.branch(branch);
    }
    forge.changes(&[(PINS, None)]);
    let rebased = main_moves(&rig, &opened, &merge);
    let (api, _) = serve_deploy(&rig, live(&merge));
    // `w` landed in a release that was never deployed, and in another epoch. Two cards can name
    // one branch.
    let z = format!("{}Deploy config: config/w\n", naming("config/z"));
    card_files(&rig, Some(&z), Some(&naming("config/w")));
    // `bump/library` counts toward a release, and has no card file.
    settle(&rig, |text| {
        text.replace(
            "webhook_file = ",
            "also_counts = [\"bump/\"]\nwebhook_file = ",
        )
    });
    let log = passes(&rig, &api, 6);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    let both = ["config/w", "config/z"];
    assert_eq!(
        deploy_writes(&rig),
        [
            with_config("open", &sha(40), &both),
            with_config("update", &sha(41), &both),
            with_config("merge", &rebased, &both),
        ]
    );
}

#[test]
fn a_card_ship_landed_directly_brings_the_config_its_own_file_names() {
    let config = naming("config/z");
    for (text, open) in [
        (
            config.as_str(),
            with_config("open", &sha(40), &["config/z"]),
        ),
        (NOTHING, dispatch("open", &sha(40))),
    ] {
        let rig = Rig::new();
        let (forge, _, merge) = ready(&rig);
        forge.branch("config/z");
        // The commit ship makes names its gate on the card, and merges no pull request.
        let mut landed = line(&[(sha(20), "")], &sha(9));
        landed[0]["message"] = json!(format!(
            "A change\n\nCard: z~ship~1\nPull request: {REPO}#5\nReviewed head: {}",
            sha(7)
        ));
        landed[0]["associatedPullRequests"] = json!({"nodes": []});
        forge.history(&format!("-at-{}", sha(10)), &sha(9), landed, None);
        let (api, _) = serve_deploy(&rig, live(&merge));
        card_files(&rig, Some(text), None);
        let log = passes(&rig, &api, 1);
        assert!(!log.contains("holding the deploy"), "{log}");
        assert_eq!(deploy_writes(&rig)[0], open);
    }
}

#[test]
fn a_branch_or_a_card_file_that_is_not_there_holds_the_deploy_until_it_is() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    forge.changes(&[(PINS, None)]);
    let (api, _) = serve_deploy(&rig, live(&merge));
    let ledger = card_files(&rig, Some(&naming("config/z")), None);
    let log = passes(&rig, &api, 2);
    let held = has(&log, "holding the deploy of v0.123.0, with nothing opened");
    for why in [
        "the file of the card older/w cannot be read",
        "older/w.md",
        &format!("the card demo/z names the config branch config/z, and {DEPLOY} has none"),
    ] {
        assert!(held.contains(why), "{held}");
    }
    assert!(
        !held.contains("later") && !held.contains("released"),
        "{held}"
    );
    // Like the wait for a client, it is told once it lasts two hours.
    assert!(stuck::told_stuck(&rig).is_empty());
    stuck::two_hours_on(&rig, 1, "step");
    // The file is there now, and names no branch: another reason for the same hold.
    push_card(&ledger, "older/w.md", &naming(""));
    let log = passes(&rig, &api, 1);
    has(
        &log,
        "the card older/w has a \"Deploy config:\" line with no branch",
    );
    assert_eq!(listed(&rig)["state"], "stalled");

    push_card(&ledger, "older/w.md", NOTHING);
    let log = passes(&rig, &api, 1);
    has(&log, "names the config branch config/z");
    assert!(deploy_writes(&rig).is_empty());
    forge.branch("config/z");
    let log = passes(&rig, &api, 1);
    assert!(!log.contains("holding the deploy"), "{log}");
    assert_eq!(
        deploy_writes(&rig)[0],
        with_config("open", &sha(40), &["config/z"])
    );
}

fn push_card(ledger: &Path, file: &str, text: &str) {
    create(ledger.join(file).parent().unwrap());
    fs::write(ledger.join(file), text).unwrap();
    sh(ledger, &["add", file]);
    sh(ledger, &["commit", "-q", "-m", "card"]);
    sh(ledger, &["push", "-q", "origin", "HEAD:main"]);
}

#[test]
fn a_release_from_a_side_branch_holds_the_deploy_when_its_cards_are_unknown() {
    let rig = Rig::new();
    let (forge, _, _, api, _) = carrying(&rig, &[(PINS, None), (POLICY, None)]);
    // The release includes z at sha(20), but main went from the pinned release to another card.
    forge.history(
        &format!("-at-{}", sha(10)),
        &sha(9),
        line(&[(sha(21), "card/demo/later")], &sha(10)),
        None,
    );
    let log = passes(&rig, &api, 2);
    has(
        &log,
        &format!(
            "the cards since v0.122.0, the release {PINS} pins, are not known: \
             v0.123.0 is not above it on main's first-parent line"
        ),
    );
    assert!(deploy_writes(&rig).is_empty());
}

#[test]
fn pins_that_name_no_release_hold_the_deploy() {
    let rig = Rig::new();
    let (forge, _, merge) = ready(&rig);
    let (api, _) = serve_deploy(&rig, live(&merge));
    card_files(&rig, Some(NOTHING), Some(NOTHING));
    forge.pins_at(&sha(40), "replicas: 1\n");
    let log = passes(&rig, &api, 2);
    has(&log, "has no one line that names the release it pins");
    assert!(deploy_writes(&rig).is_empty());
}

#[test]
fn a_change_outside_the_free_files_waits_for_a_person_and_is_told_at_once() {
    let rig = Rig::new();
    // A file moved out of `shared/` changes `shared/` too.
    let files = [(PINS, None), (POLICY, Some(SHARED))];
    let (forge, _, merge, api, _) = carrying(&rig, &files);
    let log = passes(&rig, &api, 4);
    let what = format!(
        "waiting for a person to merge pull request 7 of {DEPLOY}: its render check passed, and \
         it changes files not in config_free: {SHARED}"
    );
    has(&log, &what);
    let open = with_config("open", &sha(40), &["config/z"]);
    assert_eq!(deploy_writes(&rig), [open.as_str()]);
    let entry = listed(&rig);
    assert_eq!(
        (&entry["state"], &entry["version"]),
        (&json!("waiting"), &json!("0.123.0"))
    );
    assert_eq!(entry["what"], what);
    stuck::watched_once(&rig, SHARED);
    // It is the same wait after a restart, and an hour into it a render check run again is not
    // late.
    let told = stuck::status(&rig)["releases"].clone();
    backdate(&rig, "since", 3600);
    let checks = format!(
        "repos/{DEPLOY}/commits/{}/check-runs?check_name=render&per_page=100",
        sha(41)
    );
    forge.answer(
        &checks,
        json!({"check_runs": [{"id": 71, "name": "render", "status": "queued",
            "conclusion": null}]}),
    );
    let log = passes(&rig, &api, 1);
    has(&log, "waiting for the render check on");
    assert_eq!(stuck::status(&rig)["releases"], told);

    // A person pushed to it and merged it.
    advance(&forge);
    forge.pull(&sha(48), Some(&merge));
    let log = passes(&rig, &api, 4);
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(deploy_writes(&rig), [open]);
    assert!(stuck::told_stuck(&rig).is_empty());
}

#[test]
fn with_no_free_files_every_config_change_waits() {
    let rig = Rig::new();
    let (_, _, _, api, _) = carrying(&rig, &[(PINS, None), (POLICY, None)]);
    settle(&rig, |text| {
        text.replace("config_free = [\"apps/example/policy/\"]\n", "")
    });
    let log = passes(&rig, &api, 3);
    has(&log, &format!("files not in config_free: {POLICY}"));
    assert_eq!(deploy_writes(&rig).len(), 1);
}

#[test]
fn a_person_merging_while_an_update_is_queued_goes_on_to_the_live_check() {
    let rig = Rig::new();
    let (forge, _, _, api, _) = carrying(&rig, &[(SHARED, None)]);
    passes(&rig, &api, 3);
    assert_eq!(listed(&rig)["state"], "waiting");
    // Main moves, and the update cm asks for is still queued.
    let merged = rig.path("merged");
    fs::rename(forge.0.join("after"), &merged).unwrap();
    forge.main_at(&sha(43));
    forge.compare(&sha(43), &sha(41), "behind");
    let update = |ended| deploy_run(503, "update", &sha(41), ended);
    forge.after().deploy_runs(&[update(None)]);
    let log = passes(&rig, &api, 2);
    has(&log, "waiting for the update run 503");
    assert_eq!(listed(&rig)["state"], "waiting");
    // The person merges, and the run finds no open pull request.
    fs::rename(&merged, forge.0.join("after")).unwrap();
    advance(&forge);
    forge.deploy_runs(&[update(Some("failure"))]);
    let log = passes(&rig, &api, 4);
    has(
        &log,
        "the update run 503 ended failure, with the config of config/z, and the pull request is merged",
    );
    has(&log, &format!("{REPO}: deployed v0.123.0"));
    assert_eq!(deploy_writes(&rig).len(), 2);
}

#[test]
fn an_open_run_that_fails_on_a_conflict_ends_the_deploy_and_is_told() {
    let rig = Rig::new();
    let (_, opened, _, api, _) = carrying(&rig, &[]);
    opened.deploy_runs(&[deploy_run(501, "open", &sha(40), Some("failure"))]);
    let log = passes(&rig, &api, 4);
    let line = format!(
        "{REPO}: the deploy of v0.123.0 failed: the open run 501 ended failure, with the config \
         of config/z"
    );
    has(&log, &line);
    assert_eq!(deploy_writes(&rig).len(), 1);
    let entry = listed(&rig);
    assert_eq!(
        (&entry["state"], &entry["what"]),
        (&json!("failed"), &json!(line))
    );
    stuck::watched_once(&rig, "config/z");
}

#[test]
fn a_release_whose_cards_name_nothing_is_dispatched_as_before() {
    for asked in [true, false] {
        let rig = Rig::new();
        let (_, _, merge) = ready(&rig);
        let (api, _) = serve_deploy(&rig, live(&merge));
        if asked {
            card_files(&rig, Some(NOTHING), Some(NOTHING));
        }
        let mut log = passes(&rig, &api, 1);
        assert_eq!(log.contains("names no owner_cards folder"), !asked, "{log}");
        // A deploy an older cm left in flight has none of the new keys.
        let mut kept = journal(&rig, "deploy");
        let flight = kept["dekopon"]["flight"].as_object_mut().unwrap();
        for key in ["carried", "pull", "waits"] {
            assert!(flight.remove(key).is_some(), "{key}");
        }
        write_journal(&rig, "deploy", &json!({"releases": kept}));
        // The files of its pull request are not read: the forge has no answer for them.
        log.push_str(&passes(&rig, &api, 4));
        has(&log, &format!("{REPO}: deployed v0.123.0"));
        assert_eq!(
            deploy_writes(&rig),
            [dispatch("open", &sha(40)), dispatch("merge", &sha(41))]
        );
    }
}

#[test]
fn boot_refuses_a_free_prefix_that_is_empty_or_an_exclusion() {
    let rig = Rig::new();
    Forge::new(&rig);
    let (api, _) = serve_deploy(&rig, live(&sha(42)));
    free(&rig);
    for bad in ["", "!apps/example/policy/"] {
        settle(&rig, |text| {
            let (before, rest) = text.split_once("config_free = ").unwrap();
            let (_, after) = rest.split_once('\n').unwrap();
            format!("{before}config_free = [\"apps/\", {bad:?}]\n{after}")
        });
        let why = boot_error(&rig, &api);
        assert!(
            why.contains("[release.dekopon.deploy]: config_free takes path prefixes"),
            "{why}"
        );
    }
}
