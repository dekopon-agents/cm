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

/// Only a branch that stays in `apps/example/policy/` merges by itself.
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

    /// The branch changes `files`, each with the name it had before, if another.
    fn changes(&self, files: &[(&str, Option<&str>)]) {
        let files: Vec<Value> = files
            .iter()
            .map(|(name, was)| match was {
                Some(was) => json!({"filename": name, "previous_filename": was}),
                None => json!({"filename": name}),
            })
            .collect();
        self.answer(
            &format!("repos/{DEPLOY}/compare/{}...{}", sha(40), sha(70)),
            json!({"files":files}),
        );
    }
}

fn with_config() -> String {
    expected(&sha(40), lines(false), &[sha(70)], None)
}

fn carrying(rig: &Rig, files: &[(&str, Option<&str>)]) -> (Forge, Forge, String, StandIn, Scene) {
    let (forge, merged, merge) = ready(rig);
    forge.branch("config/z");
    forge.changes(files);
    let (api, scene) = serve_deploy(rig, live(&merge));
    card_files(rig, Some(&naming("config/z")), Some(NOTHING));
    free(rig);
    (forge, merged, merge, api, scene)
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
fn a_named_run_cancels_the_deploy_card_fetch_and_leaves_no_private_ref() {
    let rig = Rig::new();
    let (_, _, _, api, _) = carrying(&rig, &[(POLICY, None)]);
    // Hold the fetch after Git has written the ref the loop must remove.
    let command = rig.git_wrapper(
        &api,
        r#"case " $* " in
    *"/ledger/work "*" fetch "*)
        "$CM_TEST_REAL_GIT" "$@" || exit 1
        echo $$ > "$HOME/fetching"
        sleep 10
        touch "$HOME/fetch-finished"
        exit 0 ;;
esac"#,
    );
    let runner = start_by(&rig, command);
    let pid = until(|| {
        fs::read_to_string(rig.path("home/fetching"))
            .ok()
            .filter(|s| !s.is_empty())
    });
    let refs = || sh(&rig.path("ledger/work"), &["for-each-ref", "refs/cm/tip/"]);
    assert!(!refs().is_empty());
    let owner = fs::File::create(rig.path("state/cm/demo/named.lock")).unwrap();
    owner.lock().unwrap();
    let passes = fs::File::open(rig.path("state/cm/demo/passes.lock")).unwrap();
    until(|| passes.try_lock().ok());
    assert!(!rig.path("home/fetch-finished").exists());
    assert!(!cleanup::alive(pid.trim()));
    assert_eq!(refs(), "");
    assert!(deploy_writes(&rig).is_empty());
    runner.stop();
}

#[test]
fn a_release_with_annotated_tags_ships_its_config() {
    let rig = Rig::new();
    let (forge, _, merge, api, _) = carrying(&rig, &[(POLICY, None)]);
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
    assert_eq!(deploy_writes(&rig), [with_config()]);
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
    let files = [(POLICY, None)];
    let (_, _, merge, api, scene) = carrying(&rig, &files);
    scene.argo.lock().unwrap().tree = tree(&new(), &old());
    let log = passes(&rig, &api, 4);
    has(&log, "waiting at step 3 (the pods)");
    let deploys = [with_config()];
    assert_eq!(deploy_writes(&rig), deploys);

    ends_in(&rig, 0);
    let back = rollback(&rig, &merge);
    passes(&rig, &api, 3);
    *scene.argo.lock().unwrap() = put_back(&back);
    // A rollback needs only the commit and its previous pins.
    let log = passes(&rig, &api, 4);
    has(
        &log,
        &format!("Rolled back to v0.122.0, merged as {back}: its live check passed."),
    );
    assert_eq!(deploy_writes(&rig)[1..], [dispatch_back(&merge)]);
}

#[test]
fn a_card_ship_landed_directly_brings_the_config_its_own_file_names() {
    let config = naming("config/z");
    for (text, open) in [
        (config.as_str(), with_config()),
        (NOTHING, dispatch(&sha(40))),
    ] {
        let rig = Rig::new();
        let (forge, _, merge) = ready(&rig);
        forge.branch("config/z");
        forge.changes(&[]);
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
    forge.changes(&[]);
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
    assert_eq!(deploy_writes(&rig)[0], with_config());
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
    let (forge, _, _, api, _) = carrying(&rig, &[(POLICY, None)]);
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
    let (forge, merged, merge, api, scene) = carrying(&rig, &[(POLICY, Some(SHARED))]);
    passes(&rig, &api, 1);
    let waiting = stuck::status(&rig)["releases"].clone();
    let entry = listed(&rig);
    let what = entry["what"].as_str().unwrap();
    assert_eq!(entry["state"], "waiting");
    assert!(
        what.contains(SHARED)
            && what.contains("gh workflow run")
            && what.contains(&sha(70))
            && what.contains(&sha(40)),
        "{what}"
    );
    stuck::watched_once(&rig, SHARED);
    let later = sha(41);
    forge.main_at(&later);
    forge.parent_of(&later, &sha(40));
    forge.pins_at(&later, &pins(true));
    forge.answer(
        &format!("repos/{DEPLOY}/compare/{later}...{}", sha(70)),
        json!({"files":[{"filename":POLICY,"previous_filename":SHARED}]}),
    );
    passes(&rig, &api, 3);
    assert_eq!(stuck::status(&rig)["releases"], waiting);
    assert!(deploy_writes(&rig).is_empty());
    let branch = what
        .split("branch='")
        .nth(1)
        .unwrap()
        .split('\'')
        .next()
        .unwrap();
    assert_eq!(
        what.split_once("then run ").unwrap().1.replace('\'', ""),
        format!("gh {}", with_config())
    );
    merged.deploy_runs(&[run(
        502,
        &format!("deploy {branch} ship {later}"),
        Some("success"),
        1,
    )]);
    merged.squash(&merge, &later, 502, unix_now());
    advance(&forge);
    scene.argo.lock().unwrap().tree = tree(&old(), &old());
    passes(&rig, &api, 2);
    assert_eq!(stuck::status(&rig)["releases"], waiting);
    ends_in(&rig, 0);
    passes(&rig, &api, 2);
    assert_eq!(deploy_writes(&rig), [dispatch_back(&merge)]);
}

#[test]
fn config_cannot_touch_a_pin_even_when_free() {
    let rig = Rig::new();
    let (forge, _, _, api, _) = carrying(&rig, &[(SHARED, None)]);
    passes(&rig, &api, 1);
    assert_eq!(listed(&rig)["state"], "waiting");
    forge.changes(&[(POLICY, Some(PINS))]);
    settle(&rig, |text| {
        text.replace("apps/example/policy/", "apps/example/")
    });
    let log = passes(&rig, &api, 2);
    has(&log, &format!("remove the change to pin file {PINS}"));
    assert!(deploy_writes(&rig).is_empty());
    assert!(!log.contains("gh workflow run"));
    assert!(stuck::told_stuck(&rig).is_empty());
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
        log.push_str(&passes(&rig, &api, 4));
        has(&log, &format!("{REPO}: deployed v0.123.0"));
        assert_eq!(deploy_writes(&rig), [dispatch(&sha(40))]);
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

#[test]
fn the_oldest_release_ships_first_and_settings_always_ship_alone() {
    for free in [true, false] {
        let rig = Rig::new();
        let file = if free { POLICY } else { SHARED };
        let (forge, merged, merge, api, _) = carrying(&rig, &[(file, None)]);
        beside(&rig, &forge, BOTH);
        let plugins = weather(BOTH, false);
        // The workflow resolves no branch names, even if the ref moves.
        merged.answer(
            &format!("repos/{DEPLOY}/git/ref/heads/config/z"),
            json!({"ref":"refs/heads/config/z","object":{"sha":sha(71),"type":"commit"}}),
        );
        if !free {
            merged.pins_at(&merge, &(pins(true) + &plugins.join("\n")));
            merged.answer(
                &format!("repos/{DEPLOY}/compare/{merge}...{}", sha(71)),
                json!({"files":[{"filename":SHARED}]}),
            );
        }
        let log = passes(&rig, &api, 6);
        if free {
            assert_eq!(
                deploy_writes(&rig),
                [with_config(), expected(&merge, plugins, &[], None)],
                "{log}"
            );
        } else {
            assert_eq!(
                deploy_writes(&rig),
                [expected(&sha(40), plugins, &[], None)],
                "{log}"
            );
            assert_eq!(listed(&rig)["state"], "waiting");
            assert!(listed(&rig)["what"].as_str().unwrap().contains(&sha(71)));
        }
    }
}

#[test]
fn a_full_page_of_changes_needs_review_even_when_every_listed_path_is_free() {
    let rig = Rig::new();
    let (_, _, _, api, _) = carrying(&rig, &[(POLICY, None); 300]);
    passes(&rig, &api, 2);
    assert!(deploy_writes(&rig).is_empty());
    let review = listed(&rig);
    let what = review["what"].as_str().unwrap();
    assert!(
        what.contains("300 files") && what.contains("gh workflow run") && what.contains(&sha(70))
    );
}

#[test]
fn older_plugins_ship_before_a_release_with_settings() {
    let rig = Rig::new();
    let (forge, _, _, api, _) = carrying(&rig, &[(POLICY, None)]);
    beside(&rig, &forge, BOTH);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace("enabled = true", "enabled = false"));
    passes(&rig, &api, 1);
    let mut released = journal(&rig, "release");
    released["rain"]["ended"][0]["at"] = json!(unix_now() - 60);
    write_journal(&rig, "release", &json!({"releases":released}));
    rig.settings(&text);
    let log = passes(&rig, &api, 1);
    assert_eq!(
        deploy_writes(&rig),
        [expected(&sha(40), weather(BOTH, false), &[], None)],
        "{log}"
    );
}

#[test]
fn separate_groups_do_not_retry_each_other_or_lose_a_rerun() {
    for conclusion in ["failure", "success"] {
        let rig = Rig::new();
        let (forge, merged, merge, api, _) = carrying(&rig, &[(POLICY, None)]);
        beside(&rig, &forge, BOTH);
        let dispatches = [
            with_config(),
            expected(&sha(40), weather(BOTH, false), &[], None),
        ];
        let [settings, plugins] = dispatches.each_ref().map(|write| {
            let branch = write
                .split_once("branch=")
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap();
            format!("deploy {branch} ship {}", sha(40))
        });
        let first = run(502, &settings, Some(conclusion), 1);
        merged.main_at(&sha(40));
        merged.deploy_runs(std::slice::from_ref(&first));
        merged
            .after()
            .deploy_runs(&[run(503, &plugins, Some("failure"), 1), first]);
        passes(&rig, &api, 7);
        passes(&rig, &api, 2);
        assert_eq!(deploy_writes(&rig), dispatches, "{conclusion}");
        forge.main_at(&merge);
        forge.probe(&merge, "failure");
        // The settings run has fallen off the first page by the time it is rerun.
        forge.deploy_runs(&[run(503, &plugins, Some("failure"), 1)]);
        forge.answer(
            &format!("repos/{DEPLOY}/actions/runs/502"),
            run(502, &settings, Some("success"), 2),
        );
        passes(&rig, &api, 2);
        assert_eq!(
            deploy_writes(&rig)[2..],
            [dispatch_back(&merge)],
            "{conclusion}"
        );
    }
}

#[test]
fn a_review_survives_an_unreadable_checkout_and_client() {
    let rig = Rig::new();
    let (forge, _, _, api, _) = carrying(&rig, &[(SHARED, None)]);
    wait_for_client(&rig, &forge);
    client_released(&rig, &forge, "0.32.0", &["/v1/old"]);
    passes(&rig, &api, 1);
    let review = || {
        stuck::status(&rig)["releases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["state"] == "waiting")
            .cloned()
    };
    let waiting = review().unwrap();
    let refused = forge.file(
        &format!("repos/{OTHER}/contents/{DOCUMENT}?ref=client-0.32.0"),
        "error",
    );
    fs::write(&refused, "HTTP 503: busy").unwrap();
    has(&passes(&rig, &api, 1), "HTTP 503");
    assert_eq!(review().as_ref(), Some(&waiting));
    fs::remove_file(refused).unwrap();
    fs::rename(rig.path("ledger"), rig.path("unavailable")).unwrap();
    has(&passes(&rig, &api, 1), "cannot be read");
    assert_eq!(review().as_ref(), Some(&waiting));
    fs::rename(rig.path("unavailable"), rig.path("ledger")).unwrap();
    passes(&rig, &api, 1);
    assert_eq!(review(), Some(waiting));
}

#[test]
fn stopping_during_another_release_read_keeps_the_review() {
    let rig = Rig::new();
    let (forge, _, _, api, _) = carrying(&rig, &[(SHARED, None)]);
    passes(&rig, &api, 1);
    let waiting = stuck::status(&rig)["releases"].clone();
    assert_eq!(listed(&rig)["state"], "waiting");
    settle(&rig, |text| {
        format!(
            "{text}\n[release.weather]\nrepository = \"{REPO}\"\nevery = 1\nworkflow = \"weather.yml\"\nfloor = \"weather-floor\"\ntag_prefix = \"weather-\"\njobs = [\"build\"]\ncard_prefix = \"weather/\"\n"
        )
    });
    let hold = forge.hold(&runs_path(REPO).replace("release.yml", "weather.yml"));
    let runner = start(&rig, &api);
    hold.entered();
    runner.interrupt();
    hold.release();
    runner.finish();
    assert_eq!(stuck::status(&rig)["releases"], waiting);
}
