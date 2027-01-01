//! A single row and pin file for the plugins listed in the lane table.

use super::*;

const EACH: &str = r#"
[release-each.plugin]
repositories = "acme/plugin-*"
every = 1
workflow = "release.yml"
tag_prefix = "v"
card_prefix = "card/"
jobs = ["verify"]

[release-each.plugin.deploy]
enabled = true
repository = "example-org/example-deploy"
workflow = "deploy.yml"
file = "apps/example/pins.yaml"
branch = "pins/plugin-{name}-{core}"
lines = ["- source: registry.example/acme/plugin-{name}@{digest} # {core}"]
image = "registry.example/acme/plugin-{name}:{core}"
render_check = "render"
argo_url = "https://argo.example.net"
argo_token_file = "argo-token"
argo_apps = ["parent", "plugins"]
no_pod = true
"#;

fn written(row: &str, name: &str) -> String {
    EACH.replace("release-each.plugin", &format!("release.{row}"))
        .replace("repositories", "repository")
        .replace('*', name)
        .replace("{name}", name)
}

fn settings(rig: &Rig, rows: &str) {
    rig.settings(
        &(default_harnesses()
            + &rig.lane_settings("build", "")
            + &rig.lane_settings("more", "")
            + rows),
    );
}

fn list(rig: &Rig, names: &[&str]) {
    rig.lane_table(
        &[
            ("build", "codex-exec", "model-a", "high"),
            ("more", "codex-exec", "model-a", "high"),
        ],
        &[],
    );
    let lanes = fs::read_to_string(rig.path(LANES)).unwrap();
    let repos: Vec<_> = names
        .iter()
        .map(|name| format!("acme/plugin-{name}"))
        .collect();
    let lanes = lanes
        .replace(
            "name = \"build\"",
            &format!("name = \"build\", repos = {repos:?}"),
        )
        .replace(
            "name = \"more\"",
            &format!(
                "name = \"more\", repos = [\"ACME/PLUGIN-{}\", \"acme/other\"]",
                names[0]
            ),
        );
    fs::write(rig.path(LANES), lanes).unwrap();
}

fn pin(name: &str) -> String {
    format!(
        "  - source: registry.example/acme/plugin-{name}@{} # 0.122.0\n",
        old()
    )
}

pub(in super::super) fn plugins(rig: &Rig, names: &[&str]) -> Forge {
    let (forge, _) = published(rig, 1, &[("verify", Some("success"))]);
    list(rig, names);
    settings(rig, EACH);
    for entry in fs::read_dir(&forge.0).unwrap() {
        let entry = entry.unwrap();
        let file = entry.file_name().into_string().unwrap();
        if file.contains("example-org_example-app") || file.contains("example-org-example-app") {
            for name in names {
                let file = file
                    .replace("example-org", "acme")
                    .replace("example-app", &format!("plugin-{name}"));
                fs::copy(entry.path(), forge.0.join(file)).unwrap();
            }
        }
    }
    for name in names {
        let repo = format!("acme/plugin-{name}");
        forge.answer(&format!("repos/{repo}/releases/tags/v0.123.0"),
            json!({"body":format!("## Container images\n- `registry.example/{repo}:0.123.0@{}`\n", new())}));
    }
    forge.main_at(&sha(40));
    forge.deploy_runs(&[]);
    forge
}

fn check(rig: &Rig, api: &StandIn) -> String {
    let out = rig.run_with_args(rig.cmd(api), "60", &["--check"]).finish();
    text(&out).0
}

#[test]
fn editing_the_pattern_threshold_publishes_on_the_next_pass() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind"]);
    let repo = "acme/plugin-wind";
    forge.answer(&runs_path(repo), json!({"workflow_runs":[]}));
    forge.history_for(
        repo,
        "",
        &sha(20),
        line(
            &[(sha(21), "card/demo/new"), (sha(20), "released")],
            &sha(19),
        ),
        None,
    );
    let row = EACH.split_once("[release-each.plugin.deploy]").unwrap().0;
    let row = format!("{row}bump = \"patch\"\n");
    settings(&rig, &row.replace("every = 1", "every = 2"));
    minute_passes(&rig, 2, |pass, _, calls| {
        assert!(!calls.contains("/contents/"));
        if pass == 1 {
            assert!(writes(&rig).is_empty());
            settings(&rig, &row);
        } else {
            assert_eq!(
                writes(&rig),
                [format!(
                    "workflow run release.yml -R {repo} --ref main -f sha={} -f version=0.123.1 -f publish_commit=now",
                    sha(21)
                )],
                "{calls}"
            );
        }
    });
}

const SUN: &str = "acme/plugin-sun";
const SUN_TAGS: &str = "repos/acme/plugin-sun/git/matching-refs/tags/v";

fn sun_history(forge: &Forge, branches: &[&'static str]) {
    let mut nodes = line(&merges(0, branches), "");
    nodes.last_mut().unwrap()["parents"]["nodes"] = json!([]);
    forge.history_for(SUN, "", &sha(1), nodes, None);
}

fn sun(rig: &Rig, every: u32, extra: &str) -> Forge {
    let forge = Forge::new(rig);
    list(rig, &["sun"]);
    let row = EACH.split_once("[release-each.plugin.deploy]").unwrap().0;
    let row = row.replace("every = 1", &format!("every = {every}"));
    settings(rig, &format!("{row}webhook_file = \"hook-url\"\n{extra}\n"));
    forge.answer(&runs_path(SUN), json!({"workflow_runs":[]}));
    forge.answer(SUN_TAGS, json!([[]]));
    word::publications(&forge, SUN, json!([]));
    sun_history(&forge, &["card/demo/first"]);
    forge
}

fn sun_publish(forge: &Forge, conclusion: Option<&str>) {
    let publish = run(
        801,
        &format!("Release v0.1.0 publish {}", sha(1)),
        conclusion,
        1,
    );
    forge.answer(&runs_path(SUN), json!({"workflow_runs":[publish]}));
}

fn sun_tag(forge: &Forge, version: &str) {
    forge.answer(
        SUN_TAGS,
        json!([[{
            "ref":format!("refs/tags/v{version}"), "object":{"sha":sha(30),"type":"commit"}
        }]]),
    );
}

fn sun_cut(commit: u32, version: &str) -> String {
    cut(&sha(commit), version, None).replace(REPO, SUN)
}

#[test]
fn first_release_survives_restart_and_hands_off_to_the_first_tag() {
    let rig = Rig::new();
    let forge = sun(&rig, 1, r#"bump = "minor""#);
    let api = serve(&rig, vec![]);
    let write = forge.hold("write");
    let runner = start(&rig, &api);
    write.entered();
    assert!(journal(&rig, "release")["sun"]["pending"].is_object());
    runner.signal("KILL");
    write.release();
    assert!(!runner.output().status.success());
    assert_eq!(writes(&rig), [sun_cut(1, "0.1.0")]);
    has_line(&one_pass(&rig, &api), "the forge does not show it yet");
    sun_publish(&forge, None);
    has_line(
        &one_pass(&rig, &api),
        "waiting for the publish run 801 of 0.1.0",
    );
    sun_publish(&forge, Some("success"));
    sun_tag(&forge, "0.1.0");
    forge.answer(
        &format!("repos/{SUN}/actions/runs?branch=v0.1.0&per_page=100"),
        json!({"workflow_runs":[run(900, "build", None, 1)]}),
    );
    let jobs = format!("repos/{SUN}/actions/runs/900/jobs?per_page=100");
    forge.answer(
        &jobs,
        json!([{"jobs":[{"name":"verify","conclusion":null}]}]),
    );
    has_line(&one_pass(&rig, &api), "waiting for verify");
    assert!(told(&api).is_empty());
    forge.answer(
        &jobs,
        json!([{"jobs":[{"name":"verify","conclusion":"success"}]}]),
    );
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig), [sun_cut(1, "0.1.0")]);
    assert_eq!(
        told(&api),
        [format!("{SUN}: released v0.1.0 from {}", sha(1))]
    );
    sun_history(&forge, &["card/demo/second", "card/demo/first"]);
    passes(&rig, &api, 2);
    assert_eq!(writes(&rig), [sun_cut(1, "0.1.0"), sun_cut(2, "0.2.0")]);
    assert_eq!(told(&api).len(), 1);
}

#[test]
fn first_release_selects_the_matching_commit_and_waits_after_an_untagged_run() {
    let rig = Rig::new();
    let forge = sun(&rig, 1, "paths = [\"src/\"]\nbump = \"patch\"");
    let files = |commit, path| {
        forge.answer(
            &format!("repos/{SUN}/commits/{}?per_page=100", sha(commit)),
            json!([{"files":[{"filename":path}]}]),
        )
    };
    files(1, "src/lib.rs");
    files(2, "docs/guide.md");
    files(3, "src/main.rs");
    sun_history(&forge, &["card/demo/docs", "card/demo/first"]);
    let api = serve(&rig, vec![]);
    let log = one_pass(&rig, &api);
    assert_eq!(writes(&rig), [sun_cut(1, "0.1.0")], "{log}");
    sun_publish(&forge, Some("success"));
    has_line(
        &passes(&rig, &api, 2),
        "made no tag; waiting for a newer source",
    );
    assert_eq!(writes(&rig), [sun_cut(1, "0.1.0")]);
    assert!(told(&api).is_empty());
    sun_history(
        &forge,
        &["card/demo/new", "card/demo/docs", "card/demo/first"],
    );
    one_pass(&rig, &api);
    assert_eq!(writes(&rig), [sun_cut(1, "0.1.0"), sun_cut(3, "0.1.0")]);
}

#[test]
fn first_release_counts_only_eligible_changes_through_the_root() {
    let rig = Rig::new();
    let forge = sun(&rig, 2, "also_counts = [\"deps/\"]");
    let mut nodes = line(&merges(1, &["manual", "card/demo/reverted"]), &sha(1));
    nodes[0]["message"] = json!(format!("Undo\n\nThis reverts commit {}.", sha(2)));
    forge.history_for(SUN, "", &sha(1), nodes, Some("older"));
    let mut root = line(&[(sha(1), "deps/update")], "");
    root[0]["parents"]["nodes"] = json!([]);
    forge.history_for(SUN, "-older", &sha(1), root, None);
    let api = serve(&rig, vec![]);
    has_line(&one_pass(&rig, &api), "1 of 2 card merges");
    assert!(writes(&rig).is_empty());

    let forge = sun(&rig, 1, "paths = [\"!docs/\"]\nbump = \"minor\"");
    forge.answer(
        &format!("repos/{SUN}/commits/{}?per_page=100", sha(1)),
        json!([{"files":[{"filename":"docs/guide.md"}]}]),
    );
    has_line(&one_pass(&rig, &api), "0 of 1 card merges");
    assert!(writes(&rig).is_empty());
}

#[test]
fn first_release_yields_to_a_tag_or_publish_that_appears_during_counting() {
    for tag in [true, false] {
        let rig = Rig::new();
        let forge = sun(&rig, 1, r#"bump = "minor""#);
        let counting = forge.hold(&history_path(SUN));
        let api = serve(&rig, vec![]);
        let runner = rig.run(&api, "60");
        counting.entered();
        if tag {
            sun_tag(&forge, "0.1.0");
        } else {
            sun_publish(&forge, None);
        }
        counting.release();
        calls(&api, LOOP, 1);
        let log = text(&runner.stop()).1;
        assert!(writes(&rig).is_empty(), "{log}");
        assert!(told(&api).is_empty());
        has_line(
            &log,
            if tag {
                "0 of 1 card merges since v0.1.0"
            } else {
                "waiting for the publish run 801"
            },
        );
    }
}

#[test]
fn first_release_keeps_an_untagged_run_missing_from_the_refresh() {
    let rig = Rig::new();
    let forge = sun(&rig, 1, r#"bump = "minor""#);
    let api = serve(&rig, vec![]);
    one_pass(&rig, &api);
    assert_eq!(writes(&rig), [sun_cut(1, "0.1.0")]);
    sun_publish(&forge, Some("success"));
    let counting = forge.hold(&history_path(SUN));
    let runner = rig.run(&api, "60");
    counting.entered();
    forge.answer(&runs_path(SUN), json!({"workflow_runs":[]}));
    counting.release();
    calls(&api, LOOP, 2);
    let log = text(&runner.stop()).1;
    assert_eq!(writes(&rig), [sun_cut(1, "0.1.0")], "{log}");
    has_line(&log, "made no tag; waiting for a newer source");
}

#[test]
fn first_release_waits_for_the_tags_of_an_existing_publication() {
    let rig = Rig::new();
    let forge = sun(&rig, 1, r#"bump = "minor""#);
    sun_history(&forge, &["card/demo/new", "card/demo/released"]);
    let api = serve(&rig, vec![]);
    fs::write(
        forge.file(&word::publication_path(SUN), "error"),
        "release list unavailable",
    )
    .unwrap();
    has_line(&one_pass(&rig, &api), "release list unavailable");
    assert!(writes(&rig).is_empty());
    fs::remove_file(forge.file(&word::publication_path(SUN), "error")).unwrap();
    word::publications(&forge, SUN, json!([{"tagName":"v1.2.0","isDraft":false}]));
    has_line(&one_pass(&rig, &api), "no tag vX.Y.Z");
    assert!(writes(&rig).is_empty());
    sun_tag(&forge, "1.2.0");
    one_pass(&rig, &api);
    assert_eq!(writes(&rig), [sun_cut(2, "1.3.0")]);
}

#[test]
fn first_release_waits_for_the_git_tag_of_a_registry_publication() {
    let registry = StandIn::start(|req, n| {
        assert_eq!(req.path, "/v2/acme/plugin-sun/tags/list");
        match n {
            0 => (200, json!({"tags":["latest", "v0.1.0"]}).to_string()),
            _ => (503, "offline".into()),
        }
    });
    let rig = Rig::new();
    let forge = sun(
        &rig,
        1,
        &format!(
            "bump = \"minor\"\nregistry = \"{}/v2/acme/plugin-{{name}}\"",
            registry.url
        ),
    );
    sun_history(&forge, &["card/demo/new", "card/demo/released"]);
    let api = serve(&rig, vec![]);
    let log = one_pass(&rig, &api);
    assert!(writes(&rig).is_empty(), "{log}");
    has_line(&log, "no tag vX.Y.Z");
    has_line(&one_pass(&rig, &api), "registry answered HTTP 503");
    assert!(writes(&rig).is_empty());
    sun_tag(&forge, "0.1.0");
    one_pass(&rig, &api);
    assert_eq!(writes(&rig), [sun_cut(2, "0.2.0")]);
}

#[test]
fn three_plugins_release_in_order_and_a_fourth_counts_its_first_merges() {
    let rig = Rig::new();
    let names = ["wind", "rain", "snow"];
    let forge = plugins(&rig, &names);
    forge.pins_at(&sha(40), &names.map(pin).concat());
    let api = serve(&rig, vec![]);
    let first = check(&rig, &api);
    assert!(first.contains("release rows: rain, snow, wind"), "{first}");
    assert!(!first.contains("warning"), "{first}");
    fs::rename(rig.path("home/gh-calls"), rig.path("check-calls")).unwrap();
    let four = ["wind", "rain", "snow", "sun"];
    forge.answer(&runs_path(SUN), json!({"workflow_runs":[]}));
    forge.answer(SUN_TAGS, json!([[]]));
    word::publications(&forge, SUN, json!([]));
    sun_history(&forge, &["manual"]);
    let log = minute_passes(&rig, 2, |pass, report, calls| {
        let rows = report["releases"].as_array().unwrap();
        assert_eq!(calls.matches("/contents/apps/example/pins.yaml").count(), 1);
        if pass == 1 {
            assert_eq!(rows.len(), 3);
            list(&rig, &four);
        } else {
            assert_eq!(rows.len(), 4);
            assert_eq!(rows[2]["name"], "sun");
            assert!(
                rows[2]["stands"]
                    .as_str()
                    .unwrap()
                    .contains("0 of 1 card merges")
            );
            assert_eq!(rows[2]["needs_somebody"], false);
        }
    });
    let writes = deploy_writes(&rig);
    assert_eq!(writes.len(), 1, "{log}");
    let write = &writes[0];
    for name in ["rain", "snow", "wind"] {
        has_line(&log, &format!("acme/plugin-{name}: released v0.123.0"));
        assert!(
            write.contains(&format!("plugin-{name}@{} # 0.123.0", new())),
            "{write}"
        );
        assert!(write.contains(&format!("expected_head={}", sha(40))));
    }
    assert!(check(&rig, &api).contains("release rows: rain, snow, sun, wind"));
    one_pass(&rig, &api);
    assert_eq!(deploy_writes(&rig), writes);
}

#[test]
fn a_written_exception_wins_by_repository_and_a_completely_uncovered_pin_is_named() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind", "rain", "fog"]);
    forge.pins_at(
        &sha(40),
        &(pin("wind") + &pin("rain") + &pin("fog") + &pin("hail") + "other: sunny\n"),
    );
    let off = written("held", "rain").replace("enabled = true", "enabled = false");
    settings(&rig, &format!("{EACH}{off}{}", written("mist", "fog")));
    let api = serve(&rig, vec![]);
    let checked = check(&rig, &api);
    assert!(
        checked.contains("release rows: held, mist, wind"),
        "{checked}"
    );
    assert!(
        checked.contains("pins hail but no cm deploy row covers it"),
        "{checked}"
    );
    assert!(!checked.contains("pins fog") && !checked.contains("pins wind"));
    assert!(api.requests().is_empty());
    assert!(writes(&rig).is_empty());
    assert!(!rig.path("state/cm/demo/release.json").exists());
    let log = one_pass(&rig, &api);
    has_line(&log, "acme/plugin-rain: released v0.123.0");
    assert_eq!(
        journal(&rig, "release")["held"]["ended"][0]["tags"],
        json!(["v0.123.0"])
    );
    assert_eq!(deploy_writes(&rig).len(), 1);
    assert!(
        deploy_writes(&rig)
            .iter()
            .all(|w| !w.contains("plugin-rain"))
    );
    let word = word::said(&api);
    assert!(word[0]["releases"].as_array().unwrap().iter().any(|row| {
        row["stands"]
            .as_str()
            .unwrap()
            .contains("pins hail but no cm deploy row covers it")
    }));
}

#[test]
fn a_drain_keeps_pin_warnings_until_the_next_inspection() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind"]);
    forge.pins_at(&sha(40), &pin("hail"));
    let api = serve(&rig, vec![]);
    let mut command = rig.cmd(&api);
    command.env("CM_TEST_AGAIN_SECONDS", "0");
    let runner = start_by(&rig, command);
    calls(&api, FACTS, 2);
    runner.signal("TERM");
    runner.finish();
    let reports = word::said(&api);
    assert!(reports.len() >= 2);
    for report in reports {
        assert!(
            report
                .to_string()
                .contains("pins hail but no cm deploy row covers it"),
            "{report}"
        );
    }
}

#[test]
fn an_absent_pin_leaves_the_newest_release_for_the_pass_that_finds_it() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind"]);
    forge.pins_at(&sha(40), &pin("windy"));
    minute_passes(&rig, 2, |pass, report, _| {
        let rows = report["releases"].as_array().unwrap();
        let row = &rows[0];
        assert_eq!(row["newest"], "0.123.0");
        if pass == 1 {
            assert_eq!(row["stands"], "not installed in apps/example/pins.yaml");
            assert_eq!(row["needs_somebody"], false);
            assert!(!rig.path("state/cm/demo/deploy.json").exists());
            assert!(writes(&rig).is_empty());
            forge.main_at(&sha(41));
            forge.pins_at(&sha(41), &pin("wind"));
        } else {
            assert_eq!(rows.len(), 1);
            let writes = deploy_writes(&rig);
            assert_eq!(writes.len(), 1);
            assert!(writes[0].contains("plugin-wind@"));
            assert!(writes[0].contains(&format!("expected_head={}", sha(41))));
        }
    });
}

#[test]
fn an_unreadable_pin_file_warns_without_refusing_an_upgrade_or_consuming_a_deploy() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind"]);
    let api = serve(&rig, vec![]);
    let checked = check(&rig, &api);
    assert!(
        checked.contains("cannot read") && checked.contains("HTTP 404"),
        "{checked}"
    );
    let log = one_pass(&rig, &api);
    has_line(&log, "acme/plugin-wind: released v0.123.0");
    has(&log, "cannot read");
    assert!(!log.contains("not installed"));
    assert!(writes(&rig).is_empty());
    forge.pins_at(&sha(40), &pin("wind"));
    passes(&rig, &api, 1);
    assert_eq!(deploy_writes(&rig).len(), 1);

    forge.slow(&format!("repos/{DEPLOY}/git/ref/heads/main"), 12);
    let out = rig
        .run_with_args(rig.cmd(&api), "60", &["--check", "--refresh-from-brew"])
        .finish();
    let checked = text(&out).0;
    assert!(checked.contains("timed out"), "{checked}");
}

#[test]
fn changing_from_a_written_row_keeps_both_journals_and_the_name_owner() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind"]);
    let api = serve(&rig, vec![]);
    settings(&rig, &written("wind", "wind"));
    assert!(!check(&rig, &api).contains("release rows"));
    assert!(!rig.path("home/gh-calls").exists());
    one_pass(&rig, &api);
    let release = journal(&rig, "release");
    let deploy = journal(&rig, "deploy");
    forge.pins_at(&sha(40), &pin("wind"));
    settings(&rig, EACH);
    passes(&rig, &api, 1);
    assert_eq!(journal(&rig, "release"), release);
    assert_eq!(journal(&rig, "deploy"), deploy);
    assert_eq!(deploy_writes(&rig).len(), 1);
    let lanes = fs::read_to_string(rig.path(LANES)).unwrap();
    fs::write(
        rig.path(LANES),
        lanes.to_lowercase().replace("acme/", "other/"),
    )
    .unwrap();
    settings(&rig, &EACH.replace("acme/", "other/"));
    let why = boot_error(&rig, &api);
    assert!(
        why.contains("wind already belongs to acme/plugin-wind"),
        "{why}"
    );
}

#[test]
fn startup_and_check_name_all_bad_patterns_and_collisions_together() {
    let rig = Rig::new();
    list(&rig, &["wind"]);
    let template = EACH.split_once("[release-each.plugin.deploy]").unwrap().0;
    let mut rows = template.to_owned();
    for (key, pattern) in [
        ("none", "acme/missing-*"),
        ("fixed", "acme/plugin-wind"),
        ("many", "acme/*-*"),
        ("overlap", "acme/*-wind"),
    ] {
        rows.push_str(
            &template
                .replace(".plugin]", &format!(".{key}]"))
                .replace("acme/plugin-*", pattern),
        );
    }
    rows.push_str(&written("wind", "other"));
    rows.push_str("\n[release-each.empty]\n[release-each.wrong]\nrepositories = []\n");
    rows.push_str(
        &template
            .replace(".plugin]", ".unknown]")
            .replace("acme/plugin-*", "acme/other*"),
    );
    rows.push_str("typo = true\n");
    settings(&rig, &rows);
    let api = serve(&rig, vec![]);
    let out = rig
        .run_with_args(rig.cmd(&api), "60", &["--check"])
        .output();
    assert!(!out.status.success());
    for why in [text(&out).1, boot_error(&rig, &api)] {
        for detail in [
            "[release-each.none]",
            "matches no repository",
            "[release-each.fixed]",
            "[release-each.many]",
            "exactly one",
            "[release-each.plugin]",
            "[release-each.overlap]",
            "both match acme/plugin-wind",
            "reuse release name",
            "[release-each.empty]",
            "[release-each.wrong]",
            "[release-each.unknown]",
            "typo",
        ] {
            assert!(why.contains(detail), "missing {detail} in {why}");
        }
    }
}

#[test]
fn a_hyphenated_pin_neither_installs_its_prefix_nor_hides_the_warning() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind", "wind-speed"]);
    list(&rig, &["wind"]);
    settings(
        &rig,
        &EACH.replace(
            "- source: registry.example/acme/plugin-{name}@{digest} # {core}",
            "image: reg.example/plugin:{name}-{core}@{digest}",
        ),
    );
    forge.pins_at(
        &sha(40),
        &format!("image: reg.example/plugin:wind-speed-1.0.0@{}\n", old()),
    );
    let api = serve(&rig, vec![]);
    let warning = "pins wind-speed but no cm deploy row covers it";
    let checked = check(&rig, &api);
    one_pass(&rig, &api);
    let reports = word::said(&api);
    let rows = &reports[0]["releases"];
    assert_eq!(rows[0]["stands"], "not installed in apps/example/pins.yaml");
    assert!(deploy_writes(&rig).is_empty());
    assert!(checked.contains(warning), "{checked}");
    assert!(
        rows[1]["stands"].as_str().unwrap().contains(warning),
        "{rows}"
    );

    list(&rig, &["wind", "wind-speed"]);
    assert!(!check(&rig, &api).contains("warning"));
    passes(&rig, &api, 1);
    let writes = deploy_writes(&rig);
    assert_eq!(writes.len(), 1);
    assert!(writes[0].contains("plugin:wind-speed-0.123.0@"));
}

fn deployed_wind(rig: &Rig, tag: &str) {
    fs::create_dir_all(rig.path("state/cm/demo")).unwrap();
    let kept = json!({"releases": {"wind": {"flight": null, "ended": [
        {"tag": tag, "untold": null, "passed": {"digest": new()}}
    ]}}});
    fs::write(rig.path("state/cm/demo/deploy.json"), kept.to_string()).unwrap();
}

#[test]
fn removing_a_pin_after_deploy_hides_live_on_restart_and_keeps_the_ended_tag() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind"]);
    deployed_wind(&rig, "v0.123.0");
    let before = journal(&rig, "deploy");
    forge.pins_at(
        &sha(40),
        &pin("wind")
            .replace("0.122.0", "0.123.0")
            .replace(&old(), &new()),
    );
    let api = serve(&rig, vec![]);
    one_pass(&rig, &api);
    assert_eq!(word::said(&api)[0]["releases"][0]["live"], "0.123.0");

    forge.main_at(&sha(41));
    forge.pins_at(&sha(41), "other: sunny\n");
    let restarted = serve(&rig, vec![]);
    one_pass(&rig, &restarted);
    let reports = word::said(&restarted);
    let row = &reports[0]["releases"][0];
    assert_eq!(row["stands"], "not installed in apps/example/pins.yaml");
    assert_eq!(row["needs_somebody"], false);
    assert_eq!(row.get("live"), None);

    forge.main_at(&sha(42));
    forge.pins_at(&sha(42), &pin("wind"));
    passes(&rig, &restarted, 1);
    assert!(deploy_writes(&rig).is_empty());
    assert_eq!(journal(&rig, "deploy"), before);
}

#[test]
fn an_absent_pin_with_a_new_release_does_not_report_the_old_deploy_as_live() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind"]);
    deployed_wind(&rig, "v0.122.0");
    forge.pins_at(&sha(40), "other: sunny\n");
    let api = serve(&rig, vec![]);
    one_pass(&rig, &api);
    let reports = word::said(&api);
    let row = &reports[0]["releases"][0];
    assert_eq!(row["newest"], "0.123.0");
    assert_eq!(row["stands"], "not installed in apps/example/pins.yaml");
    assert_eq!(row.get("live"), None);
    assert!(deploy_writes(&rig).is_empty());
}

#[test]
fn a_missing_workflow_waits_only_while_the_repository_has_no_tag() {
    let rig = Rig::new();
    let forge = plugins(&rig, &["wind"]);
    forge.pins_at(&sha(40), &pin("wind"));
    let repo = "acme/plugin-wind";
    fs::write(
        forge.file(&runs_path(repo), "error"),
        "gh: Not Found (HTTP 404)",
    )
    .unwrap();
    let tags = format!("repos/{repo}/git/matching-refs/tags/v");
    forge.answer(&tags, json!([[]]));
    minute_passes(&rig, 2, |pass, report, _| {
        let row = &report["releases"][0];
        let stands = row["stands"].as_str().unwrap();
        if pass == 1 {
            assert_eq!(stands, "waiting for its first release");
            forge.answer(
                &tags,
                json!([[{"ref":"refs/tags/v1.0.0", "object": {"sha":sha(20), "type":"commit"}}]]),
            );
        } else {
            assert!(stands.contains("HTTP 404"), "{stands}");
        }
        assert!(writes(&rig).is_empty());
    });
}
