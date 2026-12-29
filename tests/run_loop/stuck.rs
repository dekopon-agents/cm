//! The status file's word on a release or deploy that failed or stands still, which ends
//! `cm watch`.

use super::*;

const STATUS: &str = "settings.toml.status.json";
const HOURS: u64 = 2 * 60 * 60;

pub(super) fn status(rig: &Rig) -> Value {
    serde_json::from_str(&fs::read_to_string(rig.path(STATUS)).unwrap()).unwrap()
}

/// The status file's entries, without their times.
pub(super) fn told_stuck(rig: &Rig) -> Vec<Value> {
    let mut entries = status(rig)["releases"].as_array().unwrap().clone();
    for entry in &mut entries {
        let since = entry.as_object_mut().unwrap().remove("since").unwrap();
        assert!(since.as_u64().unwrap() > 0);
    }
    entries
}

/// Moves the clock of the row's release (0) or deploy (1) back two hours.
pub(super) fn two_hours_on(rig: &Rig, part: usize, clock: &str) {
    let mut kept = status(rig);
    let since = &mut kept["release_clocks"]["dekopon"][part][clock]["since"];
    *since = json!(since.as_u64().unwrap() - HOURS);
    fs::write(rig.path(STATUS), kept.to_string()).unwrap();
}

fn entry(part: &str, state: &str, version: &str, what: &str) -> Value {
    json!({"release": "dekopon", "part": part, "state": state, "version": version, "what": what})
}

/// Each condition ends one watch on the loop's own status file, naming the row, and no other.
pub(super) fn watched_once(rig: &Rig, what: &str) {
    let api = StandIn::start(|req, _| {
        if req.path.ends_with("/yields") {
            return (200, json!({"yields": []}).to_string());
        }
        no_history(req).unwrap()
    });
    let watch = || {
        let mut child = rig
            .cmd(&api)
            .env("CM_WATCH_POLL_MS", "25")
            .args(["watch", "--loop", "settings.toml", "--stale", "100000"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(20));
        }
        let ended = child.try_wait().unwrap().is_some();
        if !ended {
            child.kill().unwrap();
        }
        (ended, text(&child.wait_with_output().unwrap()).0)
    };
    let (ended, line) = watch();
    assert!(ended, "the watch did not end for {what}");
    assert_eq!(line.lines().count(), 1, "{line}");
    assert!(
        line.contains("kind=release") && line.contains("release=dekopon") && line.contains(what),
        "{line}"
    );
    let (ended, again) = watch();
    assert!(!ended, "told twice: {again}");
}

#[test]
fn a_failed_release_is_told_in_the_same_pass_until_a_later_one_succeeds() {
    let rig = Rig::new();
    let (forge, source, _) = previewed(&rig);
    forge.runs(&[preview_run(801, &source, Some("failure"))]);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 1);
    let failed = entry(
        "release",
        "failed",
        "0.123.0",
        "the preview run 801 ended failure",
    );
    assert_eq!(told_stuck(&rig), std::slice::from_ref(&failed));
    let first = status(&rig)["releases"].clone();
    // A restarted loop keeps it as it was, its time too.
    passes(&rig, &api, 1);
    assert_eq!(status(&rig)["releases"], first);
    watched_once(&rig, "the preview run 801 ended failure");

    // The next version, from a newer source: still failed while it is in flight.
    let newer = sha(21);
    let publish = |conclusion| {
        [
            preview_run(801, &source, Some("failure")),
            run(
                803,
                &format!("Release v0.123.1 preview {newer}"),
                Some("success"),
                1,
            ),
            run(
                804,
                &format!("Release v0.123.1 publish {newer}"),
                conclusion,
                1,
            ),
        ]
    };
    let tagged = sha(31);
    forge.tags("v", &[("v0.123.0", &sha(10))]);
    fs::write(
        forge.0.join("preview.json"),
        json!({"version": "0.123.1", "chart_version": "1.4.1", "source": newer,
            "commit": tagged})
        .to_string(),
    )
    .unwrap();
    forge.runs(&publish(None));
    passes(&rig, &api, 1);
    assert_eq!(told_stuck(&rig), [failed]);

    forge.runs(&publish(Some("success")));
    forge.tags("v", &[("v0.123.0", &sha(10)), ("v0.123.1", &tagged)]);
    forge.tags("chart-", &[("chart-1.4.1", &tagged)]);
    forge.tag_runs("v0.123.1", &[run(900, "Build", Some("success"), 1)]);
    forge.tag_runs("chart-1.4.1", &[]);
    let jobs = [
        ("attest", Some("success")),
        ("publish-image", Some("success")),
    ];
    forge.jobs(900, &jobs);
    let log = passes(&rig, &api, 1);
    has_line(&log, "released v0.123.1");
    assert_eq!(told_stuck(&rig), Vec::<Value>::new());
}

/// A person tags the same source after the preview failed. The loop has nothing new to cut.
fn newer_tag_after_failure(rig: &Rig, forge: &Forge, source: &str) -> (StandIn, Vec<Value>) {
    forge.runs(&[preview_run(801, source, Some("failure"))]);
    let api = serve(rig, vec![]);
    passes(rig, &api, 1);
    let failed = told_stuck(rig);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["state"], "failed");
    forge.tags("v", &[("v0.123.1", source)]);
    forge.tags("chart-", &[("chart-1.4.1", source)]);
    forge.tag_runs("v0.123.1", &[]);
    forge.tag_runs("chart-1.4.1", &[]);
    (api, failed)
}

#[test]
fn a_newer_tag_made_by_hand_clears_a_failed_release_once_its_jobs_passed() {
    let rig = Rig::new();
    let (forge, source, _) = previewed(&rig);
    let (api, failed) = newer_tag_after_failure(&rig, &forge, &source);
    // The tag alone, then its runs with a job going, failed or missing, are no release.
    let attest = ("attest", Some("success"));
    let image = |conclusion| ("publish-image", conclusion);
    passes(&rig, &api, 1);
    assert_eq!(told_stuck(&rig), failed);
    forge.tag_runs("v0.123.1", &[run(900, "Build", Some("failure"), 1)]);
    for jobs in [
        vec![attest, image(None)],
        vec![attest, image(Some("failure"))],
        vec![attest],
    ] {
        forge.jobs(900, &jobs);
        passes(&rig, &api, 1);
        assert_eq!(told_stuck(&rig), failed, "{jobs:?}");
    }
    // The chart's run has the other job.
    forge.tag_runs("chart-1.4.1", &[run(901, "Chart", Some("success"), 1)]);
    forge.jobs(901, &[image(Some("success"))]);
    passes(&rig, &api, 1);
    assert_eq!(told_stuck(&rig), Vec::<Value>::new());
}

fn check_later_release_jobs(listed: &[&str]) {
    let rig = Rig::new();
    let (forge, source, _) = previewed(&rig);
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace(
        r#"jobs = ["attest", "publish-image"]"#,
        &format!("jobs = {listed:?}"),
    ));
    let (api, failed) = newer_tag_after_failure(&rig, &forge, &source);
    forge.tag_runs("v0.123.1", &[run(900, "Build", Some("failure"), 1)]);

    let fail = |job: &str| {
        let jobs: Vec<_> = listed
            .iter()
            .copied()
            .chain(["macos"])
            .map(|name| {
                let result = if name == job { "failure" } else { "success" };
                (name, Some(result))
            })
            .collect();
        forge.jobs(900, &jobs);
        passes(&rig, &api, 1);
        assert!(writes(&rig).is_empty());
    };
    fail(listed[0]);
    assert_eq!(told_stuck(&rig), failed);
    fail("macos");
    assert!(told_stuck(&rig).is_empty());
}

#[test]
fn a_newer_tag_must_pass_the_one_listed_job_to_clear_a_failure() {
    check_later_release_jobs(&["publish-image"]);
}

#[test]
fn an_unlisted_failure_does_not_count_against_two_passing_listed_jobs() {
    check_later_release_jobs(&["attest", "publish-image"]);
}

#[test]
fn a_release_two_hours_on_one_run_is_told_until_the_run_ends() {
    let rig = Rig::new();
    let (forge, source, _) = previewed(&rig);
    forge.runs(&[preview_run(801, &source, None)]);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 1);
    assert_eq!(told_stuck(&rig), Vec::<Value>::new());
    two_hours_on(&rig, 0, "step");
    // The clock goes on across the restart.
    passes(&rig, &api, 1);
    let what = "waiting for the preview run 801 of 0.123.0";
    assert_eq!(
        told_stuck(&rig),
        [entry("release", "stalled", "0.123.0", what)]
    );
    watched_once(&rig, what);

    // It ends, and the clock with it.
    forge.runs(&[preview_run(801, &source, Some("success"))]);
    passes(&rig, &api, 1);
    assert_eq!(told_stuck(&rig), Vec::<Value>::new());
}

#[test]
fn an_outage_after_a_told_step_wakes_once_more() {
    let rig = Rig::new();
    let (forge, source, _) = previewed(&rig);
    forge.runs(&[preview_run(801, &source, None)]);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 1);
    two_hours_on(&rig, 0, "step");
    passes(&rig, &api, 1);
    let step = "waiting for the preview run 801 of 0.123.0";
    watched_once(&rig, step);
    // The forge now refuses every read.
    fs::remove_dir_all(&forge.0).unwrap();
    passes(&rig, &api, 1);
    assert_eq!(told_stuck(&rig).len(), 1);
    two_hours_on(&rig, 0, "error");
    passes(&rig, &api, 1);
    let told = told_stuck(&rig);
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0], entry("release", "stalled", "0.123.0", step));
    watched_once(&rig, "Not Found (HTTP 404)");
}

#[test]
fn a_journal_that_does_not_read_for_two_hours_is_told() {
    let rig = Rig::new();
    let (forge, source, _) = previewed(&rig);
    forge.runs(&[preview_run(801, &source, None)]);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 1);
    let journal = rig.path("state/cm/demo/release.json");
    fs::write(&journal, "{").unwrap();
    passes(&rig, &api, 1);
    assert_eq!(told_stuck(&rig), Vec::<Value>::new());
    two_hours_on(&rig, 0, "error");
    passes(&rig, &api, 1);
    let told = told_stuck(&rig);
    let [stalled] = told.as_slice() else {
        panic!("{told:?}");
    };
    let what = stalled["what"].as_str().unwrap();
    assert!(what.contains("release.json"), "{what}");
    watched_once(&rig, "release.json");
}

#[test]
fn a_counting_row_has_no_clock_and_a_row_taken_out_of_the_settings_is_forgotten() {
    let (rig, _forge, _) = counted(6, &SIX[..5]);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 2);
    let clocks = &status(&rig)["release_clocks"]["dekopon"][0];
    assert_eq!(clocks, &json!({"step": null, "error": null}));
    assert_eq!(told_stuck(&rig), Vec::<Value>::new());
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(text.split_once("[release.dekopon]").unwrap().0);
    passes(&rig, &api, 1);
    assert_eq!(status(&rig)["release_clocks"], json!({}));
}

#[test]
fn a_forge_that_refuses_every_read_for_two_hours_is_told_with_no_version_known() {
    let rig = Rig::new();
    configure(&rig, 6);
    Forge::new(&rig);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 1);
    assert_eq!(told_stuck(&rig), Vec::<Value>::new());
    two_hours_on(&rig, 0, "error");
    passes(&rig, &api, 1);
    let told = told_stuck(&rig);
    assert_eq!(told.len(), 1);
    let what = told[0]["what"].as_str().unwrap();
    assert!(what.contains("Not Found (HTTP 404)"), "{what}");
    assert_eq!(told[0], entry("release", "stalled", "unknown", what));
    watched_once(&rig, "version=unknown");
}

#[test]
fn a_floor_that_does_not_come_is_one_step_while_main_moves_on() {
    let (rig, forge, head) = counted(6, &SIX);
    forge.ci(&head, &[run(900, "CI", None, 1)]);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 1);
    two_hours_on(&rig, 0, "step");
    let next = sha(200);
    let mut nodes = line(&[(next.clone(), "card/demo/next")], &head);
    nodes.extend(line(&merges(100, &SIX), &sha(10)));
    forge.history("", &sha(9), nodes, None);
    forge.ci(&next, &[run(901, "CI", None, 1)]);
    passes(&rig, &api, 1);
    let told = told_stuck(&rig);
    assert_eq!(
        (told.len(), &told[0]["state"]),
        (1, &json!("stalled")),
        "{told:?}"
    );
}
