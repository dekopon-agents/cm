//! The loop owns the start. The detached ship owns the claim and queue wait.
use super::*;

const GATE: &str = "change~ship~1";
const START: &str = "/ship/starts";
const CLAIM: &str = "/ship/claims";

pub(super) fn configure(rig: &Rig, ceiling: usize) {
    token(&rig.path("tokens"), "demo", "work", Some("ship"));
    script_lane(rig, "ship");
    rig.settings(
        &(default_harnesses()
            + &rig.lane_settings("build", "")
            + &format!(
                r#"
[lanes.ship]
ceiling = {ceiling}
"#
            )),
    );
}

pub(super) fn ship_capacity(rig: &Rig, capacity: u32) {
    let table = format!(
        r#"[files]

[[lanes]]
worker = "script"
kit = false
limits = {{ capacity = {capacity}, lease = 3600, attempts = 3 }}
lane = {{ name = "Ship", asks = 2, preflight = false, after = [], adopts = false }}
"#
    );
    fs::write(rig.path(LANES), table).unwrap();
}

fn claim(head: &str) -> (u16, String) {
    ship_claim(GATE, "gate", "o/r", head)
}

pub(super) fn ship_claim(card: &str, id: &str, repo: &str, head: &str) -> (u16, String) {
    let reply = json!({"kind":"claimed", "repeated":false, "claim":format!("claim-{id}"), "card":card,
        "card_kind":"ship", "generation":1, "lease_until":4_000_000_000u64, "pins":[],
        "target":{"repository":repo, "branch":"card/demo/change"},
        "judges":{"kind":"pull", "head":head, "patch":"0".repeat(40),
            "pull":format!("https://forge.example.invalid/{repo}/pull/7")}});
    (200, reply.to_string())
}

pub(super) fn marked(req: &Request) -> (u16, String) {
    assert!(req.path.ends_with("/cards/change/landing"));
    assert_eq!(req.json(), json!({"form":"set","lineage":"l-1"}));
    let receipt = json!({"kind":"edited","card":"change"});
    (
        200,
        json!({"repeated":false,"receipt":receipt,"opened":[]}).to_string(),
    )
}

pub(super) fn gate(card: &str) -> (u16, String) {
    let view = json!({
        "detail":{"counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},
            "edits":0,"generation":1,"notes":[],"submissions":0,
            "role":{"kind":"after","gate":"ship","stage":2,"submission":1,"pin":1,"moves":0,
                "read":{"kind":"patch","patch":"0".repeat(40)}},
            "seat":{"band":"gate","position":1},"standing":{"kind":"planned"}},
        "line":{"card":card,"subject":"change","lane":"ship","stale":[],"state":"planned","waits_on":[]},
        "history":[],"lineage":"l-1"
    });
    (200, view.to_string())
}

#[test]
fn ships_one_repository_by_its_name_and_another_from_where_the_settings_say_it_lives() {
    ship_repositories(&["one", "two"], 2, FirstClone::Works);
}

#[test]
fn ships_from_a_second_clone_when_the_first_leaves_files_behind() {
    ship_repositories(&["one", "two"], 1, FirstClone::LeavesFiles);
}

#[test]
fn a_pass_with_a_free_slot_does_not_claim_a_queued_ship_again() {
    // The local worker limit alone would hide a duplicate with only two slots.
    ship_repositories(&["one", "two"], 3, FirstClone::Works);
}

pub(super) fn queue(home: &Path, name: &str, head: &str, merge: &str) {
    let mut pull = json!({"id":name, "state":"OPEN", "mergeable":"MERGEABLE",
            "baseRefName":"main", "headRefOid":head, "isMergeQueueEnabled":true,
            "mergeCommit":null, "mergeQueueEntry":null, "timelineItems":{"nodes":[]}});
    for state in ["open", "queued", "merged"] {
        if state == "queued" {
            pull["mergeQueueEntry"] = json!({"id":"E","state":"QUEUED",
                    "headCommit":{"oid":head},"enqueuer":{"login":"bot"}});
        } else if state == "merged" {
            pull["state"] = json!("MERGED");
            pull["mergeCommit"] = json!({"oid":merge});
            pull["mergeQueueEntry"] = Value::Null;
        }
        let reply = json!({"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":pull}}});
        fs::write(home.join(format!("{name}-{state}")), reply.to_string()).unwrap();
    }
}

pub(super) const QUEUE: &str = r#"
case "$*" in
  *"query Pull"*)
    for arg do case "$arg" in name=*) name=${arg#name=} ;; esac; done
    if test -e "$HOME/$name-enqueued"; then
      if test -e "$HOME/wait" && ! test -e "$HOME/go"; then cat "$HOME/$name-queued"
      else cat "$HOME/$name-merged"; fi
    else cat "$HOME/$name-open"; fi ;;
  "api repos/"*"/rules/branches/main --paginate --slurp") echo '[[]]' ;;
  "pr checks 7 -R o/one "*)
    if test -e "$HOME/inspected"; then
      echo '[{"name":"CI result","state":"SUCCESS","bucket":"pass","link":""}]'
    else
      echo '[{"name":"CI result","state":"FAILURE","bucket":"fail","link":"/actions/runs/123/job/9"}]'
    fi ;;
  "api repos/o/one/actions/runs/123/jobs --paginate --slurp")
    touch "$HOME/inspected"
    echo '[{"jobs":[{"id":9,"name":"CI result","conclusion":"failure"},{"id":10,"name":"build","conclusion":"cancelled"},{"id":11,"name":"test","conclusion":null}]}]' ;;
  "pr checks "*) echo '[{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]' ;;
  *"statuses/"*) echo '{}' ;;
  *"mutation Enqueue"*)
    for arg do case "$arg" in id=*) name=${arg#id=} ;; head=*) head=${arg#head=} ;; esac; done
    git rev-parse --absolute-git-dir > "$HOME/$name-git-dir"
    echo "$head" > "$HOME/$name-enqueued"
    echo '{"data":{"enqueuePullRequest":{"mergeQueueEntry":{"id":"E"}}}}' ;;
  *) exit 4 ;;
esac
"#;

#[derive(PartialEq)]
enum ShipState {
    Held,
    Done,
}

#[derive(PartialEq)]
enum FirstClone {
    Works,
    /// The clone that borrows from a local copy fails halfway.
    LeavesFiles,
}

fn ship_repositories(cards: &'static [&str], capacity: u32, first: FirstClone) {
    let rig = Rig::new();
    configure(&rig, 6);
    ship_capacity(&rig, capacity);
    let mut settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    if capacity > 1 {
        fs::write(rig.path("home/wait"), "").unwrap();
    }
    let two = rig.path("two/origin.git");
    settings.push_str(&format!("\n[repositories]\n\"O/two\" = {two:?}\n"));
    rig.github("o/one", "one/origin.git");
    let mut commits = BTreeMap::new();
    for &name in cards {
        let work = repository(&rig.path(name), &[("source", name)]);
        sh(&work, &["checkout", "-qb", "change"]);
        fs::write(work.join("reviewed"), name).unwrap();
        sh(&work, &["add", "reviewed"]);
        sh(&work, &["commit", "-qm", "reviewed"]);
        let head = sh(&work, &["rev-parse", "HEAD"]);
        sh(&work, &["push", "origin", "HEAD:refs/pull/7/head"]);
        sh(&work, &["checkout", "-q", "main"]);
        let merge = commit(&work, &[("reviewed", name)], "squashed");
        queue(&rig.path("home"), name, &head, &merge);
        commits.insert(name, (head, merge));
    }
    if first == FirstClone::LeavesFiles {
        settings.push_str(&format!(
            "[references]\n'o/ONE' = {:?}\n",
            rig.path("one/work")
        ));
    }
    // No direct repositories. The queued worker still needs its summary.
    settings.push_str("\n[lanes.ship.repositories.'O/one']\nsummary = 'CI result'\n");
    rig.settings(&settings);
    tool(&rig.path("bin"), "gh", QUEUE);
    let state = rig.basic(Vec::new());
    let expected = commits.clone();
    let ships = RefCell::new(BTreeMap::new());
    let (sent, demand) = mpsc::channel();
    let api = StandIn::start(move |req, n| {
        let path = req.path.as_str();
        let mut ships = ships.borrow_mut();
        let held = ships.values().filter(|s| **s == ShipState::Held).count() as u32;
        if path == DEMAND {
            // A release restores the card at its original position.
            let offered: Vec<_> = cards
                .iter()
                .copied()
                .filter(|card| !ships.contains_key(*card))
                .collect();
            let row = lane("ship", &offered, capacity - held, 0);
            sent.send((n, row.clone())).unwrap();
            return (200, json!({"lanes":[row]}).to_string());
        }
        if path.ends_with(CLAIM) {
            let body = req.json();
            let card = body["card"].as_str().unwrap();
            if held == capacity || ships.contains_key(card) || !cards.contains(&card) {
                return (409, problem("nothing_claimable", "ship unavailable"));
            }
            ships.insert(card.to_owned(), ShipState::Held);
            let (head, _) = &commits[card];
            return ship_claim(card, card, &format!("o/{card}"), head);
        }
        if req.method == "GET" && path.contains("/cards/") {
            return gate(path.rsplit('/').next().unwrap());
        }
        if path.ends_with("/landing") {
            return marked(req);
        }
        if path.ends_with("/notes") || path.ends_with("/result") || path.ends_with("/release") {
            let card = path
                .split('/')
                .nth(5)
                .unwrap()
                .strip_prefix("claim-")
                .unwrap();
            let receipt = if path.ends_with("/notes") {
                json!({"kind":"noted","card":card})
            } else if path.ends_with("/release") {
                ships.remove(card);
                json!({"kind":"released","card":card})
            } else {
                ships.insert(card.to_owned(), ShipState::Done);
                json!({"kind":"judged","card":card,"verdict":"accept"})
            };
            return (
                200,
                json!({"repeated":false,"receipt":receipt,"opened":[]}).to_string(),
            );
        }
        state.answer(req)
    });
    let mut command = match first {
        FirstClone::Works => rig.cmd(&api),
        FirstClone::LeavesFiles => rig.git_wrapper(
            &api,
            r#"
for dir; do :; done
case " $* " in
    *" clone "*--reference-if-able*)
        echo first >> "$HOME/ship-clones"
        mkdir "$dir/.git"; echo left > "$dir/.git/left"; echo left > "$dir/left"
        exit 128 ;;
    *" clone "*github.com:o/one.git*) echo second >> "$HOME/ship-clones" ;;
esac
"#,
        ),
    };
    command.env("CM_SHIP_MINUTE_MS", "200");
    let runner = rig.run_with(command, "1");
    if capacity > 1 {
        calls(&api, "/health", 1);
        assert_eq!(requests(&api, START).len(), 2);
        until(|| rig.path("home/one-enqueued").exists().then_some(()));
        until(|| rig.path("home/two-enqueued").exists().then_some(()));
        // Wait for a fresh demand read and the health check that ends that pass.
        let pass = requests(&api, DEMAND).len() + 1;
        calls(&api, DEMAND, pass);
        calls(&api, "/health", pass);
        let starts = requests(&api, START).len();
        let claims = requests(&api, CLAIM).len();
        fs::write(rig.path("home/go"), "").unwrap();
        assert_eq!(claims, 2);
        assert_eq!(starts, 2);
        assert_eq!(
            demand.try_iter().nth(pass - 1).unwrap().1,
            lane("ship", &[], capacity - 2, 0)
        );
    }
    // Each repository can need its own clone and queue wait.
    for count in 1..=expected.len() {
        until(|| {
            (requests(&api, "/result").len() >= count || !requests(&api, "/release").is_empty())
                .then_some(())
        });
    }
    let stderr = text(&runner.stop()).1;
    let mut claims: Vec<_> = requests(&api, CLAIM)
        .iter()
        .map(|r| r.json()["card"].clone())
        .collect();
    if capacity > 1 {
        claims.sort_by_key(Value::to_string);
    }
    assert_eq!(claims, cards, "{stderr}");
    assert!(rig.path("home/inspected").exists(), "{stderr}");
    if first == FirstClone::LeavesFiles {
        let tries = fs::read_to_string(rig.path("home/ship-clones")).unwrap();
        assert_eq!(tries, "first\nsecond\n");
    }
    assert!(requests(&api, "/release").is_empty(), "{stderr}");
    assert_eq!(requests(&api, "/result").len(), expected.len());
    for (name, (head, merge)) in expected {
        let git_dir = fs::read_to_string(rig.path(&format!("home/{name}-git-dir"))).unwrap();
        assert!(!Path::new(git_dir.trim()).exists(), "{git_dir}");
        let result = requests(&api, &format!("claim-{name}/result"))[0].json();
        assert_eq!(result["verdict"], "accept");
        assert_eq!(result["merge_commit"], merge);
        assert_eq!(
            fs::read_to_string(rig.path(&format!("home/{name}-enqueued")))
                .unwrap()
                .trim(),
            head
        );
    }
}

#[test]
fn queued_ship_allows_model_work_and_reports_after_interrupt() {
    queued_ship(Finish::Interrupt);
}

#[test]
fn cancelled_ship_stops_waiting_without_reporting() {
    queued_ship(Finish::Cancel);
}

#[test]
fn ship_cancelled_during_the_final_read_skips_the_verdict() {
    queued_ship(Finish::CancelDuringRead);
}

#[test]
fn ship_cancelled_during_status_does_not_enqueue() {
    queued_ship(Finish::CancelDuringStatus);
}

#[test]
fn ship_cancelled_during_the_merge_hint_skips_the_pull_and_verdict() {
    queued_ship(Finish::CancelDuringHint);
}

enum Finish {
    CancelDuringHint,
    Interrupt,
    Cancel,
    CancelDuringRead,
    CancelDuringStatus,
}

pub(super) fn checkout_origin(rig: &Rig, path: &str) {
    let origin = rig.path(path);
    create(origin.parent().unwrap());
    std::os::unix::fs::symlink(rig.path("origin.git"), &origin).unwrap();
    sh(
        &rig.path("work"),
        &["remote", "set-url", "origin", origin.to_str().unwrap()],
    );
}

#[test]
fn ships_fill_three_slots_and_refill_the_first_to_finish() {
    let rig = Rig::new();
    configure(&rig, 6);
    ship_capacity(&rig, 3);
    // Keep offering all three slots even while the workers are alive. The
    // loop must enforce its local limit independently of demand.
    let state = rig.basic(vec![lane("ship", &["one", "two", "three", "four"], 3, 0)]);
    let closed = json!({"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":{
        "id":"PR","state":"CLOSED","mergeable":"UNKNOWN","baseRefName":"main",
        "headRefOid":state.base,"isMergeQueueEnabled":true,"mergeCommit":null,
        "mergeQueueEntry":null,"timelineItems":{"nodes":[]}
    }}}});
    fs::write(rig.path("home/closed"), closed.to_string()).unwrap();
    tool(
        &rig.path("bin"),
        "gh",
        r#"
test "$(git config remote.origin.url)" = git@github.com:o/r.git || exit 1
git rev-parse --absolute-git-dir > "$HOME/$CM_RUN_WORKER_LAUNCH.git"
while test -e "$HOME/closed" && ! test -e "$HOME/$CM_RUN_WORKER_LAUNCH.finish"; do
    sleep .05
done
cat "$HOME/closed"
"#,
    );
    let api = StandIn::start(move |req, _| {
        let path = req.path.as_str();
        if path.ends_with(CLAIM) {
            let body = req.json();
            let card = body["card"].as_str().unwrap();
            return ship_claim(card, card, "o/r", &state.base);
        }
        if path.contains("/cards/") {
            return gate(path.rsplit('/').next().unwrap());
        }
        if path.ends_with("/result") {
            let card = path
                .split('/')
                .nth(5)
                .unwrap()
                .strip_prefix("claim-")
                .unwrap();
            return (
                200,
                json!({"repeated":false,"opened":[],
                "receipt":{"kind":"judged","card":card,"verdict":"fix"}})
                .to_string(),
            );
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    let launches = || {
        requests(&api, START)
            .iter()
            .map(|req| req.json()["launch"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let first = launches();
    assert_eq!(first.len(), 3);
    let git_dir = |launch: &str| {
        until(|| {
            let path = fs::read_to_string(rig.path(&format!("home/{launch}.git"))).ok()?;
            fs::canonicalize(path.trim()).ok()
        })
    };
    let dirs: BTreeSet<_> = first.iter().map(|launch| git_dir(launch)).collect();
    assert_eq!(dirs.len(), 3);
    assert!(!dirs.contains(&rig.path("work/.git").canonicalize().unwrap()));
    calls(&api, "/health", requests(&api, "/health").len() + 1);
    assert_eq!(launches().len(), 3);
    let finish = |launch: &str| fs::write(rig.path(&format!("home/{launch}.finish")), "").unwrap();
    finish(&first[1]);
    calls(&api, "/result", 1);
    calls(&api, START, 4);
    let all = launches();
    git_dir(&all[3]);
    runner.stop();
    assert_eq!(requests(&api, CLAIM)[3].json()["card"], "four");
    for launch in &all {
        finish(launch);
    }
    calls(&api, "/result", 4);
    for launch in &all {
        let log = fs::File::open(rig.path(&format!("logs/ship/{launch}.log"))).unwrap();
        until(|| log.try_lock().ok());
    }
}

#[test]
fn restart_counts_two_live_ships_once_even_after_setup() {
    let rig = Rig::new();
    configure(&rig, 6);
    ship_capacity(&rig, 3);
    let mut state = rig.basic(Vec::new());
    let logs = rig.path("logs/ship");
    create(&logs);
    let mut locks = Vec::new();
    for card in ["one", "two"] {
        let launch = format!("old-{}", state.events.len() + 1);
        prior_start(&mut state.events, "ship", rig.now - 1200, card, 1);
        let log = fs::File::create(logs.join(format!("{launch}.log"))).unwrap();
        log.try_lock().unwrap();
        locks.push(log);
        fs::write(
            logs.join(format!("{launch}.setup.json")),
            r#"{"setup":"ready"}"#,
        )
        .unwrap();
    }
    // When demand already accounts for both claims, the last slot stays usable.
    // Even if it offers more room, the locked logs still limit the loop.
    for room in [1, 3] {
        state.demand = json!({"lanes":[lane("ship", &["three", "four", "five"], room, 0)]});
        assert_eq!(replay_pass(&rig, &state).1, 1);
    }
    ship_capacity(&rig, 1);
    assert_eq!(replay_pass(&rig, &state).1, 0);
    drop(locks);
    assert_eq!(replay_pass(&rig, &state).1, 1);
    ship_capacity(&rig, 3);
    assert_eq!(replay_pass(&rig, &state).1, 3);
}

fn queued_ship(finish: Finish) {
    let rig = Rig::new();
    configure(&rig, 2);
    let work = rig.path("work");
    checkout_origin(&rig, "o/r.git");
    let head = commit(&work, &[("reviewed", "change")], "reviewed");
    sh(&work, &["push", "origin", "HEAD:refs/pull/7/head"]);
    let merge = commit(&work, &[], "merged");
    let mut pull = json!({"id":"PR","state":"OPEN","mergeable":"MERGEABLE","baseRefName":"main",
        "headRefOid":head,"isMergeQueueEnabled":true,"mergeCommit":null,
        "mergeQueueEntry":null,"timelineItems":{"nodes":[]}});
    let save = |file: &str, pull: &Value| {
        let mut reply =
            json!({"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":pull}}});
        if matches!(finish, Finish::CancelDuringHint) {
            reply["data"]["repository"]["databaseId"] = json!(42);
        }
        fs::write(rig.path(file), reply.to_string()).unwrap();
    };
    save("home/open", &pull);
    pull["mergeQueueEntry"] =
        json!({"id":"E","state":"QUEUED","headCommit":{"oid":head},"enqueuer":{"login":"bot"}});
    save("home/queued", &pull);
    pull["state"] = json!("MERGED");
    pull["mergeQueueEntry"] = Value::Null;
    pull["mergeCommit"] = json!({"oid":merge});
    save("home/merged", &pull);
    tool(
        &rig.path("bin"),
        "gh",
        r#"
marker="$HOME/../logs/ship/$CM_RUN_WORKER_LAUNCH.setup.cancelled"
case "$*" in
  *"query Pull"*)
    if test -e "$HOME/hinted"; then touch "$HOME/read-merge"; exit 4; fi
    if test -e "$HOME/finish"; then
      touch "$HOME/read-merge"
      if test -e "$HOME/cancel-on-read"; then touch "$marker"; fi
      cat "$HOME/merged"
    elif test -e "$HOME/enqueued"; then touch "$HOME/waiting"; cat "$HOME/queued"
    else cat "$HOME/open"; fi ;;
  "api repos/"*"/rules/branches/main --paginate --slurp") echo '[[]]' ;;
  "api repos/o/r/rules/branches/main --include --paginate")
    printf 'HTTP/2.0 200 OK\nETag: "rules"\r\n\r\n[]' ;;
  'api repos/o/r/rules/branches/main --include --paginate -H If-None-Match: "rules"')
    printf 'HTTP/2.0 304 Not Modified\nETag: "rules"\r\n\r\n'; exit 1 ;;
  "api repositories/42/pulls/7 --include")
    touch "$marker" "$HOME/hinted"
    printf 'HTTP/2.0 200 OK\nETag: "done"\r\n\r\n{"merged":true}' ;;
  "pr checks "*) echo '[{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]' ;;
  *"mutation Enqueue"*) echo '{"data":{"enqueuePullRequest":{"mergeQueueEntry":{"id":"E"}}}}'
    touch "$HOME/enqueued" ;;
  *"statuses/"*)
    if test -e "$HOME/cancel-on-status"; then touch "$marker" "$HOME/waiting"; fi
    echo '{}' ;;
  *) exit 4 ;;
esac
"#,
    );
    let state = rig.basic(vec![
        lane("build", &["later"], 1, 0),
        lane("ship", &[GATE, "next~ship~1"], 0, 0),
    ]);
    let waiting = rig.path("home/waiting");
    let api = StandIn::start(move |req, _| {
        match req.path.as_str() {
            DEMAND if !waiting.exists() => {
                let row = if state.starts.borrow().is_empty() {
                    lane("ship", &[GATE, "next~ship~1"], 1, 0)
                } else {
                    lane("ship", &[GATE, "next~ship~1"], 1, 1)
                };
                return (200, json!({"lanes":[row]}).to_string());
            }
            path if path.ends_with(CLAIM) => return claim(&head),
            path if path.ends_with("/landing") => return marked(req),
            path if path.contains("/cards/") => return gate(GATE),
            path if path.ends_with("/notes") => {
                return (
                    200,
                    json!({"repeated":false,
                "receipt":{"kind":"noted","card":GATE},"opened":[]})
                    .to_string(),
                );
            }
            path if path.ends_with("/result") => {
                return (
                    200,
                    json!({"repeated":false,
                "receipt":{"kind":"judged","card":GATE,"verdict":"accept"},"opened":[]})
                    .to_string(),
                );
            }
            _ => {}
        }
        state.answer(req)
    });
    let mut command = rig.cmd(&api);
    command.env("CM_SHIP_MINUTE_MS", "200");
    if matches!(finish, Finish::CancelDuringHint) {
        command.env("CM_TEST_SHIP_STEP", "1");
    }
    if matches!(finish, Finish::CancelDuringStatus) {
        fs::write(rig.path("home/cancel-on-status"), "").unwrap();
    }
    let runner = rig.run_with(command, "1");
    calls(&api, "/asks", 1);
    let out = runner.stop();
    assert!(requests(&api, "/result").is_empty());
    assert_eq!(requests(&api, START).len(), 1, "{:?}", text(&out));
    assert_eq!(requests(&api, CLAIM).len(), 1);
    let start = requests(&api, START)[0].json();
    let launch = start["launch"].as_str().unwrap();
    assert_eq!(
        requests(&api, CLAIM)[0].json(),
        json!({"launch":launch, "card":GATE})
    );
    assert_eq!(requests(&api, "/build/claims")[0].json()["card"], "later");
    let log = rig.path(&format!("logs/ship/{launch}.log"));
    let marker = log.with_extension("setup.cancelled");
    let ready = rig.path("home/finish");
    match finish {
        Finish::Interrupt => {
            fs::write(ready, "").unwrap();
            let result = calls(&api, "/result", 1)[0].json();
            assert_eq!(result["verdict"], "accept");
            assert_eq!(result["merge_commit"], merge);
        }
        Finish::Cancel => {
            let mut replay = rig.basic(Vec::new());
            let mut started = start_event(2, "ship", rig.now);
            started["launch"] = json!(launch);
            replay.events.extend([
                started,
                claim_event(3, "ship", rig.now, &start["launch"], GATE, 1),
                json!({"seq":4,"at":rig.now,"actor":"test","verb":"cancel",
                    "event":{"verb":"cancel","card":GATE,"dependents":"keep","reason":"obsolete"},
                    "opened":[]}),
            ]);
            let replay = replay.serve();
            let restarted = rig.run(&replay, "60");
            until(|| marker.exists().then_some(()));
            fs::write(ready, "").unwrap();
            restarted.stop();
        }
        Finish::CancelDuringRead => {
            fs::write(rig.path("home/cancel-on-read"), "").unwrap();
            fs::write(ready, "").unwrap();
        }
        Finish::CancelDuringStatus => fs::write(ready, "").unwrap(),
        Finish::CancelDuringHint => until(|| marker.exists().then_some(())),
    }
    until(|| match fs::File::open(&log).unwrap().try_lock() {
        Ok(()) => Some(()),
        Err(fs::TryLockError::WouldBlock) => None,
        Err(fs::TryLockError::Error(error)) => panic!("{error}"),
    });
    if !matches!(finish, Finish::Interrupt) {
        assert!(marker.exists());
        assert_eq!(
            rig.path("home/enqueued").exists(),
            !matches!(finish, Finish::CancelDuringStatus)
        );
        for suffix in ["/result", "/release", "/claim-gate/asks"] {
            assert!(requests(&api, suffix).is_empty(), "reported {suffix}");
        }
        assert_eq!(
            rig.path("home/read-merge").exists(),
            matches!(finish, Finish::CancelDuringRead)
        );
    }
    let log = fs::read_to_string(log).unwrap();
    assert!(
        log.contains(&format!("claimed {GATE} as launch {launch}")),
        "{log}"
    );
    assert!(!text(&out).0.contains("ship: claimed"));
}

#[test]
fn the_apis_pause_and_the_settings_are_distinct_notices() {
    let rig = Rig::new();
    configure(&rig, 0);
    let state = rig.basic(vec![lane("ship", &[GATE], 1, 0)]);
    let passes = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == BOARD {
            passes.set(passes.get() + 1);
            if matches!(passes.get(), 1 | 4) {
                return (
                    200,
                    board(json!([{"lane":"ship","paused":true}])).to_string(),
                );
            }
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 4);
    let stderr = text(&runner.stop()).1;
    let held = stderr
        .lines()
        .filter(|line| line.contains("ship held"))
        .collect::<Vec<_>>();
    assert_eq!(held.len(), 3, "{stderr}");
    assert!(held[0].contains("paused"));
    assert!(held[1].contains("paused by the settings: ceiling = 0 under [lanes.ship]"));
    assert!(held[2].contains("paused"));
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn configured_ship_obeys_pause_fault_pending_capacity_and_hourly_ceiling() {
    let rig = Rig::new();
    configure(&rig, 1);
    for hold in ["pause", "fault", "pending", "full", "waste"] {
        let mut state = rig.basic(vec![lane(
            "ship",
            &[GATE, "other~ship~1"],
            u32::from(hold != "full"),
            u32::from(hold == "pending"),
        )]);
        if hold == "fault" {
            for seq in 2..5 {
                state.events.push(start_event(seq, "ship", rig.now - 601));
            }
        }
        if hold == "waste" {
            wasted_start(&mut state.events, "ship", rig.now - 10, 1);
        }
        let api = StandIn::start(move |req, _| {
            if req.path == BOARD && hold == "pause" {
                return (
                    200,
                    board(json!([{"lane":"ship","paused":true}])).to_string(),
                );
            }
            state.answer(req)
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let stderr = text(&runner.stop()).1;
        assert!(requests(&api, START).is_empty(), "{hold}: {stderr}");
        assert!(!stderr.contains("settings:"), "{stderr}");
        match hold {
            "fault" => assert_eq!(requests(&api, "/faults").len(), 1),
            "pause" => assert!(stderr.contains("lane is paused"), "{stderr}"),
            "waste" => assert!(stderr.contains("hourly ceiling 1"), "{stderr}"),
            _ => {}
        }
    }
    assert!(!rig.path("home/gauge-calls").exists());
}

#[test]
fn a_gate_whose_repository_cannot_be_cloned_is_released_and_held_before_retry() {
    let rig = Rig::new();
    configure(&rig, 3);
    fs::remove_file(rig.path("github/o/r.git")).unwrap();
    tool(&rig.path("bin"), "gh", "touch \"$HOME/unexpected\"; exit 4");
    let state = rig.basic(Vec::new());
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        DEMAND => (
            200,
            json!({"lanes":[lane("ship", &[GATE], 1, 0)]}).to_string(),
        ),
        path if path.ends_with(CLAIM) => claim(&state.base),
        _ => state.answer(req),
    });
    let runner = rig.run(&api, "1");
    let failed = "could not prepare repository o/r from \"git@github.com:o/r.git\"";
    let first = calls(&api, "/release", 1)[0].json();
    assert_eq!(first["setup"], true);
    let why = first["reason"].as_str().unwrap();
    assert!(why.contains(&format!("{failed}: git clone")), "{why}");
    calls(&api, "/health", 2);
    assert_eq!(requests(&api, START).len(), 1);
    calls(&api, "/release", 2);
    let stderr = text(&runner.stop()).1;
    assert!(stderr.contains(failed), "{stderr}");
    // Replay both released claims after a restart. The ceiling still has a slot,
    // so only the recorded setup failures can prevent an immediate third start.
    let mut replay = rig.basic(vec![lane("ship", &[GATE], 1, 0)]);
    for (index, start) in requests(&api, START).iter().enumerate() {
        let seq = replay.events.len() as u64 + 1;
        let generation = index as u64 + 1;
        let mut event = start_event(seq, "ship", rig.now);
        event["launch"] = start.json()["launch"].clone();
        let claimed = claim_event(seq + 1, "ship", rig.now, &event["launch"], GATE, generation);
        replay.events.extend([
            event,
            claimed,
            release_event(seq + 2, rig.now, GATE, generation),
        ]);
    }
    let replay = replay.serve();
    let restarted = rig.run(&replay, "60");
    calls(&replay, "/health", 1);
    let stderr = text(&restarted.stop()).1;
    assert!(stderr.contains(failed), "{stderr}");
    assert!(requests(&replay, START).is_empty());
    assert!(api.requests().iter().all(|r| !r.path.contains("/cards/")));
    assert!(!rig.path("home/unexpected").exists());
    assert!(!rig.path("home/gauge-calls").exists());
}

#[test]
fn a_gate_an_older_cm_skipped_as_unlisted_starts_again() {
    let rig = Rig::new();
    configure(&rig, 6);
    let mut state = rig.basic(vec![lane("ship", &[GATE], 1, 0)]);
    prior_start(&mut state.events, "ship", rig.now - 120, GATE, 1);
    state.events.push(release_event(4, rig.now - 90, GATE, 1));
    create(&rig.path("logs/ship"));
    fs::write(
        rig.path("logs/ship/old-2.setup.json"),
        r#"{"setup":"unlisted","repository":"O/R"}"#,
    )
    .unwrap();
    let (stderr, starts) = replay_pass(&rig, &state);
    assert_eq!(starts, 1, "{stderr}");
}

fn replay_mismatch(rig: &Rig) -> Api {
    configure(rig, 6);
    let mut state = rig.basic(vec![lane("ship", &[GATE], 2, 0)]);
    prior_start(&mut state.events, "ship", rig.now - 120, GATE, 1);
    let logs = rig.path("logs/ship");
    create(&logs);
    let failed = fs::File::create(logs.join("old-2.setup.json")).unwrap();
    serde_json::to_writer(
        &failed,
        &json!({
            "setup":"failed", "stage":"after_claim", "reason":"wrong repository"
        }),
    )
    .unwrap();
    let at = UNIX_EPOCH + Duration::from_secs(rig.now - 100);
    failed
        .set_times(fs::FileTimes::new().set_modified(at))
        .unwrap();
    state
}

// Refuse retry starts so the test observes the decision without spawning
// another worker or changing the history under replay.
fn replay_pass(rig: &Rig, state: &Api) -> (String, usize) {
    replay_passes(rig, state, 1)
}

fn replay_passes(rig: &Rig, state: &Api, passes: usize) -> (String, usize) {
    let mut replay = rig.basic(Vec::new());
    replay.events.clone_from(&state.events);
    replay.demand.clone_from(&state.demand);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with(START) {
            return (409, problem("nothing_claimable", "taken"));
        }
        replay.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", passes);
    (text(&runner.stop()).1, requests(&api, START).len())
}

#[test]
fn restart_after_backoff_still_skips_the_released_ship_exactly_once() {
    let rig = Rig::new();
    let mut state = replay_mismatch(&rig);
    state.events.push(release_event(4, rig.now - 90, GATE, 1));
    let (stderr, starts) = replay_pass(&rig, &state);
    assert!(stderr.contains("wrong repository"), "{stderr}");
    assert_eq!(starts, 0, "{stderr}");
    assert_eq!(replay_pass(&rig, &state).1, 1);
}

fn replay_mismatch_then_ready(rig: &Rig) -> Api {
    let mut state = replay_mismatch(rig);
    // Both workers finished setup between reads, with the success last.
    prior_start(&mut state.events, "ship", rig.now - 118, "other~ship~1", 1);
    state.events.push(release_event(6, rig.now - 90, GATE, 1));
    state
        .events
        .push(release_event(7, rig.now - 80, "other~ship~1", 1));
    fs::write(
        rig.path("logs/ship/old-4.setup.json"),
        r#"{"setup":"ready"}"#,
    )
    .unwrap();
    state
}

#[test]
fn cancelled_ship_still_reports_its_mismatch_once_after_another_is_ready() {
    let rig = Rig::new();
    let mut state = replay_mismatch_then_ready(&rig);
    state.events.push(
        json!({"seq":8,"at":rig.now - 70,"actor":"test","verb":"cancel",
        "event":{"verb":"cancel","card":GATE,"dependents":"keep","reason":"obsolete"},"opened":[]}),
    );
    state.demand = json!({"lanes":[lane("ship", &["next~ship~1"], 1, 0)]});
    let (stderr, starts) = replay_passes(&rig, &state, 2);
    assert_eq!(starts, 2, "{stderr}");
    assert_eq!(stderr.matches("wrong repository").count(), 1, "{stderr}");
    assert!(!rig.path("logs/ship/old-2.skipped").exists());

    // A one-off pass can also close the gate before the loop sees the failure.
    state.events.pop();
    prior_start(&mut state.events, "ship", rig.now - 70, GATE, 2);
    state.events.push(
        json!({"seq":10,"at":rig.now - 60,"actor":"test","verb":"verdict",
        "event":{"verb":"verdict","card":GATE,"generation":2,"verdict":"accept","findings":[]},
        "opened":[]}),
    );
    let (stderr, starts) = replay_pass(&rig, &state);
    assert_eq!(starts, 1, "{stderr}");
    assert_eq!(stderr.matches("wrong repository").count(), 1, "{stderr}");
    assert!(!rig.path("logs/ship/old-2.skipped").exists());
}

#[test]
fn mismatch_notice_precedes_demand_and_does_not_spend_the_skip() {
    let rig = Rig::new();
    let mut state = replay_mismatch_then_ready(&rig);
    for rows in [vec![], vec![lane("ship", &[GATE], 1, 1)]] {
        state.demand = json!({"lanes":rows});
        let (stderr, starts) = replay_pass(&rig, &state);
        assert_eq!(stderr.matches("wrong repository").count(), 1, "{stderr}");
        assert_eq!(starts, 0, "{stderr}");
        assert!(!rig.path("logs/ship/old-2.skipped").exists());
    }
    state.demand = json!({"lanes":[lane("ship", &[GATE], 1, 0)]});
    let mut faulted = rig.basic(Vec::new());
    faulted.demand.clone_from(&state.demand);
    faulted.events.clone_from(&state.events);
    for seq in 8..11 {
        faulted.events.push(start_event(seq, "ship", rig.now - 601));
    }
    let (stderr, starts) = replay_pass(&rig, &faulted);
    assert!(stderr.contains("3 starts in a row"), "{stderr}");
    assert_eq!(stderr.matches("wrong repository").count(), 1, "{stderr}");
    assert_eq!(starts, 0, "{stderr}");
    assert!(!rig.path("logs/ship/old-2.skipped").exists());

    assert_eq!(replay_pass(&rig, &state).1, 0);
    assert_eq!(replay_pass(&rig, &state).1, 1);
}

#[test]
fn a_ship_skipped_for_failed_setup_does_not_file_a_stall() {
    for recovered in [false, true] {
        let rig = Rig::new();
        let skipped = rig.path("logs/ship/old-2.skipped");
        let mut state = if recovered {
            // Another success cleared the backoff, but the skip is still due.
            replay_mismatch_then_ready(&rig)
        } else {
            // An earlier pass spent the skip, but setup is still in backoff.
            let mut state = replay_mismatch(&rig);
            state.events.push(release_event(4, rig.now - 90, GATE, 1));
            fs::write(&skipped, "").unwrap();
            state
        };
        for event in &mut state.events {
            event["at"] = json!(rig.now - 2 * 86400);
        }
        state.demand = json!({"lanes":[lane("ship", &["waiting~ship~1", GATE], 2, 0)]});
        let api = state.serve();
        let runner = rig.run(&api, "300");
        calls(&api, "/health", 1);
        let stderr = text(&runner.stop()).1;
        assert!(skipped.exists(), "{stderr}");
        assert!(requests(&api, START).is_empty(), "{stderr}");
        assert!(requests(&api, "/stalls").is_empty(), "{stderr}");
    }
}

#[test]
fn another_ready_ship_cannot_clear_the_mismatch_or_its_notice() {
    let rig = Rig::new();
    let state = replay_mismatch_then_ready(&rig);
    let (stderr, starts) = replay_pass(&rig, &state);
    assert!(stderr.contains("wrong repository"), "{stderr}");
    assert_eq!(starts, 0, "{stderr}");
    let (stderr, starts) = replay_pass(&rig, &state);
    assert!(!stderr.contains("wrong repository"), "{stderr}");
    assert_eq!(starts, 1, "{stderr}");
}

#[test]
fn a_pass_during_release_cannot_spend_the_ship_skip() {
    let rig = Rig::new();
    let state = replay_mismatch(&rig);
    let pass = Cell::new(0);
    let released = release_event(4, rig.now, GATE, 1);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            pass.set(pass.get() + 1);
            if pass.get() == 1 {
                return (200, json!({"lanes":[lane("ship", &[], 0, 0)]}).to_string());
            }
        }
        if events_read(req) && pass.get() > 1 {
            let mut entries = state.events.clone();
            entries.push(released.clone());
            return (
                200,
                json!({"lineage":"l-1", "page":"all", "entries":entries}).to_string(),
            );
        }
        if req.path.ends_with(START) {
            return (409, problem("nothing_claimable", "taken"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 3);
    let stderr = text(&runner.stop()).1;
    let mut pass = 0;
    let mut starts = Vec::new();
    for req in api.requests() {
        if req.path == DEMAND {
            pass += 1;
        } else if req.path.ends_with(START) {
            starts.push(pass);
        }
    }
    assert_eq!(starts, [3], "{stderr}");
}

/// A `gh` whose repository `r` has a green pull request at `head` and no merge queue, and whose
/// every other repository has a closed one.
pub(super) fn no_queue(rig: &Rig, head: &str) {
    for (file, state) in [("open", "OPEN"), ("closed", "CLOSED")] {
        let pull = json!({"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":{
            "id":"PR","state":state,"mergeable":"MERGEABLE","baseRefName":"main",
            "headRefOid":head,"isMergeQueueEnabled":false,"mergeCommit":null,
            "mergeQueueEntry":null,"timelineItems":{"nodes":[]}}}}});
        fs::write(rig.path(&format!("home/{file}")), pull.to_string()).unwrap();
    }
    tool(
        &rig.path("bin"),
        "gh",
        r#"
case "$*" in
  *"query Pull"*"owner=o "*"name=r "*"number=7"*)
    state=open
    if test -f "$HOME/state"; then state=$(cat "$HOME/state"); fi
    echo "$state" >> "$HOME/pulls"
    if test -f "$HOME/next"; then mv "$HOME/next" "$HOME/state"; fi
    if test "$state" = slow; then sleep 45; fi
    if test "$state" = unreadable; then echo 'forge down' >&2; exit 1; fi
    cat "$HOME/$state" ;;
  "run list -R o/r --commit "*)
    echo "$*" >> "$HOME/workflows"
    echo '[{"databaseId":9,"workflowName":"CI","status":"completed","conclusion":"success"}]' ;;
  *"query Pull"*) cat "$HOME/closed" ;;
  "api repos/"*"/rules/branches/main --paginate --slurp") echo '[[]]' ;;
  "pr checks "*) echo '[{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]' ;;
  *) exit 4 ;;
esac
"#,
    );
}

pub(super) fn noted(card: &str) -> (u16, String) {
    let receipt = json!({"kind":"noted","card":card});
    let reply = json!({"repeated":false,"receipt":receipt,"opened":[]});
    (200, reply.to_string())
}

/// A card in a repository with no way to land waits, and the lane's one slot goes to
/// the card behind it.
#[test]
fn a_repository_with_no_queue_holds_its_own_card_and_not_the_lane() {
    let rig = Rig::new();
    configure(&rig, 6);
    ship_capacity(&rig, 1);
    rig.github("o/two", "origin.git");
    let state = rig.basic(Vec::new());
    no_queue(&rig, &state.base);
    let settled = RefCell::new(BTreeSet::new());
    let api = StandIn::start(move |req, _| {
        let path = req.path.as_str();
        let card = path
            .split("/claim-")
            .nth(1)
            .and_then(|p| p.split('/').next());
        if path == DEMAND {
            let settled = settled.borrow();
            let left: Vec<_> = ["one", "two"]
                .into_iter()
                .filter(|card| !settled.contains(*card))
                .collect();
            return (
                200,
                json!({"lanes":[lane("ship", &left, 1, 0)]}).to_string(),
            );
        }
        if path.ends_with(CLAIM) {
            let body = req.json();
            let card = body["card"].as_str().unwrap();
            let repo = if card == "one" { "o/r" } else { "o/two" };
            return ship_claim(card, card, repo, &state.base);
        }
        if path.contains("/cards/") {
            return gate(path.rsplit('/').next().unwrap());
        }
        if path.ends_with("/notes") {
            return noted(card.unwrap());
        }
        if path.ends_with("/release") || path.ends_with("/result") {
            settled.borrow_mut().insert(card.unwrap().to_owned());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    let result = calls(&api, "claim-two/result", 1)[0].json();
    let log = text(&runner.stop()).1;
    assert_eq!(result["verdict"], "fix", "{log}");
    let releases = requests(&api, "claim-one/release");
    assert_eq!(releases.len(), 1, "{log}");
    assert_eq!(releases[0].json()["until"], "pull");
    assert!(requests(&api, "/faults").is_empty(), "{log}");
    assert!(requests(&api, "/asks").is_empty(), "{log}");
    let claims: Vec<_> = requests(&api, CLAIM)
        .iter()
        .map(|r| r.json()["card"].clone())
        .collect();
    assert_eq!(claims, ["one", "two"], "{log}");
}

/// The settings name no direct repository: the ship worker reads the grant on main, lands the
/// reviewed head as one commit there and waits for the named workflow, with no queue.
#[test]
fn the_loop_lands_a_direct_repository_as_one_commit_on_main() {
    let (rig, result, head, before) = loop_lands("", false);
    let origin = rig.path("one/origin.git");
    let landed = sh(&origin, &["rev-parse", "refs/heads/main"]);
    assert_eq!(result["verdict"], "accept", "{result}");
    assert_eq!(result["merge_commit"], landed.as_str());
    assert_eq!(sh(&origin, &["rev-parse", &format!("{landed}^")]), before);
    assert_eq!(
        sh(&origin, &["rev-parse", &format!("{landed}^{{tree}}")]),
        sh(&origin, &["rev-parse", &format!("{head}^{{tree}}")])
    );
    let closed = fs::read_to_string(rig.path("home/one-closed")).unwrap();
    assert!(closed.contains(&landed), "{closed}");
}

/// The loop hands its ship worker `direct_wait_minutes`, with no other ship setting beside it.
#[test]
fn the_loop_bounds_a_direct_landings_wait_by_the_settings() {
    let (rig, result, ..) = loop_lands("direct_wait_minutes = 2\n", false);
    let reason = result["reason"].as_str().unwrap();
    assert!(
        reason.contains("the runs of ci on it did not finish in 2 minutes"),
        "{reason}"
    );
    assert!(!rig.path("home/one-closed").exists());
}

#[test]
fn direct_workflow_read_retries_wake_before_the_landing_receipt() {
    let (rig, result, ..) = loop_lands("", true);
    assert_eq!(result["verdict"], "accept", "{result}");
    assert!(rig.path("home/one-closed").exists());
}

/// A loop's one ship to a repository that grants direct commits: what it reported, the
/// reviewed head, and main before it. Its run is in progress at the first read, and passes at
/// the next successful read unless `setting`, a line for `[lanes.ship]`, is given.
fn loop_lands(setting: &str, retry: bool) -> (Rig, Value, String, String) {
    let rig = Rig::new();
    configure(&rig, 6);
    ship_capacity(&rig, 1);
    let origin = rig.path("one/origin.git");
    let mut settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    settings.push_str(&format!(
        "{setting}\n[repositories]\n\"O/one\" = {origin:?}\n"
    ));
    rig.settings(&settings);
    if !setting.is_empty() {
        fs::write(rig.path("home/stuck"), "").unwrap();
    }
    if retry {
        fs::write(rig.path("home/retry"), "").unwrap();
    }
    let grant = "repository = 'O/one'\nworkflows = ['ci']\n";
    let files = [("source", "one"), (DIRECT_GRANT.0, grant)];
    let work = repository(&rig.path("one"), &files);
    sh(&work, &["push", "-q", "origin", "main"]);
    let before = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["checkout", "-qb", "change"]);
    fs::write(work.join("reviewed"), "one").unwrap();
    sh(&work, &["add", "reviewed"]);
    sh(&work, &["commit", "-qm", "reviewed"]);
    let head = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
    let pull = json!({"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":{
        "id":"one", "state":"OPEN", "mergeable":"MERGEABLE", "baseRefName":"main",
        "headRefOid":head, "isMergeQueueEnabled":false, "mergeCommit":null,
        "mergeQueueEntry":null, "timelineItems":{"nodes":[]}}}}});
    fs::write(rig.path("home/one-open"), pull.to_string()).unwrap();
    tool(
        &rig.path("bin"),
        "gh",
        r#"
case "$*" in
  *"query Pull"*) cat "$HOME/one-open" ;;
  "run list -R O/one --commit "*)
    if test -e "$HOME/stuck" || ! test -e "$HOME/listed"; then
      touch "$HOME/listed"
      echo '[{"databaseId":1,"workflowName":"ci","status":"in_progress","conclusion":""}]'
    elif test -f "$HOME/retry" && ! test -f "$HOME/failed"; then
      touch "$HOME/failed"
      echo unavailable >&2
      exit 1
    else
      if test -f "$HOME/retry"; then
        touch "$HOME/retrying"
        while test -d "$HOME" && ! test -f "$HOME/recovered"; do sleep .02; done
      fi
      echo '[{"databaseId":1,"workflowName":"ci","status":"completed","conclusion":"success"}]'
    fi ;;
  "api repos/O/one/compare/"*"...main --jq .status") echo ahead ;;
  "pr close 7 -R O/one --comment "*) echo "$*" > "$HOME/one-closed" ;;
  *) exit 4 ;;
esac
"#,
    );
    let state = RefCell::new(rig.basic(vec![lane("ship", &["one"], 1, 0)]));
    let now = rig.now;
    let reviewed = head.clone();
    let api = StandIn::start(move |req, _| {
        let path = req.path.as_str();
        let mut state = state.borrow_mut();
        if path.ends_with(CLAIM) {
            let launch = &req.json()["launch"];
            let mut start = start_event(2, "ship", now);
            start["launch"] = launch.clone();
            state
                .events
                .extend([start, claim_event(3, "ship", now, launch, "one", 1)]);
            return ship_claim("one", "one", "O/one", &reviewed);
        }
        if path.ends_with("/landing") {
            return marked(req);
        }
        if path.contains("/cards/") {
            return gate(path.rsplit('/').next().unwrap());
        }
        let receipt = match path.rsplit('/').next() {
            Some("notes") => json!({"kind":"noted","card":"one"}),
            Some("result") => json!({"kind":"judged","card":"one","verdict":"accept"}),
            Some("asks") => json!({"kind":"asked","card":"one","bug":"bug-1"}),
            _ => return state.answer(req),
        };
        (
            200,
            json!({"repeated":false,"receipt":receipt,"opened":[]}).to_string(),
        )
    });
    let mut command = blocked::at(&rig, &api, now);
    command
        .env("CM_SHIP_MINUTE_MS", "200")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid");
    let runner = rig.run_with(command, "1");
    if retry {
        until(|| rig.path("home/retrying").exists().then_some(()));
        until(|| {
            rig.status()["ship_workers"][0]["launch"]
                .is_string()
                .then_some(())
        });
        let wake = blocked::wake(&rig, now, "one", "ship", "workflows");
        assert_eq!(wake["expected_head"], head);
        assert!(requests(&api, "/result").is_empty());
        fs::write(rig.path("home/recovered"), "").unwrap();
    }
    let reported = || {
        let sent = [
            requests(&api, "claim-one/result"),
            requests(&api, "claim-one/asks"),
        ];
        sent.concat().first().map(|report| report.json())
    };
    let result = until(reported);
    runner.stop();
    (rig, result, head, before)
}

pub(super) const PULL: &str = "https://forge.example.invalid/o/r/pull/7";
const LAND: &str = "change~land~1";
const BUG: &str = "change~land~1~bug~1";

/// Let ship write the question, then restart with its bug still on the board.
fn hand_merge_ask() -> (Rig, Api, String) {
    merge_ask(&[])
}

fn reviewed(files: &[(&str, &str)]) -> (Rig, String) {
    let rig = Rig::new();
    rig.configure(&[("triage", "codex-exec", "model-a", "high")]);
    configure(&rig, 6);
    let work = rig.path("work");
    if !files.is_empty() {
        commit(&work, files, "grant");
    }
    fs::write(work.join("reviewed"), "yes").unwrap();
    sh(&work, &["add", "reviewed"]);
    sh(&work, &["commit", "-qm", "reviewed"]);
    let head = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
    no_queue(&rig, &head);
    (rig, head)
}

fn merge_ask(files: &[(&str, &str)]) -> (Rig, Api, String) {
    let (rig, head) = reviewed(files);
    let mut state = rig.basic(vec![lane("ship", &[LAND], 1, 0)]);
    state.base = head.clone();
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        p if p.ends_with(CLAIM) => ship_claim(LAND, "gate", "o/r", &state.base),
        p if p.contains("/cards/") => gate(LAND),
        p if p.ends_with("/notes") => noted(LAND),
        p if p.ends_with("/release") => (400, problem("bad_request", "unknown field until")),
        _ => state.answer(req),
    });
    let runner = rig.run(&api, "60");
    let reason = calls(&api, "/asks", 1)[0].json()["reason"].clone();
    runner.stop();
    assert!(
        reason.as_str().unwrap().contains("to be merged by hand"),
        "{reason}"
    );
    let releases = requests(&api, "/release");
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].json(), json!({"until":"pull", "note":reason}));
    let merge = squash(&rig);
    let mut state = rig.basic(vec![lane("triage", &[BUG], 1, 0)]);
    state.base = head;
    state.events = vec![
        json!({"seq":1,"at":rig.now - 2*86400,"actor":"ship","verb":"ask",
        "event":{"verb":"ask","card":LAND,"generation":1,"reason":reason},
        "receipt":{"kind":"asked","card":LAND,"bug":BUG},"opened":[BUG]}),
    ];
    tool(
        &rig.path("bin"),
        "gh",
        r#"
case "$*" in
  *"query Pull"*"owner=o "*"name=r "*"number=7"*)
    echo read >> "$HOME/reads"
    cat "$HOME/$(cat "$HOME/state")" ;;
  *) exit 4 ;;
esac
"#,
    );
    (rig, state, merge)
}

fn squash(rig: &Rig) -> String {
    let work = rig.path("work");
    let merge = sh(
        &work,
        &[
            "commit-tree",
            &sh(&work, &["write-tree"]),
            "-p",
            "HEAD^",
            "-m",
            "squash",
        ],
    );
    sh(&work, &["push", "-q", "origin", &format!("{merge}:main")]);
    let mut merged: Value =
        serde_json::from_slice(&fs::read(rig.path("home/open")).unwrap()).unwrap();
    let pull = &mut merged["data"]["repository"]["pullRequest"];
    pull["state"] = json!("MERGED");
    pull["mergeCommit"] = json!({"oid":merge});
    fs::write(rig.path("home/merged"), merged.to_string()).unwrap();
    merge
}

fn held_gate(state: &str, bug: &str) -> (u16, String) {
    let mut b = board(json!([]));
    b["cards"] = json!([
        {"lane":"ship","card":LAND,"state":"planned","subject":"change","stale":[],
            "waits_on":[{"lane":"triage","card":bug}]},
        {"lane":"triage","card":"unrelated-bug","subject":"unrelated","state":"working",
            "stale":[],"waits_on":[]},
        {"lane":"triage","card":bug,"subject":LAND,"state":state,"stale":[],"waits_on":[]}
    ]);
    (200, b.to_string())
}

#[test]
fn a_refused_resume_counts_only_after_the_hand_merge() {
    let (rig, state, _) = hand_merge_ask();
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        BOARD => held_gate("planned", BUG),
        p if p.ends_with("/starts") => (409, problem("nothing_claimable", "try again")),
        _ => state.answer(req),
    });
    for (i, pull) in ["open", "merged", "merged"].into_iter().enumerate() {
        fs::write(rig.path("home/state"), pull).unwrap();
        let runner = rig.run_with(blocked::at(&rig, &api, 1000 * (i as u64 + 1)), "60");
        calls(&api, "/health", i + 1);
        runner.stop();
        assert_eq!(requests(&api, "/starts").len(), i);
        if i == 0 {
            assert!(rig.status()["blocked_starts"].is_null());
        } else {
            assert_eq!(rig.status()["blocked_starts"][0]["since"], 2000);
        }
    }
    assert!(requests(&api, "/claims").is_empty());
}

#[test]
fn a_local_finish_holds_the_hand_merge_resume() {
    let (rig, state, _) = hand_merge_ask();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!("[run]\nspend_limit_usd = 1\n{settings}"));
    fs::write(rig.path("home/state"), "merged").unwrap();
    let path = rig.path("state/cm/spend.jsonl");
    let api = StandIn::start(move |req, _| {
        if board_read(req) {
            spend::record(&path, Some(1.));
            return held_gate("planned", BUG);
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    logging::has(&log, &["cm run: owner note:", "spent $1.00"]);
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    assert!(requests(&api, "/claims").is_empty(), "{log}");
}

#[test]
fn the_loop_waits_for_a_hand_merge_then_resumes_once_and_ships() {
    resumes_and_ships(
        hand_merge_ask(),
        "the base branch main has no merge queue, and main has no .cm-direct.toml to land without one",
    );
}

#[test]
fn the_loop_resumes_a_by_hand_path_after_the_maintainer_merges() {
    resumes_and_ships(
        merge_ask(&[(
            DIRECT_GRANT.0,
            "repository = 'o/r'\nby_hand = ['reviewed']\n",
        )]),
        r#".cm-direct.toml on main leaves these paths to the maintainer: "reviewed""#,
    );
}

fn pull_fact(head: &str) -> Value {
    json!({"key":format!("pull-7-{head}"),"kind":"pull","repo":"o/r","pull":PULL,
        "commit":head,"since":10,"answer":"unknown"})
}

fn pull_api(rig: &Rig, head: &str, parked: bool) -> StandIn {
    pull_api_with(rig, head, parked, json!([pull_fact(head)]), || {})
}

fn pull_api_with(
    rig: &Rig,
    head: &str,
    parked: bool,
    wanted: Value,
    on_report: impl Fn() + Send + 'static,
) -> StandIn {
    let state = rig.basic(vec![lane("ship", &[LAND], 1, 0)]);
    let key = pull_fact(head)["key"].clone();
    let mut held = lane("ship", &[], 1, 0);
    held["outside"] = json!({(LAND):[{"met":false,"pull":PULL}]});
    let reviewed = head.to_owned();
    let opened = Cell::new(!parked);
    StandIn::start(move |req, _| match req.path.as_str() {
        DEMAND if !opened.get() => (200, json!({"lanes":[held]}).to_string()),
        FACTS if !opened.get() && req.method == "GET" => (
            200,
            json!({"lineage":"l-1","at":100,"pass":1,"wanted":wanted}).to_string(),
        ),
        FACTS if !opened.get() => {
            on_report();
            if req.json()["readings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|read| read["key"] == key && read["answer"] == "yes")
            {
                opened.set(true);
                (200, state.demand.to_string())
            } else {
                (200, json!({"lanes":[held]}).to_string())
            }
        }
        p if p.ends_with(CLAIM) => ship_claim(LAND, "gate", "o/r", &reviewed),
        p if p.contains("/cards/") => gate(LAND),
        p if p.ends_with("/notes") => noted(LAND),
        _ => state.answer(req),
    })
}

/// Only a yes on the current question makes the gate claimable on the
/// next demand read after PUT facts.
#[track_caller]
fn pull_pass(rig: &Rig, head: &str, answer: Option<&str>, end: &str) -> Value {
    let api = pull_api(rig, head, answer.is_some());
    let resumes = answer == Some("yes");
    let runner = rig.run(&api, if resumes { "1" } else { "60" });
    calls(&api, FACTS, 2);
    if let Some(answer) = answer {
        let read = &requests(&api, FACTS)[1].json()["readings"][0];
        assert_eq!(read["key"], format!("pull-7-{head}"));
        assert_eq!(read["answer"], answer, "{read}");
        if answer == "unknown" {
            assert!(
                read["reason"].as_str().unwrap().contains("forge down"),
                "{read}"
            );
        }
    }
    let finishes = || {
        api.requests()
            .into_iter()
            .filter(|r| {
                ["/release", "/asks", "/result"]
                    .iter()
                    .any(|s| r.path.ends_with(s))
            })
            .collect::<Vec<_>>()
    };
    if !end.is_empty() {
        until(|| (!finishes().is_empty()).then_some(()));
    }
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    if resumes {
        assert!(requests(&api, DEMAND).len() >= 2, "{log}");
    } else {
        assert_eq!(requests(&api, DEMAND).len(), 1, "{log}");
        assert_eq!(requests(&api, FACTS).len(), 2, "{log}");
    }
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
    let starts = usize::from(!end.is_empty());
    assert_eq!(requests(&api, "/starts").len(), starts, "{log}");
    assert_eq!(requests(&api, "/claims").len(), starts, "{log}");
    let sent = finishes();
    assert_eq!(sent.len(), starts, "{log}");
    if end.is_empty() {
        return Value::Null;
    }
    let body = sent[0].json();
    assert!(sent[0].path.ends_with(end), "{body} {log}");
    if end == "/release" {
        assert_eq!(body["until"], "pull");
        assert!(
            body["note"]
                .as_str()
                .unwrap()
                .contains(&format!("o/r#7 at {head}")),
            "{body}"
        );
    }
    body
}

#[test]
fn a_pull_wait_frees_ship_until_the_merge_and_checks_its_workflows() {
    let (rig, head) = reviewed(&[(
        DIRECT_GRANT.0,
        "repository = 'o/r'\nby_hand = ['reviewed']\nworkflows = ['CI']\n",
    )]);
    let wait = pull_pass(&rig, &head, None, "/release");
    assert!(
        wait["note"]
            .as_str()
            .unwrap()
            .contains("leaves these paths to the maintainer")
    );
    fs::write(rig.path("home/pulls"), "").unwrap();
    pull_pass(&rig, &head, Some("no"), "");
    fs::write(rig.path("home/state"), "unreadable").unwrap();
    pull_pass(&rig, &head, Some("unknown"), "");
    assert_eq!(
        fs::read_to_string(rig.path("home/pulls")).unwrap(),
        "open\nunreadable\n"
    );
    let merge = squash(&rig);
    fs::write(rig.path("home/state"), "merged").unwrap();
    let result = pull_pass(&rig, &head, Some("yes"), "/result");
    assert_eq!(result["verdict"], "accept");
    assert_eq!(result["merge_commit"], merge);
    assert!(
        fs::read_to_string(rig.path("home/workflows"))
            .unwrap()
            .contains(&format!("--commit {merge}"))
    );
}

#[test]
fn a_pull_wait_refuses_a_merge_with_other_changes() {
    let (rig, head) = reviewed(&[]);
    pull_pass(&rig, &head, None, "/release");
    fs::write(rig.path("work/other"), "extra").unwrap();
    sh(&rig.path("work"), &["add", "other"]);
    let merge = squash(&rig);
    fs::write(rig.path("home/state"), "merged").unwrap();
    let ask = pull_pass(&rig, &head, Some("yes"), "/asks");
    let why = ask["reason"].as_str().unwrap();
    assert!(
        why.contains(&merge) && why.contains("its tree is not the reviewed head"),
        "{why}"
    );
}

#[test]
fn a_pull_wait_resumes_on_close_and_waits_again_if_reopened() {
    let (rig, head) = reviewed(&[]);
    let wait = pull_pass(&rig, &head, None, "/release");
    fs::write(rig.path("home/state"), "closed").unwrap();
    fs::write(rig.path("home/next"), "open").unwrap();
    assert_eq!(pull_pass(&rig, &head, Some("yes"), "/release"), wait);
    pull_pass(&rig, &head, Some("no"), "");
    fs::write(rig.path("home/state"), "closed").unwrap();
    let result = pull_pass(&rig, &head, Some("yes"), "/result");
    assert_eq!(result["verdict"], "fix");
    assert!(
        result["findings"]
            .to_string()
            .contains("closed without a merge"),
        "{result}"
    );
}

#[test]
fn a_pull_wait_uses_the_new_submission_on_the_same_pull() {
    let (rig, head) = reviewed(&[]);
    pull_pass(&rig, &head, None, "/release");
    pull_pass(&rig, &head, Some("no"), "");
    let work = rig.path("work");
    fs::write(work.join("reviewed"), "again").unwrap();
    sh(&work, &["commit", "-qam", "second submission"]);
    let next = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
    no_queue(&rig, &next);
    pull_pass(&rig, &next, None, "/release");
    pull_pass(&rig, &next, Some("no"), "");
}

#[test]
fn a_merge_during_the_last_check_needs_no_pull_wait() {
    let (rig, head) = reviewed(&[(
        DIRECT_GRANT.0,
        "repository = 'o/r'\nby_hand = ['reviewed']\n",
    )]);
    let merge = squash(&rig);
    fs::write(rig.path("home/next"), "merged").unwrap();
    let result = pull_pass(&rig, &head, None, "/result");
    assert_eq!(result["verdict"], "accept");
    assert_eq!(result["merge_commit"], merge);
}

#[test]
fn a_slow_pull_read_can_be_stopped_or_time_out_without_starting_ship() {
    let (rig, head) = reviewed(&[]);
    let api = pull_api(&rig, &head, true);
    fs::write(rig.path("home/state"), "slow").unwrap();
    let runner = rig.run(&api, "60");
    until(|| rig.path("home/pulls").exists().then_some(()));
    runner.stop();
    assert_eq!(requests(&api, FACTS).len(), 1);

    let mut cmd = rig.cmd(&api);
    cmd.env("CM_TEST_FACTS_MS", "500");
    let runner = rig.run_with(cmd, "60");
    let report = calls(&api, FACTS, 3)[2].json();
    calls(&api, "/health", 1);
    runner.stop();
    let read = &report["readings"][0];
    assert_eq!(read["answer"], "unknown");
    assert!(
        read["reason"].as_str().unwrap().contains("timed out"),
        "{read}"
    );
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn a_live_timeout_still_wakes_ship_for_a_reviewed_merge() {
    mixed_waits("merged");
}

#[test]
fn a_live_timeout_still_wakes_ship_for_a_closed_pull() {
    mixed_waits("closed");
}

#[test]
fn a_live_timeout_keeps_an_unreadable_pull_waiting() {
    mixed_waits("unreadable");
}

#[test]
fn a_pull_timeout_keeps_a_healthy_live_reading() {
    mixed_waits("slow");
}

fn mixed_waits(state: &str) {
    let (rig, head) = reviewed(&[(
        DIRECT_GRANT.0,
        "repository = 'o/r'\nby_hand = ['reviewed']\nworkflows = ['CI']\n",
    )]);
    let merge = (state == "merged").then(|| squash(&rig));
    fs::write(rig.path("home/state"), state).unwrap();
    fs::rename(rig.path("bin/gh"), rig.path("bin/ship-gh")).unwrap();
    let (_argo, live, held) = release::live_for_ship(&rig, state != "slow");
    fs::rename(rig.path("bin/gh"), rig.path("bin/release-gh")).unwrap();
    tool(
        &rig.path("bin"),
        "gh",
        r#"
case "$*" in
  *"query Pull"*|*"o/r"*) exec ship-gh "$@" ;;
  *) exec release-gh "$@" ;;
esac
"#,
    );
    let pull = pull_fact(&head);
    let mut other = pull.clone();
    other["key"] = json!("another-pull-key");
    // Ask for the held reading first in either direction.
    let wanted = if held.is_some() {
        json!([live, pull, other])
    } else {
        json!([pull, other, live])
    };
    let pulls = rig.path("home/pulls");
    let (send, before_put) = mpsc::channel();
    let api = pull_api_with(&rig, &head, true, wanted, move || {
        send.send(fs::read_to_string(&pulls)).unwrap();
    });
    let mut cmd = rig.cmd(&api);
    cmd.env("CM_TEST_FACTS_MS", "500");
    let runner = rig.run_with(cmd, "2");
    let facts = calls(&api, FACTS, 2);
    assert_eq!(facts[0].method, "GET");
    assert_eq!(facts[1].method, "PUT");
    if let Some(held) = held {
        held.entered();
        held.release();
    }
    let report = facts[1].json();
    let readings = report["readings"].as_array().unwrap();
    assert_eq!(readings.len(), 3, "{report}");
    let sample = |key: &str| readings.iter().find(|r| r["key"] == key).unwrap();
    let live = sample("running");
    let pull = sample(pull["key"].as_str().unwrap());
    let other = sample("another-pull-key");
    let wakes = matches!(state, "merged" | "closed");
    let expected = if wakes { "yes" } else { "unknown" };
    assert_eq!(pull["answer"], expected, "{report}");
    assert_eq!(other["answer"], expected, "{report}");
    let timeout = if state == "slow" {
        assert_eq!(live["answer"], "yes", "{report}");
        pull
    } else {
        assert_eq!(live["answer"], "unknown", "{report}");
        live
    };
    assert!(
        timeout["reason"].as_str().unwrap().contains("timed out"),
        "{report}"
    );
    if state == "unreadable" {
        assert!(
            pull["reason"].as_str().unwrap().contains("forge down"),
            "{report}"
        );
    }
    assert_eq!(
        before_put.recv_timeout(WAIT).unwrap().unwrap(),
        format!("{state}\n")
    );

    // A worker pass can read demand while the report is still in flight.
    // Wait through the first dispatch after PUT even if ship stays parked.
    let put = api
        .requests()
        .iter()
        .position(|r| r.path == FACTS && r.method == "PUT")
        .unwrap();
    until(|| {
        api.requests()[put + 1..]
            .iter()
            .skip_while(|r| r.path != DEMAND)
            .any(|r| r.path == "/health")
            .then_some(())
    });
    if wakes {
        calls(&api, "/result", 1);
    }
    let log = text(&runner.stop()).1;
    let all = api.requests();
    let mut after = all[put + 1..]
        .iter()
        .filter(|r| r.path == FACTS || r.path == DEMAND || r.path.ends_with(START));
    assert_eq!(after.next().unwrap().path, DEMAND, "{log}");
    assert_eq!(requests(&api, START).len(), usize::from(wakes), "{log}");
    assert_eq!(requests(&api, CLAIM).len(), usize::from(wakes), "{log}");
    if wakes {
        assert!(after.next().unwrap().path.ends_with(START), "{log}");
        let result = requests(&api, "/result")[0].json();
        if let Some(merge) = merge {
            assert_eq!(result["verdict"], "accept", "{result}");
            assert_eq!(result["merge_commit"], merge);
            assert!(
                fs::read_to_string(rig.path("home/workflows"))
                    .unwrap()
                    .contains(&format!("--commit {merge}"))
            );
        } else {
            assert_eq!(result["verdict"], "fix", "{result}");
            assert!(
                result["findings"]
                    .to_string()
                    .contains("closed without a merge"),
                "{result}"
            );
        }
        assert_eq!(
            fs::read_to_string(rig.path("home/pulls")).unwrap(),
            format!("{state}\n{state}\n")
        );
    }
}

#[test]
fn a_lost_pull_wait_reply_retries_the_release_without_asking() {
    let (rig, head) = reviewed(&[]);
    let state = rig.basic(vec![lane("ship", &[LAND], 1, 0)]);
    let lost = Cell::new(false);
    let api = StandIn::start_with(move |req, _| match req.path.as_str() {
        p if p.ends_with(CLAIM) => ship_claim(LAND, "gate", "o/r", &head).into(),
        p if p.contains("/cards/") => gate(LAND).into(),
        p if p.ends_with("/notes") => noted(LAND).into(),
        p if p.ends_with("/release") && !lost.replace(true) => Reply::Disconnect,
        _ => state.answer(req).into(),
    });
    let runner = rig.run(&api, "60");
    let releases = calls(&api, "/release", 2);
    runner.stop();
    assert_eq!(releases[0].json()["until"], "pull");
    assert_eq!(releases[0].body, releases[1].body);
    assert!(requests(&api, "/asks").is_empty());
}

fn resumes_and_ships((rig, state, merge): (Rig, Api, String), cause: &str) {
    let file = rig.path("home/state");
    let pass = Cell::new(0);
    let resumed = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        match path {
            DEMAND if resumed.get() => {
                return (
                    200,
                    json!({"lanes":[lane("ship", &[LAND], 1, 0)]}).to_string(),
                );
            }
            DEMAND => {
                pass.set(pass.get() + 1);
                fs::write(&file, if pass.get() < 3 { "open" } else { "merged" }).unwrap();
            }
            BOARD if !resumed.get() => return held_gate("planned", BUG),
            p if p.ends_with("/triage/claims") => {
                assert_eq!(pass.get(), 3);
                let mut reply = claimed(req, req.json()["base"].as_str().unwrap());
                reply["card_kind"] = json!("bug");
                return (200, reply.to_string());
            }
            p if p.ends_with(&format!("claim-{BUG}/result")) => resumed.set(true),
            p if p.ends_with(CLAIM) => return ship_claim(LAND, "gate", "o/r", &state.base),
            p if p.contains("/cards/") => return gate(LAND),
            _ => {}
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    let result = calls(&api, "claim-gate/result", 1)[0].json();
    let log = text(&runner.stop()).1;
    assert_eq!(result["verdict"], "accept", "{log}");
    assert_eq!(result["merge_commit"], merge);
    assert_eq!(log.matches("o/r#7").count(), 1, "{log}");
    assert_eq!(
        fs::read_to_string(rig.path("home/reads"))
            .unwrap()
            .lines()
            .count(),
        4
    );
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
    assert!(!rig.path("home/gauge-calls").exists(), "{log}");
    assert_eq!(requests(&api, "/triage/starts").len(), 1);
    let claims = requests(&api, "/triage/claims");
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].json()["card"], BUG);
    assert_eq!(claims[0].json()["base"], merge);
    let answers = requests(&api, &format!("claim-{BUG}/result"));
    assert_eq!(answers.len(), 1);
    let answer = answers[0].json();
    assert_eq!(answer["result"], "resume");
    assert_eq!(answer["revision"]["commit"], merge);
    let reason = answer["reason"].as_str().unwrap();
    assert!(reason.contains(cause), "{reason}");
    assert!(
        reason.contains(&format!("The maintainer merged o/r#7 as {merge}")),
        "{reason}"
    );
    assert!(reason.contains("Ship can now check its tree"), "{reason}");
}

#[test]
fn repository_triage_gives_the_last_hourly_start_to_the_family_agent() {
    let (rig, mut state, _) = hand_merge_ask();
    fs::write(rig.path("home/state"), "merged").unwrap();
    rig.settings(&(default_harnesses() + &rig.lane_settings("triage", "ceiling = 1")));
    let root = repositories::filed(&rig, "root", "o/first");
    let change = repositories::filed(&rig, "change", "o/r");
    state.demand = json!({"lanes":[lane("triage", &[BUG, "first"], 2, 0)]});
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/health" => named::health("0.2.11"),
        BOARD => {
            let mut board: Value = serde_json::from_str(&held_gate("planned", BUG).1).unwrap();
            let mut bug = named::card("first", "triage");
            bug["subject"] = json!("root");
            board["cards"][1] = bug;
            (200, board.to_string())
        }
        "/v1/epochs/demo/cards/root" => (200, root.clone()),
        "/v1/epochs/demo/cards/change" => (200, change.clone()),
        p if p.ends_with(LAND) => gate(LAND),
        p if p.ends_with(BUG) => working_bug(1, true),
        p if p.ends_with("/triage/claims") => (409, problem("nothing_claimable", "taken")),
        _ => state.answer(req),
    });
    let runner = rig.run_with_args(
        rig.cmd(&api),
        "60",
        &["--card", "root", "--repo", "o/first"],
    );
    let claim = calls(&api, "/triage/claims", 1)[0].json();
    let log = text(&runner.stop()).1;
    assert_eq!(claim["card"], "first", "{log}");
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
}

#[test]
fn a_motorcade_names_the_open_hand_merge_and_releases_the_loop() {
    let (rig, state, _) = hand_merge_ask();
    let file = rig.path("home/state");
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/health" => named::health("0.2.11"),
        BOARD => {
            pass.set(pass.get() + 1);
            // Bound a broken run and distinguish a failed read from a blocker.
            if pass.get() > 4 {
                return named::live(json!([]));
            }
            fs::write(
                &file,
                if pass.get() == 1 {
                    "unreadable"
                } else {
                    "open"
                },
            )
            .unwrap();
            held_gate("planned", BUG)
        }
        "/v1/epochs/demo/cards/unrelated" => (200, adjudicate::yield_view("unrelated").to_string()),
        p if p.ends_with(LAND) => gate(LAND),
        _ => state.answer(req),
    });
    let runner = rig.run_with_args(rig.cmd(&api), "1", &["--card", LAND]);
    let log = text(&runner.finish()).1;
    assert!(log.contains("cannot check the hand merge"), "{log}");
    assert!(
        log.contains(&format!("{BUG} needs the maintainer to merge o/r#7")),
        "{log}"
    );
    assert!(log.contains(&format!("{LAND} waits on {BUG}")), "{log}");
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    assert!(requests(&api, "/claims").is_empty(), "{log}");
}

fn working_bug(until: u64, cut: bool) -> (u16, String) {
    let mut view = expired_view(&json!("old-2"), until);
    view["line"] = json!({"lane":"triage","card":BUG,"subject":LAND,"state":"working",
        "stale":[],"waits_on":[]});
    view["detail"]["role"] = json!({"kind":"bug","why":"ask"});
    view["detail"]["standing"]["cut"] = json!(cut);
    (200, view.to_string())
}

#[test]
fn a_restarted_loop_resumes_a_hand_merge_once_after_the_claim_ends() {
    for cut in [false, true] {
        let (rig, mut state, merge) = hand_merge_ask();
        prior_start(&mut state.events, "triage", rig.now - 7200, BUG, 3);
        fs::write(rig.path("home/state"), "merged").unwrap();
        let resumed = Cell::new(false);
        let api = StandIn::start(move |req, _| match req.path.as_str() {
            BOARD if !resumed.get() => held_gate("working", BUG),
            p if p.ends_with(LAND) => gate(LAND),
            p if p.ends_with(BUG) => working_bug(if cut { 4_000_000_000 } else { 1 }, cut),
            p if p.ends_with("/triage/claims") => {
                let mut reply = claimed(req, &state.base);
                reply["card_kind"] = json!("bug");
                reply["generation"] = json!(4);
                (200, reply.to_string())
            }
            p if p.ends_with("/result") => {
                resumed.set(true);
                state.answer(req)
            }
            _ => state.answer(req),
        });
        let runner = rig.run(&api, "1");
        calls(&api, "/health", 3);
        let log = text(&runner.stop()).1;
        let results = requests(&api, "/result");
        assert_eq!(results.len(), 1, "cut={cut}: {log}");
        assert_eq!(results[0].json()["result"], "resume");
        assert_eq!(results[0].json()["revision"]["commit"], merge);
        assert_eq!(requests(&api, "/triage/claims").len(), 1);
        assert!(!rig.path("home/gauge-calls").exists(), "{log}");
    }
}

#[test]
fn a_hand_merge_releases_a_descendant_bug_without_resuming_it() {
    let (rig, state, merge) = hand_merge_ask();
    fs::write(rig.path("home/state"), "merged").unwrap();
    let descendant = format!("{BUG}~bug~1");
    let claim = format!("claim-{descendant}");
    let release = format!("/{claim}/release");
    let api = StandIn::start(move |req, _| match req.path.split('?').next().unwrap() {
        BOARD => held_gate("planned", BUG),
        p if p.ends_with("/triage/claims") => {
            let mut reply = claimed(req, &merge);
            reply["card_kind"] = json!("bug");
            reply["card"] = json!(descendant);
            reply["claim"] = json!(claim);
            (200, reply.to_string())
        }
        p if p.ends_with(LAND) => gate(LAND),
        _ => state.answer(req),
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    let claims = requests(&api, "/triage/claims");
    assert_eq!(claims.len(), 1, "{log}");
    assert_eq!(claims[0].json()["card"], BUG);
    assert!(requests(&api, "/result").is_empty(), "{log}");
    let releases = requests(&api, &release);
    assert_eq!(releases.len(), 1, "{log}");
    assert_eq!(releases[0].json()["setup"], true, "{log}");
}

#[test]
fn a_hand_merge_claim_lost_to_triage_is_left_to_its_worker() {
    let (rig, state, _) = hand_merge_ask();
    let file = rig.path("home/state");
    let pass = Cell::new(0);
    let taken = Cell::new(false);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        // Even stale demand cannot put a working bug up for a second claim.
        DEMAND => {
            pass.set(pass.get() + 1);
            let name = if pass.get() < 3 {
                "unreadable"
            } else {
                "merged"
            };
            fs::write(&file, name).unwrap();
            (200, state.demand.to_string())
        }
        BOARD => held_gate(if taken.get() { "working" } else { "planned" }, BUG),
        p if p.ends_with(LAND) => gate(LAND),
        p if p.ends_with(BUG) => working_bug(4_000_000_000, false),
        p if p.ends_with("/triage/claims") => {
            taken.set(true);
            (
                409,
                problem("nothing_claimable", "another worker claimed it"),
            )
        }
        _ => state.answer(req),
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 4);
    let log = text(&runner.stop()).1;
    assert_eq!(
        log.matches("cannot check the hand merge").count(),
        1,
        "{log}"
    );
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
    assert_eq!(requests(&api, "/triage/claims").len(), 1, "{log}");
    assert!(
        !requests(&api, &format!("/cards/{BUG}")).is_empty(),
        "{log}"
    );
    assert!(requests(&api, "/result").is_empty());
    assert_eq!(
        fs::read_to_string(rig.path("home/reads")).unwrap(),
        "read\nread\nread\n"
    );
    assert!(!rig.path("home/gauge-calls").exists(), "{log}");
}

#[test]
fn a_second_ask_about_the_hand_merges_tree_goes_to_triage() {
    let (rig, mut state, merge) = hand_merge_ask();
    let other = "change~land~1~bug~2";
    state.demand = json!({"lanes":[lane("triage", &[other], 1, 0)]});
    state.events.push(json!({"seq":2,"at":rig.now,"actor":"ship","verb":"ask",
        "event":{"verb":"ask","card":LAND,"generation":2,
            "reason":format!("merged as {merge}, reviewed at {}: its tree is not the reviewed head put on its first parent", state.base)},
        "receipt":{"kind":"asked","card":LAND,"bug":other},"opened":[other]}));
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        BOARD => held_gate("planned", other),
        p if p.ends_with("/triage/claims") => (409, problem("nothing_claimable", "taken")),
        p if p.contains("/cards/") => gate(LAND),
        _ => state.answer(req),
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/triage/claims", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(
        requests(&api, "/triage/claims")[0].json()["card"],
        other,
        "{log}"
    );
    assert!(requests(&api, "/result").is_empty());
    assert!(!rig.path("home/reads").exists());
}

#[test]
fn an_open_hand_merge_leaves_the_only_slot_to_the_next_bug() {
    let (rig, mut state, _) = hand_merge_ask();
    fs::write(rig.path("home/state"), "open").unwrap();
    state.demand = json!({"lanes":[lane("triage", &[BUG, "other"], 1, 0)]});
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        BOARD => held_gate("planned", BUG),
        p if p.ends_with("/triage/claims") => (409, problem("nothing_claimable", "taken")),
        p if p.ends_with(LAND) => gate(LAND),
        _ => state.answer(req),
    });
    let once = rig
        .cmd(&api)
        .args(["run", "--once", "--no-ship"])
        .output()
        .unwrap();
    assert!(
        once.status.success() && text(&once).0.contains("triage: start 1 for other"),
        "{:?}",
        text(&once)
    );
    assert!(!rig.path("home/reads").exists());
    let runner = rig.run(&api, "60");
    let claims = calls(&api, "/triage/claims", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(claims[0].json()["card"], "other", "{log}");
    assert_eq!(
        fs::read_to_string(rig.path("home/reads")).unwrap(),
        "read\n"
    );
    assert!(
        requests(&api, "/stalls")
            .iter()
            .all(|r| r.json()["card"] != BUG)
    );
}

#[test]
fn only_a_closed_hand_merge_can_stall_behind_other_work() {
    let (rig, mut state, _) = hand_merge_ask();
    state.demand = json!({"lanes":[lane("triage", &["other", BUG], 1, 0)]});
    let file = rig.path("home/state");
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        DEMAND => {
            pass.set(pass.get() + 1);
            if pass.get() > 2 {
                return (200, json!({"lanes":[]}).to_string());
            }
            let name = if pass.get() == 1 { "open" } else { "closed" };
            fs::write(&file, name).unwrap();
            (200, state.demand.to_string())
        }
        BOARD => held_gate("planned", BUG),
        p if p.ends_with("/triage/claims") => (409, problem("nothing_claimable", "taken")),
        p if p.ends_with(LAND) => gate(LAND),
        _ => state.answer(req),
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    let log = text(&runner.stop()).1;
    let stalls = requests(&api, "/stalls");
    assert_eq!(stalls.len(), 1, "{log}");
    assert_eq!(stalls[0].json()["card"], BUG, "{log}");
    assert!(requests(&api, "/result").is_empty());
}

#[test]
fn a_dispatch_before_the_boundary_keeps_the_hand_merge_and_machine_checks() {
    let (rig, state, merge) = hand_merge_ask();
    fs::write(rig.path("home/state"), "open").unwrap();
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| match req.path.split('?').next().unwrap() {
        EVENTS_WAIT => (200, first.replace(false).to_string()),
        BOARD => held_gate("planned", BUG),
        p if p.contains("/cards/") => gate(LAND),
        p if p.ends_with("/triage/claims") => {
            let mut reply = claimed(req, req.json()["base"].as_str().unwrap());
            reply["card_kind"] = json!("bug");
            (200, reply.to_string())
        }
        _ => state.answer(req),
    });
    let began = Instant::now();
    let runner = rig.run(&api, "15");
    calls(&api, EVENTS_WAIT, 2);
    let reads = || {
        fs::read_to_string(rig.path("home/reads"))
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(reads(), 1);
    fs::write(rig.path("home/state"), "merged").unwrap();
    calls(&api, FACTS, 4);
    assert_eq!(reads(), 2);
    assert_eq!(requests(&api, &format!("/cards/{LAND}")).len(), 2);
    assert_eq!(requests(&api, DEMAND).len(), 2);
    assert!(requests(&api, "/starts").is_empty());
    let answer = calls(&api, &format!("claim-{BUG}/result"), 1)[0].json();
    assert!((20..26).contains(&began.elapsed().as_secs()));
    runner.stop();
    assert_eq!(answer["result"], "resume");
    assert_eq!(answer["revision"]["commit"], merge);
    assert_eq!(reads(), 2);
    assert_eq!(requests(&api, "/triage/starts").len(), 1);
}
