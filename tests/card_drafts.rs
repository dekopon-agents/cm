//! Each scan is a fresh process with only the read grant.

#![allow(clippy::disallowed_methods)]

mod common;

use common::*;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use time::{Duration, OffsetDateTime};

const PAGE: &str = "store/designs/ink/cards.md";
const SINGLE: &str = "store/designs/cards/one.md";
const FACTORY: &str = "store/factory/cards/demo/press.md";
const EVENTS: &str = "/v1/epochs/demo/events";

fn draft(id: &str) -> String {
    format!("+++\nname = 'cmrn:demo:card/{id}'\nrepo = 'paper/{id}'\n+++\n")
}

struct Plan {
    dir: tempfile::TempDir,
    work: PathBuf,
}

impl Plan {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), &[]);
        token(&dir.path().join("tokens"), "demo", "read", None);
        tool(
            &dir.path().join("bin"),
            "gh",
            "touch \"$HOME/forge\"; exit 1",
        );
        Self { dir, work }
    }

    fn add(&self, days: i64, files: &[(&str, &str)]) -> String {
        for (path, contents) in files {
            let path = self.work.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        sh(&self.work, &["add", "-A"]);
        let at = OffsetDateTime::now_utc() - Duration::days(days);
        let date = format!("{} +0000", at.unix_timestamp());
        let out = Command::new("git")
            .current_dir(&self.work)
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .args(["commit", "-qm", "Plan\n\nCm-Registration: explicit"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        at.date().to_string()
    }

    fn blob(&self, path: &str) -> String {
        sh(&self.work, &["rev-parse", &format!("HEAD:{path}")])
    }

    fn command(&self, api: &StandIn) -> Command {
        let dir = self.dir.path();
        let mut cmd = cm_command();
        cmd.current_dir(&self.work)
            .env("HOME", dir)
            .env(
                "PATH",
                format!("{}/bin:{}", dir.display(), std::env::var("PATH").unwrap()),
            )
            .env("CM_API", &api.url)
            .env("CM_EPOCH", "demo")
            .env("CM_TOKEN_DIR", dir.join("tokens"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .args(["card", "drafts"]);
        cmd
    }

    fn rows(&self, api: &StandIn, args: &[&str]) -> Vec<Value> {
        let out = self.command(api).arg("--json").args(args).output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn ids(rows: &[Value]) -> Vec<&str> {
    rows.iter().map(|r| r["id"].as_str().unwrap()).collect()
}

fn empty() -> StandIn {
    StandIn::start(|req, _| {
        let page = if req.path.contains('?') {
            "after"
        } else {
            "all"
        };
        (
            200,
            json!({"page":page,"lineage":"start","entries":[]}).to_string(),
        )
    })
}

#[test]
fn head_dates_sources_and_requesters_use_registration_history() {
    let plan = Plan::new();
    plan.add(52, &[("store/designs/cards-early.md", &draft("early"))]);
    let old = "store/designs/archive/cards/old.md";
    let added = plan.add(20, &[(old, &draft("old"))]);
    let page = format!(
        "# Options\n{}\nNext\n{}**Who wants it:** The printer.\n{}{}{}{}{}{}",
        draft("first"),
        draft("second"),
        draft("opened"),
        draft("archived"),
        draft("superseded"),
        draft("cancelled"),
        draft("PRESS"),
        draft("foreign").replace("demo", "summer")
    );
    let date = plan.add(
        4,
        &[
            (PAGE, &page),
            ("store/designs/ignore.md", &draft("ignored")),
            ("store/factory/cards/summer/sheet.md", &draft("sheet")),
            ("store/factory/cards/demo/sub/ignored.md", &draft("nested")),
        ],
    );
    let press = draft("press").replace("repo =", "replaces = ['prior']\nrepo =");
    plan.add(
        2,
        &[
            (FACTORY, &press),
            (old, &format!("{}Revised.", draft("old"))),
        ],
    );
    plan.add(
        1,
        &[(
            SINGLE,
            &format!("{}Who wants it: The editor.\n", draft("mentioned")),
        )],
    );
    fs::write(plan.work.join(SINGLE), draft("dirty")).unwrap();
    let before = || {
        (
            sh(&plan.work, &["status", "--porcelain"]),
            sh(&plan.work, &["for-each-ref"]),
            sh(&plan.work, &["count-objects"]),
            fs::read(plan.work.join(SINGLE)).unwrap(),
        )
    };
    let saved = before();
    let history = json!({"page":"all","lineage":"ink","entries":[
        {"seq":1,"at":1,"actor":"a","verb":"create","opened":["OPENED"]},
        {"seq":2,"at":2,"actor":"a","verb":"create","receipt":{"kind":"created","card":"Archived"}},
        {"seq":3,"at":3,"actor":"a","verb":"archive","event":{"verb":"archive","cards":["Archived"],"reason":"complete"}},
        {"seq":4,"at":4,"actor":"a","verb":"supersede","receipt":{"kind":"superseded","card":"SUPERSEDED","replaced":[],"waiting":[]}},
        {"seq":5,"at":5,"actor":"a","verb":"cancel","receipt":{"kind":"cancelled","cards":["Cancelled"]}},
        {"seq":8,"at":6,"actor":"a","verb":"card_note","event":{"verb":"card_note","card":"opened",
         "note":format!("See cmrn:demo:card/mentioned@{}", "1".repeat(40))}}
    ]});
    let api = StandIn::start(move |_, n| {
        (
            200,
            if n == 0 {
                history.to_string()
            } else {
                json!({"page":"after","lineage":"ink","entries":[]}).to_string()
            },
        )
    });
    let recent = plan.rows(&api, &[]);
    assert_eq!(ids(&recent), ["mentioned", "press", "first", "second"]);
    assert_eq!(recent[0]["requester"], "The editor.");
    assert_eq!(recent[1]["source"], "factory");
    assert_eq!(recent[1]["path"], FACTORY);
    assert_eq!(
        recent[2],
        json!({"source":"design","id":"first","blob":plan.blob(PAGE),"path":PAGE,"added":date,"repo":"paper/first","requester":null})
    );
    assert_eq!(recent[3]["repo"], "paper/second");
    assert_eq!(recent[3]["requester"], "The printer.");
    let wider = plan.rows(&api, &["--days", "40"]);
    assert_eq!(&wider[..4], recent);
    assert_eq!(wider[4]["added"], added);
    assert_eq!(
        ids(&wider),
        ["mentioned", "press", "first", "second", "old"]
    );
    assert_eq!(
        ids(&plan.rows(&api, &["--all"])),
        ["mentioned", "press", "first", "second", "old", "early"]
    );
    let out = plan
        .command(&api)
        .current_dir(plan.work.join("store"))
        .output()
        .unwrap();
    let (shown, err) = text(&out);
    assert!(
        out.status.success()
            && shown.contains("factory (unregistered)")
            && shown.contains("cm board")
            && shown.contains(&format!("first {}", plan.blob(PAGE)))
            && shown.contains("Who wants it: The printer."),
        "{shown} {err}"
    );
    assert_eq!(api.requests().len(), 4);
    assert!(api.requests().iter().all(events_read));
    assert!(!plan.dir.path().join("forge").exists());
    assert_eq!(saved, before());
}

#[test]
fn settlements_apply_only_to_the_given_design_revision() {
    let plan = Plan::new();
    let page = format!(
        "{}{}{}{}",
        draft("wider"),
        draft("drop"),
        draft("waiting"),
        draft("open")
    );
    plan.add(
        1,
        &[
            (PAGE, &page),
            (SINGLE, &draft("wider")),
            (FACTORY, &draft("press")),
        ],
    );
    let blob = plan.blob(PAGE);
    let file = plan.dir.path().join("decisions.txt");
    fs::write(
        &file,
        format!(
            "WIDER {blob} replaced by layout\ndrop {blob} no demand\npress {} duplicate\n",
            plan.blob(FACTORY)
        ),
    )
    .unwrap();
    let api = empty();
    let args = ["--settlements", file.to_str().unwrap()];
    let rows = plan.rows(&api, &args);
    assert_eq!(ids(&rows), ["wider", "waiting", "open", "press"]);
    assert_eq!(rows[0]["blob"], plan.blob(SINGLE));
    let audit = plan
        .command(&api)
        .args(args)
        .arg("--include-settled")
        .output()
        .unwrap();
    let (shown, err) = text(&audit);
    assert!(
        audit.status.success()
            && shown.contains("Reason: replaced by layout")
            && shown.contains("Reason: no demand")
            && !shown.contains("duplicate"),
        "{shown} {err}"
    );
    plan.add(0, &[(PAGE, &format!("{page}Edited.\n"))]);
    assert_eq!(
        ids(&plan.rows(&api, &args)),
        ["wider", "wider", "drop", "waiting", "open", "press"]
    );
    fs::write(
        &file,
        format!("drop bogus why\nopen {blob}\nOPEN {blob} twice\n"),
    )
    .unwrap();
    let bad = plan.command(&api).args(args).output().unwrap();
    let (shown, err) = text(&bad);
    assert!(
        !bad.status.success()
            && shown.is_empty()
            && err.contains("decisions.txt:1:")
            && err.contains("not a full object id")
            && err.contains("give a reason")
            && err.contains("duplicate settlement"),
        "{shown} {err}"
    );
    assert_eq!(api.requests().len(), 3);
}

#[test]
fn tails_resume_after_empty_and_broken_pages_and_replace_on_restore() {
    let plan = Plan::new();
    plan.add(1, &[(PAGE, &format!("{}{}", draft("ink"), draft("paper")))]);
    let row = |seq: u64, id: &str| json!({"seq":seq,"at":1,"actor":"writer","verb":"create","opened":[id]});
    let restored = json!({"page":"all","lineage":"new","entries":[row(2,"paper")]});
    let baseline = restored.clone();
    let api = StandIn::start(move |_, n| {
        let reply = match n {
            0 => json!({"page":"all","lineage":"orig","entries":[]}),
            1 => json!({"page":"after","lineage":"orig","entries":[row(8,"INK")]}),
            2 => json!({"page":"after","lineage":"orig","entries":[]}),
            3 => {
                json!({"page":"after","lineage":"orig","entries":[row(21,"paper")],"unexpected":1})
            }
            4 => json!({"page":"after","lineage":"wrong","entries":[row(33,"paper")]}),
            5 => json!({"page":"after","lineage":"orig","entries":[row(21,"paper"),row(19,"ink")]}),
            6 => json!({"page":"after","lineage":"orig","entries":[row(34,"paper")]}),
            7 => restored.clone(),
            _ => json!({"page":"after","lineage":"new","entries":[]}),
        };
        (200, reply.to_string())
    });
    let scan = || plan.rows(&api, &[]);
    assert_eq!(ids(&scan()), ["ink", "paper"]);
    assert_eq!(ids(&scan()), ["paper"]);
    assert_eq!(ids(&scan()), ["paper"]);
    for cause in [
        "unexpected",
        "matching baseline",
        "sequence did not advance",
    ] {
        let out = plan.command(&api).output().unwrap();
        assert!(
            !out.status.success() && out.stdout.is_empty() && text(&out).1.contains(cause),
            "{:?}",
            text(&out)
        );
    }
    assert!(scan().is_empty());
    let recovered = scan();
    assert_eq!(ids(&recovered), ["ink"]);
    assert_eq!(scan(), recovered);
    let paths: Vec<_> = api.requests().into_iter().map(|r| r.path).collect();
    let tail = format!("{EVENTS}?after=8&lineage=orig");
    assert_eq!(
        paths,
        [
            EVENTS,
            &format!("{EVENTS}?after=0&lineage=orig"),
            &tail,
            &tail,
            &tail,
            &tail,
            &tail,
            &format!("{EVENTS}?after=34&lineage=orig"),
            &format!("{EVENTS}?after=2&lineage=new")
        ]
    );
    let state = plan.dir.path().join("state/cm/demo/drafts");
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o077,
        0
    );
    let mut records = Vec::new();
    for file in fs::read_dir(state).unwrap() {
        let file = file.unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
        let bytes = fs::read(file.path()).unwrap();
        if !bytes.is_empty() {
            records.push(serde_json::from_slice::<Value>(&bytes).unwrap());
        }
    }
    assert_eq!(
        records,
        [json!({"lineage":"new","after":2,"ids":["paper"]})]
    );
    let fresh = StandIn::start(move |_, _| (200, baseline.to_string()));
    assert_eq!(plan.rows(&fresh, &[]), recovered);
    assert_eq!(fresh.requests()[0].path, EVENTS);
    token(&plan.dir.path().join("tokens"), "summer", "read", None);
    let out = plan
        .command(&fresh)
        .env("CM_EPOCH", "summer")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(fresh.requests()[1].path, "/v1/epochs/summer/events");
}

#[test]
fn shallow_history_warns_and_failed_factory_files_stay_visible() {
    let mut plan = Plan::new();
    plan.add(65, &[(FACTORY, "+++\nrepo =\n+++\n")]);
    plan.add(1, &[(SINGLE, &draft("leaf"))]);
    let dir = plan.dir.path();
    sh(
        dir,
        &["clone", "--depth=1", "--no-local", "work", "shallow"],
    );
    plan.work = dir.join("shallow");
    let api = empty();
    let out = plan.command(&api).output().unwrap();
    let (shown, err) = text(&out);
    assert!(
        out.status.success()
            && err.contains("shallow checkout")
            && err.contains(FACTORY)
            && shown.contains("factory (unregistered)  press ")
            && shown.contains("leaf")
            && shown.contains("cm board"),
        "{shown} {err}"
    );
}

#[test]
fn concurrent_visits_share_one_baseline() {
    let plan = Plan::new();
    let api = empty();
    let mut first = plan
        .command(&api)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let second = plan.command(&api).output().unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.status.success(), "{:?}", text(&second));
    let calls = api.requests();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].path, EVENTS);
    assert_eq!(calls[1].path, format!("{EVENTS}?after=0&lineage=start"));
}

#[test]
fn missing_blobs_do_not_trigger_a_fetch() {
    let mut plan = Plan::new();
    plan.add(1, &[(SINGLE, &draft("local"))]);
    let blob = plan.blob(SINGLE);
    sh(&plan.work, &["config", "uploadpack.allowFilter", "true"]);
    let dir = plan.dir.path();
    sh(
        dir,
        &[
            "clone",
            "--filter=blob:none",
            "--no-checkout",
            "--no-local",
            "work",
            "partial",
        ],
    );
    plan.work = dir.join("partial");
    let objects = || sh(&plan.work, &["count-objects", "-v"]);
    let before = objects();
    let out = plan.command(&empty()).output().unwrap();
    let (shown, err) = text(&out);
    assert!(
        !out.status.success()
            && shown.is_empty()
            && err.contains(&blob)
            && (err.contains("missing") || err.contains("could not fetch")),
        "{shown} {err}"
    );
    assert_eq!(before, objects());
}

#[test]
fn interrupted_refresh_retries_from_the_last_complete_read() {
    let plan = Plan::new();
    plan.add(1, &[(SINGLE, &draft("leaf"))]);
    let api = StandIn::start(|_, n| {
        let page = if n == 0 { "all" } else { "after" };
        let entries = if n == 0 {
            json!([])
        } else {
            json!([{"seq":5,"at":1,"actor":"a","verb":"create","opened":["leaf"]}])
        };
        (
            200,
            json!({"lineage":"l","page":page,"entries":entries}).to_string(),
        )
    });
    let hold = api.hold_reply(2, events_read, true);
    assert_eq!(ids(&plan.rows(&api, &[])), ["leaf"]);
    let mut child = plan
        .command(&api)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while api.requests().len() < 2 && start.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    child.kill().unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success() && out.stdout.is_empty());
    drop(hold);
    assert!(plan.rows(&api, &[]).is_empty());
    let calls = api.requests();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1].path, format!("{EVENTS}?after=0&lineage=l"));
    assert_eq!(calls[2].path, calls[1].path);
}
