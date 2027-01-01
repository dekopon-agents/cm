//! A worker that ends with its claim open: the next pass sends the report it saved or gives the
//! card back.
use super::*;

pub(super) const FAR: u64 = 4_000_000_000;
const TRIAGE: &str = "change~ship~1~bug~1";

/// The API's side of one card: who holds it, what the events say, and whether it is on offer.
/// `reply` answers a claim and `view` the card's read, each with the holder filled in. A route
/// named by a file `<home>/refuse-<route>` answers with the status that file holds.
fn desk(rig: &Rig, lane_name: &'static str, reply: Value, view: Value) -> StandIn {
    let card = reply["card"].as_str().unwrap().to_owned();
    let (home, now) = (rig.path("home"), rig.now);
    let service = rig.basic(vec![]);
    let events = RefCell::new(service.events.clone());
    let holder = RefCell::new(None::<(Value, u64)>);
    let (generation, reported) = (Cell::new(0), Cell::new(false));
    StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        let route = path.rsplit('/').next().unwrap();
        if route == "result"
            && !req.claims()["scopes"]
                .as_array()
                .unwrap()
                .contains(&json!("work:report:claim"))
        {
            return (403, problem("wrong_scope", "report permission missing"));
        }
        if let Ok(status) = fs::read_to_string(home.join(format!("refuse-{route}"))) {
            let status = status.trim().parse().unwrap();
            let code = match status {
                503 => "store",
                409 => "nothing_to_hand_on",
                _ => "not_holder",
            };
            return (status, problem(code, "the stand-in refused it"));
        }
        let mut events = events.borrow_mut();
        let mut holder = holder.borrow_mut();
        let seq = events.len() as u64 + 1;
        let body = match route {
            "demand" => {
                let free = holder.is_none() && !reported.get();
                let offered: &[&str] = if free { &[&card] } else { &[] };
                json!({"lanes": [lane(lane_name, offered, 1, 0)]})
            }
            "events" => json!({"lineage": "l-1", "page": "all", "entries": *events}),
            "starts" => {
                let mut event = start_event(seq, lane_name, now);
                event["launch"] = req.json()["launch"].clone();
                events.push(event);
                return service.answer(req);
            }
            "claims" => {
                let launch = req.json()["launch"].clone();
                generation.set(generation.get() + 1);
                let n = generation.get();
                events.push(claim_event(seq, lane_name, now, &launch, &card, n));
                if card == TRIAGE && n == 1 {
                    events.push(json!({
                        "seq":seq+1, "at":now, "actor":"t", "verb":"create", "opened":[],
                        "receipt":{"kind":"created","card":"new"},
                        "event":{"verb":"create","lane":lane_name,
                            "parent":{"card":card,"generation":n,"front":true},
                            "file":{"reference":format!("cmrn:demo:card/new@{}", service.base),
                                "hash":"0".repeat(64)}}
                    }));
                }
                *holder = Some((launch, n));
                let mut reply = reply.clone();
                reply["claim"] = json!(format!("claim-{n}"));
                reply["generation"] = json!(n);
                reply
            }
            "release" | "result" | "asks" => {
                let held = holder.take();
                let n = held.map(|(_, n)| n);
                assert_eq!(
                    path.split('/').nth(5),
                    n.map(|n| format!("claim-{n}")).as_deref()
                );
                let receipt = match route {
                    "release" => {
                        events.push(release_event(seq, now, &card, n.unwrap()));
                        json!({"kind": "released", "card": card})
                    }
                    "asks" => json!({"kind": "asked", "card": card, "bug": "bug-1"}),
                    _ => json!({"kind": "submitted", "card": card, "submission": 1}),
                };
                reported.set(route != "release");
                json!({"repeated": false, "receipt": receipt, "opened": []})
            }
            "change~ship~1" if card == TRIAGE => return ship::gate(route),
            "change" if card == TRIAGE => {
                let mut work = expired_view(&json!("none"), FAR);
                work["line"]["card"] = json!(route);
                work
            }
            "subject" if card == "subject~bug~1" => {
                let mut work = expired_view(&json!("none"), FAR);
                work["line"]["card"] = json!("subject");
                work["detail"]["standing"] = json!({"kind":"submitted","stage":1,
                    "submission":{"adopts":[],"revision":{"kind":"pull","head":"1".repeat(40),
                        "patch":"2".repeat(40),"pull":"https://forge.example.invalid/o/r/pull/7"}}});
                work
            }
            _ if path.ends_with(&format!("/cards/{card}")) => {
                let mut view = view.clone();
                view["line"]["card"] = json!(card);
                view["detail"]["standing"] = match &*holder {
                    Some((launch, n)) => json!({"kind": "working", "claim": format!("claim-{n}"),
                        "generation": n, "cut": false, "launch": launch, "lease_until": FAR}),
                    None => json!({"kind": "planned"}),
                };
                view
            }
            _ => return service.answer(req),
        };
        (200, body.to_string())
    })
}

fn work_reply(rig: &Rig) -> Value {
    let base = sh(&rig.path("origin.git"), &["rev-parse", "refs/heads/main"]);
    let mut target = repositories::target("card-1", "o/r");
    target["base"] = json!({"from": "client", "commit": base});
    repositories::reply("card-1", "work", Some(target), None)
}

fn work_desk(rig: &Rig) -> StandIn {
    desk(
        rig,
        "build",
        work_reply(rig),
        expired_view(&json!("none"), FAR),
    )
}

/// Runs the loop until the only worker started has ended, by its log's lock, and stops it.
fn first_worker_ends(rig: &Rig, lane: &str, api: &StandIn, command: Command) -> String {
    let runner = rig.run_with(command, "60");
    let launch = calls(api, "/claims", 1)[0].json()["launch"]
        .as_str()
        .unwrap()
        .to_owned();
    let log = rig.path(&format!("logs/{lane}/{launch}.log"));
    until(|| fs::File::open(&log).unwrap().try_lock().ok());
    runner.stop();
    assert_eq!(requests(api, "/claims").len(), 1);
    launch
}

/// One whole pass of a restarted loop, and what it logged.
fn one_pass(rig: &Rig, api: &StandIn) -> String {
    one_pass_on(rig, api, "settings.toml")
}

fn one_pass_on(rig: &Rig, api: &StandIn, settings: &str) -> String {
    let passes = requests(api, "/health").len();
    let runner = rig.run_with_settings(rig.cmd(api), "60", settings, &[]);
    calls(api, "/health", passes + 1);
    text(&runner.stop()).1
}

/// The first claim was given back once, as an ordinary release, before the card was claimed
/// again. Returns its reason.
fn given_back(api: &StandIn) -> String {
    let releases = requests(api, "/claim-1/release");
    assert_eq!(releases.len(), 1);
    let body = releases[0].json();
    assert!(body.get("setup").is_none(), "spends an attempt: {body}");
    let order: Vec<_> = api
        .requests()
        .into_iter()
        .filter_map(|r| r.path.rsplit('/').next().map(str::to_owned))
        .filter(|route| route == "claims" || route == "release")
        .take(3)
        .collect();
    assert_eq!(order, ["claims", "release", "claims"]);
    body["reason"].as_str().unwrap().to_owned()
}

/// Its first run kills the worker over it, after `before`. Its next asks.
fn dies_once(rig: &Rig, before: &str) {
    let script = format!(
        r#"
set -eu
if [ ! -f "$HOME/died" ]; then
    touch "$HOME/died"
    {before}
    kill -KILL "$PPID"
    exit 0
fi
printf '{{"ask":"the next worker ran"}}' > .cm/result.json
"#
    );
    tool(&rig.path("bin"), "harness", &script);
}

#[test]
fn a_killed_workers_card_is_given_back_and_claimed_by_the_restarted_loop() {
    let rig = Rig::new();
    dies_once(
        &rig,
        r#"touch "$TMPDIR/data"; printf %s "$TMPDIR" > "$HOME/temp""#,
    );
    let api = work_desk(&rig);
    let launch = first_worker_ends(&rig, "build", &api, rig.cmd(&api));
    let tmp = PathBuf::from(fs::read_to_string(rig.path("home/temp")).unwrap());
    let log = rig.path(&format!("logs/build/{launch}.log"));
    let hidden = log.with_extension("hidden");
    fs::rename(&log, &hidden).unwrap();
    one_pass(&rig, &api);
    assert!(tmp.join("data").is_file());
    fs::rename(hidden, &log).unwrap();
    let lock = fs::File::open(log).unwrap();
    lock.try_lock().unwrap();
    one_pass(&rig, &api);
    assert!(tmp.join("data").is_file());
    drop(lock);
    assert!(requests(&api, "/release").is_empty());
    let runner = rig.run(&api, "1");
    calls(&api, "/claim-2/asks", 1);
    let stderr = text(&runner.stop()).1;
    assert!(!tmp.try_exists().unwrap());
    let reason = given_back(&api);
    assert!(reason.contains("ended without reporting"), "{reason}");
    assert!(stderr.contains("cm run: released card-1: "), "{stderr}");
}

#[test]
fn a_killed_workers_unmarked_shared_daemon_keeps_its_temporary_folder() {
    let rig = Rig::new();
    // Hide the mark on Linux too. Give the worker time to see the daemon by ancestry.
    dies_once(
        &rig,
        r#"
printf %s "$TMPDIR" > "$HOME/temp"
touch "$TMPDIR/data"
mkdir -p "$TMPDIR/build/cache"
touch "$TMPDIR/build/cache/output"
chmod 555 "$TMPDIR/build/cache"
chmod 500 "$TMPDIR"
echo 'echo $$ > "$HOME/daemon"; /bin/sleep 60 & wait' > fsmonitor--daemon
perl -MPOSIX -e 'POSIX::setsid() >= 0 or die $!; delete $ENV{CM_HARNESS_RUN};
    exec {"/bin/sh"} "git", "fsmonitor--daemon", "run" or die $!' </dev/null >/dev/null 2>&1 &
until [ -s "$HOME/daemon" ]; do kill -0 $!; sleep .05; done
sleep 2
"#,
    );
    let api = work_desk(&rig);
    first_worker_ends(&rig, "build", &api, rig.cmd(&api));
    refuse(&rig, "starts", 409);
    let tmp = PathBuf::from(fs::read_to_string(rig.path("home/temp")).unwrap());
    assert!(tmp.join("data").is_file());
    // A link in place of the shared root must neither be emptied nor count as success.
    let saved = tmp.with_extension("saved");
    fs::rename(&tmp, &saved).unwrap();
    std::os::unix::fs::symlink(&saved, &tmp).unwrap();
    let refused = one_pass(&rig, &api);
    let untouched = saved.join("data").is_file();
    fs::remove_file(&tmp).unwrap();
    fs::rename(saved, &tmp).unwrap();
    let log = one_pass(&rig, &api);
    let empty = tmp.metadata().unwrap().mode() & 0o777 == 0o700
        && tmp
            .read_dir()
            .is_ok_and(|mut entries| entries.next().is_none());
    let daemon_file = tmp.join("new");
    if empty {
        fs::write(&daemon_file, "in use").unwrap();
        one_pass(&rig, &api);
    }
    let pid = fs::read_to_string(rig.path("home/daemon")).unwrap();
    let killed = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", pid.trim())])
        .status()
        .unwrap();
    assert!(untouched && refused.contains("cleaning "), "{refused}");
    assert!(
        killed.success() && empty && daemon_file.is_file(),
        "{tmp:?}: {log}"
    );
    one_pass(&rig, &api);
    assert!(!tmp.try_exists().unwrap());
}

#[test]
fn the_next_pass_cleans_only_the_dead_workers_temporary_folder() {
    let rig = Rig::new();
    drain::hold_workers(&rig);
    let script = r#"
set -eu
mkdir -p "$TMPDIR/build/cache"
echo data > "$TMPDIR/build/cache/output"
touch "$TMPDIR/build/sibling"
if mkdir "$HOME/first" 2>/dev/null; then
    printf %s "$TMPDIR" > "$HOME/dead"
    i=0
    while [ ! -s "$HOME/live" ] && [ "$i" -lt 600 ]; do sleep .05; i=$((i + 1)); done
    live=$(cat "$HOME/live")/build/cache
    ln -s "$live" "$TMPDIR/build/cache/link"
    ln "$live/output" "$TMPDIR/build/cache/hardlink"
    chmod 555 "$TMPDIR/build/cache"
    kill -KILL "$PPID"
    exit 0
fi
chmod 444 "$TMPDIR/build/cache/output"
chmod 555 "$TMPDIR/build/cache"
printf %s "$TMPDIR" > "$HOME/live"
"#;
    tool(&rig.path("bin"), "harness", &format!("{script}{HARNESS}"));
    let api = rig
        .basic(vec![lane("build", &["one", "two"], 2, 0)])
        .serve();
    let runner = rig.run(&api, "1");
    calls(&api, "/claims", 2);
    until(|| rig.path("home/live").exists().then_some(()));
    drain::more_passes(&api, 2);
    let folder = |name| PathBuf::from(fs::read_to_string(rig.path(name)).unwrap());
    let (dead, live) = (folder("home/dead"), folder("home/live"));
    let cleaned = !dead.parent().unwrap().try_exists().unwrap();
    let cache = live.join("build/cache");
    let kept = live.join("build/sibling").is_file()
        && cache.metadata().unwrap().mode() & 0o777 == 0o555
        && cache.join("output").metadata().unwrap().mode() & 0o777 == 0o444
        && fs::read_to_string(cache.join("output")).unwrap() == "data\n";
    drain::let_go(&rig);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert!(
        cleaned && kept && !live.parent().unwrap().try_exists().unwrap(),
        "{dead:?} {live:?}: {log}"
    );
}

/// A process a worker left in a session of its own, holding the worker's stderr.
pub(super) struct Left(PathBuf);

impl Left {
    pub(super) fn new(rig: &Rig) -> Self {
        Self(rig.path("left"))
    }

    /// Starts it, from the worker's harness.
    pub(super) fn script(&self) -> String {
        format!(
            r#"perl -MPOSIX -e 'POSIX::setsid(); open my $f, ">", shift; print $f $$; close $f; exec @ARGV' \
        '{}' '{}' --exact ended::stands_in --ignored </dev/null >/dev/null &
    until [ -s '{0}' ]; do sleep .05; done"#,
            self.0.display(),
            std::env::current_exe().unwrap().display(),
        )
    }

    /// Sends it a signal, and says whether it was there to get it.
    pub(super) fn signal(&self, name: &str) -> bool {
        let pid = fs::read_to_string(&self.0).unwrap();
        let sent = Command::new("kill").args([name, &pid]).output().unwrap();
        sent.status.success()
    }
}

/// A Mac hides the environment of the programs in `/bin`, by which the loop finds this.
#[test]
#[ignore = "other tests run it as a process a worker left"]
fn stands_in() {
    thread::sleep(Duration::from_secs(60));
}

/// The worker's watcher ends its harness's group alone, so the loop ends what left it.
fn a_killed_worker_leaves(between: impl FnOnce(&Rig, &StandIn)) {
    let rig = Rig::new();
    let left = Left::new(&rig);
    dies_once(&rig, &left.script());
    let api = work_desk(&rig);
    // What it left holds its stderr, and the worker counts as ended all the same.
    let launch = first_worker_ends(&rig, "build", &api, rig.cmd(&api));
    between(&rig, &api);
    let lived = left.signal("-0");
    let runner = rig.run(&api, "1");
    calls(&api, "/claim-2/asks", 1);
    let stderr = text(&runner.stop()).1;
    let gone = !left.signal("-KILL");
    assert!(lived && gone, "lived {lived}, gone {gone}: {stderr}");
    let line = format!("launch {launch}, card card-1: ended 1 process the agent left running: ");
    assert_eq!(stderr.matches(&line).count(), 1, "{stderr}");
}

#[test]
fn what_a_killed_worker_left_running_ends_when_the_loop_finds_it_gone() {
    a_killed_worker_leaves(|_, _| {});
}

#[test]
fn what_a_killed_worker_left_running_ends_though_its_claim_is_closed() {
    a_killed_worker_leaves(close_claim);
}

fn close_claim(rig: &Rig, api: &StandIn) {
    let out = rig
        .cmd(api)
        .args([
            "release",
            "--lane",
            "build",
            "--claim",
            "claim-1",
            "--reason",
            "another finisher",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
}

/// The drain's last pass comes after its last worker, and closes the claim one left open.
#[test]
fn a_drain_gives_back_the_card_of_a_worker_killed_during_it() {
    let rig = Rig::new();
    dies_once(
        &rig,
        "touch worker-ready; while [ ! -f \"$HOME/let-worker-finish\" ]; do sleep .05; done",
    );
    let api = work_desk(&rig);
    let runner = rig.run(&api, "1");
    drain::held(&rig, &api);
    drain::drain(&runner, &api);
    assert!(requests(&api, "/release").is_empty());
    drain::let_go(&rig);
    let stderr = text(&runner.finish()).1;
    assert_eq!(requests(&api, "/claim-1/release").len(), 1, "{stderr}");
    assert_eq!(requests(&api, "/claims").len(), 1, "{stderr}");
    assert!(stderr.contains("cm run: released card-1: "), "{stderr}");
}

#[test]
fn a_merge_killed_while_its_conflict_is_half_resolved_is_given_back() {
    let scene = merge::Scene::new();
    let rig = &scene.rig;
    dies_once(
        rig,
        "git merge --no-commit origin/main || test \"$?\" = 1\n    test -n \"$(git ls-files -u)\"",
    );
    let mut target = repositories::target("card-1", "o/r");
    target["base"] = json!({"from": "accepted", "commit": scene.accepted});
    let reply = repositories::reply("card-1", "work", Some(target), None);
    let api = desk(rig, "merge", reply, expired_view(&json!("none"), FAR));
    let launch = first_worker_ends(rig, "merge", &api, rig.cmd(&api));
    let runner = rig.run(&api, "1");
    calls(&api, "/claim-2/asks", 1);
    runner.stop();
    given_back(&api);
    let tree = rig.path(&format!("trees.noindex/merge/{launch}"));
    assert!(tree.join(".git/MERGE_HEAD").exists(), "the work is kept");
}

#[test]
fn a_killed_ship_is_given_back() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    ship::checkout_origin(&rig, "o/r.git");
    tool(&rig.path("bin"), "gh", "kill -KILL \"$PPID\"");
    let head = sh(&rig.path("origin.git"), &["rev-parse", "refs/heads/main"]);
    let card = "change~ship~1";
    let reply = serde_json::from_str(&ship::ship_claim(card, "1", "o/r", &head).1).unwrap();
    let view = serde_json::from_str(&ship::gate(card).1).unwrap();
    let api = desk(&rig, "ship", reply, view);
    first_worker_ends(&rig, "ship", &api, rig.cmd(&api));
    assert!(requests(&api, "/release").is_empty());
    let runner = rig.run(&api, "1");
    calls(&api, "/claims", 2);
    runner.stop();
    given_back(&api);
}

fn build(rig: &Rig) -> StandIn {
    tool(&rig.path("bin"), "gh", &format!("{REST}{OPENS_ONE}"));
    tool(
        &rig.path("bin"),
        "harness",
        "echo change > source; printf '{\"summary\":\"Change\"}' > .cm/result.json",
    );
    work_desk(rig)
}

fn refused_result(rig: &Rig, api: &StandIn, operation: &str) {
    refuse(rig, "result", 409);
    first_worker_ends(rig, "build", api, rig.cmd(api));
    assert_eq!(requests(api, "/claim-1/result").len(), 1);
    assert!(requests(api, "/release").is_empty());
    accept(rig, "result");
    tool(&rig.path("bin"), "harness", HARNESS);
    let runner = rig.run(api, "1");
    calls(api, "/claim-2/asks", 1);
    runner.stop();
    assert_eq!(requests(api, "/result").len(), 1);
    let reason = given_back(api);
    assert!(reason.contains(operation), "{reason}");
    assert!(
        reason.contains("nothing_to_hand_on: the stand-in refused it"),
        "{reason}"
    );
    assert!(!reason.contains("ended without reporting"), "{reason}");
}

#[test]
fn a_refused_replace_names_the_decision_and_cause_on_release() {
    let rig = Rig::new();
    let mut reply = work_reply(&rig);
    reply["card"] = json!(TRIAGE);
    reply["card_kind"] = json!("bug");
    let api = desk(&rig, "build", reply, expired_view(&json!("none"), FAR));
    tool(
        &rig.path("bin"),
        "harness",
        r#"printf '{"result":"replace","reason":"split in two"}' > .cm/result.json"#,
    );
    refused_result(&rig, &api, "bug result replace");
    assert_eq!(requests(&api, "/result")[0].json()["result"], "replace");
}

#[test]
fn a_refused_submission_names_the_operation_and_cause_on_release() {
    let rig = Rig::new();
    let api = build(&rig);
    refused_result(&rig, &api, "submission");
    assert_eq!(requests(&api, "/result")[0].json()["kind"], "submission");
}

#[test]
fn a_refused_report_does_not_release_a_claim_closed_before_restart() {
    let rig = Rig::new();
    let api = build(&rig);
    refuse(&rig, "result", 409);
    first_worker_ends(&rig, "build", &api, rig.cmd(&api));
    assert_eq!(requests(&api, "/claim-1/result").len(), 1);
    close_claim(&rig, &api);
    tool(&rig.path("bin"), "harness", HARNESS);
    let runner = rig.run(&api, "1");
    calls(&api, "/claim-2/asks", 1);
    runner.stop();
    assert_eq!(requests(&api, "/result").len(), 1);
    assert_eq!(requests(&api, "/claim-1/release").len(), 1);
}

/// A finished build whose worker ended while the API was down: its folder's saved report.
fn unsent(rig: &Rig) -> (StandIn, PathBuf) {
    let api = build(rig);
    refuse(rig, "result", 503);
    let mut command = rig.cmd(&api);
    command.env("CM_PATIENCE_SECONDS", "0");
    let launch = first_worker_ends(rig, "build", &api, command);
    let kept = rig.path(&format!("trees.noindex/build/{launch}/.cm/unsent.json"));
    assert!(kept.exists());
    assert_eq!(requests(&api, "/result").len(), 1);
    (api, kept)
}

fn refuse(rig: &Rig, route: &str, status: u16) {
    fs::write(
        rig.path(&format!("home/refuse-{route}")),
        status.to_string(),
    )
    .unwrap();
}

fn accept(rig: &Rig, route: &str) {
    fs::remove_file(rig.path(&format!("home/refuse-{route}"))).unwrap();
}

#[test]
fn a_saved_report_is_sent_once_a_pass_until_the_api_answers() {
    let rig = Rig::new();
    let (api, kept) = unsent(&rig);
    // No answer, then a token refusal: neither is final. The patience here is three seconds,
    // so a send that waited for an answer would show as a second one.
    for (sent, status) in [(2, 503), (3, 401)] {
        refuse(&rig, "result", status);
        let stderr = one_pass(&rig, &api);
        assert_eq!(requests(&api, "/result").len(), sent, "{stderr}");
        assert!(stderr.contains("cannot close the claim"), "{stderr}");
        assert!(kept.exists());
    }
    accept(&rig, "result");
    let stderr = one_pass(&rig, &api);
    let results = requests(&api, "/claim-1/result");
    assert_eq!(results.len(), 4, "{stderr}");
    assert_eq!(results[3].json(), results[0].json());
    assert!(!kept.exists());
    one_pass(&rig, &api);
    assert_eq!(requests(&api, "/result").len(), 4);
    assert_eq!(requests(&api, "/claims").len(), 1);
    assert!(requests(&api, "/release").is_empty());
}

#[test]
fn an_unreadable_report_keeps_the_claim_until_the_next_pass_can_send_it() {
    let rig = Rig::new();
    let (api, kept) = unsent(&rig);
    accept(&rig, "result");
    let saved = kept.with_extension("saved");
    fs::rename(&kept, &saved).unwrap();
    fs::create_dir(&kept).unwrap();

    let stderr = one_pass(&rig, &api);
    assert!(requests(&api, "/release").is_empty(), "{stderr}");
    assert_eq!(requests(&api, "/result").len(), 1, "{stderr}");
    logging::has(&stderr, &["cannot close the claim", "unsent.json"]);

    fs::remove_dir(&kept).unwrap();
    fs::rename(&saved, &kept).unwrap();
    let stderr = one_pass(&rig, &api);
    let results = requests(&api, "/claim-1/result");
    assert_eq!(results.len(), 2, "{stderr}");
    assert_eq!(results[1].json(), results[0].json());
    assert!(!kept.exists());
}

/// Two loops share an epoch, each with its own settings folder and the other's lanes paused. The
/// one that did not start the worker cannot see the report, so it must not give the card back.
#[test]
fn a_loop_with_another_settings_folder_leaves_the_claim_and_its_saved_report() {
    let rig = Rig::new();
    let (api, kept) = unsent(&rig);
    accept(&rig, "result");
    create(&rig.path("beside"));
    let paused = default_harnesses() + "[lanes.build]\nceiling = 0\n";
    fs::write(rig.path("beside/settings.toml"), &paused).unwrap();
    let stderr = one_pass_on(&rig, &api, "beside/settings.toml");
    assert!(requests(&api, "/release").is_empty(), "{stderr}");
    assert_eq!(requests(&api, "/result").len(), 1, "{stderr}");
    assert!(kept.exists());

    // The loop it belongs to sends it, though its own settings pause the lane by now.
    rig.settings(&paused);
    let stderr = one_pass(&rig, &api);
    assert_eq!(requests(&api, "/claim-1/result").len(), 2, "{stderr}");
    assert!(requests(&api, "/release").is_empty(), "{stderr}");
    assert!(!kept.exists());
}

#[test]
fn a_saved_report_the_api_refuses_gives_the_card_back() {
    let rig = Rig::new();
    let (api, kept) = unsent(&rig);
    refuse(&rig, "result", 403);
    refuse(&rig, "release", 503);
    one_pass(&rig, &api);
    let releases = requests(&api, "/release");
    assert_eq!(releases.len(), 1);
    assert!(kept.exists(), "the release got no answer, so both stay");
    api.seen
        .lock()
        .unwrap()
        .retain(|r| !r.path.ends_with("/release"));
    accept(&rig, "release");
    tool(&rig.path("bin"), "harness", HARNESS);
    let runner = rig.run(&api, "1");
    calls(&api, "/claim-2/asks", 1);
    runner.stop();
    let reason = given_back(&api);
    assert_eq!(requests(&api, "/result").len(), 2);
    assert_eq!(releases[0].json()["reason"], reason);
    assert!(reason.contains("submission"), "{reason}");
    assert!(reason.contains("refused it: not_holder"), "{reason}");
    assert!(!kept.exists());
}

// An unlocked log proves the worker ended here. Leave no clone for cleanup to inspect.
fn ended_start(rig: &Rig, service: &mut Api, card: &str) -> Value {
    prior_start(&mut service.events, "build", rig.now - 60, card, 1);
    let launch = &service.events.last().unwrap()["event"]["launch"];
    create(&rig.path("logs/build"));
    fs::write(
        rig.path(&format!("logs/build/{}.log", launch.as_str().unwrap())),
        "log",
    )
    .unwrap();
    let mut view = expired_view(launch, FAR);
    view["line"]["card"] = json!(card);
    view["line"]["lane"] = json!("build");
    view["line"]["state"] = json!("cancelled");
    view["detail"]["generation"] = json!(1);
    view["detail"]["standing"] = json!({"kind":"cancelled"});
    view
}

fn three_passes(rig: &Rig, api: &StandIn) -> String {
    let mut command = rig.cmd(api);
    command.env("CM_TEST_EVERY_MS", "100");
    let runner = rig.run_with(command, "1");
    calls(api, "/health", 3);
    text(&runner.stop()).1
}

#[test]
fn a_cancelled_card_is_read_once_while_events_leave_the_claim_open() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let view = ended_start(&rig, &mut service, "older");
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/older") {
            return (200, view.to_string());
        }
        service.answer(req)
    });
    let log = three_passes(&rig, &api);
    assert_eq!(requests(&api, "/cards/older").len(), 1, "{log}");
    assert!(requests(&api, "/release").is_empty(), "{log}");
}

#[test]
fn a_force_cancel_naming_only_the_parent_leaves_one_gate_read_including_leases() {
    let rig = Rig::new();
    rig.settings(&(default_harnesses() + &rig.lane_settings("build", "ceiling = 1")));
    let mut service = rig.basic(vec![lane("build", &["next"], 1, 0)]);
    let mut view = ended_start(&rig, &mut service, "parent~review~1");
    view["line"]["subject"] = json!("parent");
    view["detail"]["role"] = json!({"kind":"after","gate":"review","stage":1,
        "submission":1,"pin":1,"moves":0,"read":{"kind":"patch","patch":"0".repeat(40)}});
    service.events.push(
        json!({"seq":4, "at":rig.now, "actor":"owner", "verb":"force",
        "event":{"verb":"force","card":"parent","reason":"obsolete",
            "form":{"kind":"cancel","dependents":"keep"}}}),
    );
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/parent~review~1") {
            return (200, view.to_string());
        }
        service.answer(req)
    });
    let log = three_passes(&rig, &api);
    assert_eq!(requests(&api, "/cards/parent~review~1").len(), 1, "{log}");
    // The standing alone doesn't tell us how to charge the start.
    assert!(log.contains("build held (hourly ceiling 1"), "{log}");
    assert!(requests(&api, "/starts").is_empty(), "{log}");
}

#[test]
fn a_failed_card_read_is_retried_until_cancellation_is_confirmed() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let view = ended_start(&rig, &mut service, "older");
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/older") {
            if first.replace(false) {
                return (503, problem("store", "card unavailable"));
            }
            return (200, view.to_string());
        }
        service.answer(req)
    });
    let log = three_passes(&rig, &api);
    assert!(log.contains("card unavailable"), "{log}");
    assert_eq!(requests(&api, "/cards/older").len(), 2, "{log}");
}

#[test]
fn a_new_lineage_checks_the_same_launch_and_generation_again() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let view = ended_start(&rig, &mut service, "older");
    let restored = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        if events_read(req) && restored.get() {
            let events = json!({"lineage":"l-2","page":"all","entries":service.events});
            return (200, events.to_string());
        }
        if req.path.ends_with("/cards/older") {
            let mut view = view.clone();
            if restored.replace(true) {
                view["lineage"] = json!("l-2");
            }
            return (200, view.to_string());
        }
        service.answer(req)
    });
    let log = three_passes(&rig, &api);
    assert_eq!(requests(&api, "/cards/older").len(), 2, "{log}");
}

#[test]
fn a_new_generation_on_the_same_launch_gets_its_own_check() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let mut view = ended_start(&rig, &mut service, "older");
    let launch = &service.events[1]["launch"];
    let next = claim_event(4, "build", rig.now, launch, "older", 2);
    view["line"]["state"] = json!("working");
    view["detail"]["generation"] = json!(2);
    view["detail"]["standing"] = expired_view(launch, FAR)["detail"]["standing"].clone();
    view["detail"]["standing"]["generation"] = json!(2);
    let changed = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        if events_read(req) && changed.get() {
            let mut entries = service.events.clone();
            entries.push(next.clone());
            return (
                200,
                json!({"lineage":"l-1","page":"all","entries":entries}).to_string(),
            );
        }
        if req.path.ends_with("/cards/older") {
            let mut view = view.clone();
            if changed.replace(true) {
                view["detail"]["standing"]["launch"] = json!("other");
            }
            return (200, view.to_string());
        }
        service.answer(req)
    });
    let log = three_passes(&rig, &api);
    assert_eq!(requests(&api, "/cards/older").len(), 2, "{log}");
    assert!(requests(&api, "/release").is_empty(), "{log}");
}

#[test]
fn a_lineage_mismatch_and_a_failed_release_both_leave_the_claim_to_retry() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let mut foreign = ended_start(&rig, &mut service, "older");
    foreign["lineage"] = json!("other");
    let mut open = expired_view(&service.events[1]["launch"], FAR);
    open["detail"]["standing"]["generation"] = json!(1);
    let first_read = Cell::new(true);
    let first_release = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/older") {
            let view = if first_read.replace(false) {
                &foreign
            } else {
                &open
            };
            return (200, view.to_string());
        }
        if req.path.ends_with("/release") && first_release.replace(false) {
            return (503, problem("store", "release unavailable"));
        }
        service.answer(req)
    });
    let log = three_passes(&rig, &api);
    assert!(log.contains("release unavailable"), "{log}");
    assert_eq!(requests(&api, "/claim-1/release").len(), 2, "{log}");
}

#[test]
fn only_a_claim_still_open_whose_worker_provably_ended_here_is_closed() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("other", "codex-exec", "model-a", "high"),
    ]);
    // Neither lane has a table, and one is paused: its worker's claim is closed all the same.
    rig.settings(&(default_harnesses() + "[lanes.other]\nceiling = 0\n"));
    let mut service = rig.basic(vec![]);
    for name in ["alive", "no-log", "reported", "newer", "unreadable", "dead"] {
        cleanup::open_claim(&rig, &mut service, "build", name);
    }
    cleanup::open_claim(&rig, &mut service, "other", "paused");
    let log = |name: &str| rig.path(&format!("logs/build/{name}.log"));
    let alive = fs::File::open(log("alive")).unwrap();
    alive.try_lock().unwrap();
    fs::remove_file(log("no-log")).unwrap();
    let kept = rig.path("trees.noindex/build/unreadable/.cm/unsent.json");
    fs::write(&kept, "half a rep").unwrap();
    let api = StandIn::start(move |req, _| {
        let Some(name) = req.path.strip_prefix("/v1/epochs/demo/cards/") else {
            return service.answer(req);
        };
        let mut view = expired_view(&json!(name), FAR);
        view["line"]["card"] = json!(name);
        let standing = &mut view["detail"]["standing"];
        standing["claim"] = json!(format!("claim-{name}"));
        standing["generation"] = json!(if name == "newer" { 2 } else { 1 });
        if name == "reported" {
            *standing = json!({"kind": "submitted", "stage": 1, "submission": {"adopts": []}});
        }
        (200, view.to_string())
    });
    let stderr = one_pass(&rig, &api);
    let released = |api: &StandIn| -> Vec<String> {
        requests(api, "/release")
            .into_iter()
            .map(|r| r.path)
            .collect()
    };
    assert_eq!(
        released(&api),
        ["dead", "paused"].map(|name| format!("/v1/epochs/demo/claims/claim-{name}/release"))
    );
    for untouched in ["alive", "no-log"] {
        assert!(requests(&api, &format!("/cards/{untouched}")).is_empty());
        assert!(!stderr.contains(untouched), "{stderr}");
    }
    assert!(stderr.contains("left on unreadable"), "{stderr}");
    assert!(kept.exists());
    drop(alive);
    // Another test's process can briefly inherit the descriptor between fork and exec.
    until(|| fs::File::open(log("alive")).unwrap().try_lock().ok());
    one_pass(&rig, &api);
    assert!(
        released(&api)
            .iter()
            .any(|path| path.contains("claim-alive"))
    );
}

#[test]
fn a_named_run_gives_back_a_dead_workers_card() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let tree = cleanup::open_claim(&rig, &mut service, "build", "A");
    fs::write(tree.join(".git/info/exclude"), "cache/\n").unwrap();
    let released = Cell::new(false);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/health" => named::health("0.2.11"),
        BOARD => {
            let mut line = named::card("A", "build");
            line["state"] = json!("working");
            named::live(if released.get() {
                json!([])
            } else {
                json!([line])
            })
        }
        // The loop keeps card names in lower case, as its other card reads do.
        "/v1/epochs/demo/cards/A" | "/v1/epochs/demo/cards/a" => {
            let mut view = expired_view(&json!("A"), FAR);
            view["line"]["card"] = json!("A");
            view["detail"]["standing"]["generation"] = json!(1);
            (200, view.to_string())
        }
        path => {
            if path.ends_with("/release") {
                released.set(true);
            }
            service.answer(req)
        }
    });
    let runner = rig.run_with_args(rig.cmd(&api), "1", &["--card", "A"]);
    let log = text(&runner.finish()).1;
    assert_eq!(requests(&api, "/release").len(), 1, "{log}");
    // Clearing clones is the standing loop's.
    assert!(tree.join("cache/output").is_file(), "{log}");
}

/// The first loop sends no traces, so the span the second closes the claim in is its own.
#[test]
fn the_loops_own_failed_trace_export_is_logged_by_a_later_pass() {
    let rig = Rig::new();
    dies_once(&rig, "");
    // The card is given back and not offered again.
    let api = work_desk(&rig);
    first_worker_ends(&rig, "build", &api, rig.cmd(&api));
    fs::write(rig.path("home/refuse-starts"), "409").unwrap();
    let mut command = exports::to_nowhere(&rig, &api);
    command.env("OTEL_BSP_SCHEDULE_DELAY", "50");
    let runner = rig.run_with(command, "1");
    calls(&api, "/claim-1/release", 1);
    let passes = requests(&api, "/health").len();
    calls(&api, "/health", passes + 4);
    exports::one_outage(&text(&runner.stop()).1);
    assert_eq!(requests(&api, "/claims").len(), 1);
}

#[test]
fn a_saved_replace_that_finds_a_merge_gives_back_the_claim_with_the_commit() {
    let rig = Rig::new();
    let bug = "subject~bug~1";
    let mut reply = work_reply(&rig);
    reply["card"] = json!(bug);
    reply["card_kind"] = json!("bug");
    let api = desk(&rig, "build", reply, expired_view(&json!("none"), FAR));
    dies_once(&rig, "");
    let launch = first_worker_ends(&rig, "build", &api, rig.cmd(&api));
    let kept = rig.path(&format!("trees.noindex/build/{launch}/.cm/unsent.json"));
    let saved = json!({"signer":"lane","epoch":"demo","lane":"build","claim":"claim-1","launch":launch,"card":bug,
        "report":{"route":"submit_result","files":[],"body":{"kind":"result","result":"replace","reason":"split","adopts":[],
            "revision":{"kind":"commit","commit":"3".repeat(40)}}}});
    fs::write(&kept, saved.to_string()).unwrap();
    let commit = "4".repeat(40);
    let pull = json!({"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":{
        "id":"PR","state":"MERGED","mergeable":"MERGEABLE","baseRefName":"main",
        "headRefOid":"1".repeat(40),"isMergeQueueEnabled":true,"mergeCommit":{"oid":commit},
        "mergeQueueEntry":null,"timelineItems":{"nodes":[]}}}}});
    tool(&rig.path("bin"), "gh", &format!("echo '{pull}'"));
    let log = one_pass(&rig, &api);
    let releases = requests(&api, "/claim-1/release");
    assert_eq!(releases.len(), 1, "{log}");
    assert!(
        releases[0].json()["reason"]
            .as_str()
            .unwrap()
            .contains(&commit)
    );
    assert!(!kept.exists());
}

#[test]
fn a_missing_report_permission_keeps_the_claim_across_restart_until_remint() {
    let rig = Rig::new();
    let api = build(&rig);
    let tokens = rig.path("tokens");
    let mut list = scopes("work");
    list.as_array_mut()
        .unwrap()
        .retain(|s| s != "work:report:claim");
    let file = rig.path("lists.toml");
    fs::write(&file, format!("[templates]\nlimited = {list}")).unwrap();
    let minted = cm(
        "http://127.0.0.1:1",
        &tokens,
        &[
            "--epoch",
            "demo",
            "token",
            "mint",
            "--key",
            rig.key.to_str().unwrap(),
            "--templates",
            file.to_str().unwrap(),
            "--template",
            "limited",
            "--lane",
            "build",
            "--for",
            "12h",
        ],
    );
    assert!(minted.status.success(), "{:?}", text(&minted));
    let launch = first_worker_ends(&rig, "build", &api, rig.cmd(&api));
    let kept = rig.path(&format!("trees.noindex/build/{launch}/.cm/unsent.json"));
    assert!(kept.exists());
    let log = one_pass(&rig, &api);
    assert!(log.contains("wrong_scope"), "{log}");
    assert!(kept.exists());
    assert!(requests(&api, "/release").is_empty());
    token(&tokens, "demo", "work", Some("build"));
    one_pass(&rig, &api);
    let sent = requests(&api, "/claim-1/result");
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].json(), sent[2].json());
    assert_eq!(sent[2].claims()["lane"], "build");
    assert!(!kept.exists());
    assert_eq!(requests(&api, "/claims").len(), 1);
    assert!(requests(&api, "/release").is_empty());
}

#[test]
fn a_restarted_loop_asks_once_for_a_refused_wait() {
    let rig = Rig::new();
    let api = build(&rig);
    tool(
        &rig.path("bin"),
        "harness",
        r#"printf '{"until":{"live":"app"},"note":"Run checks"}' > .cm/result.json"#,
    );
    refuse(&rig, "release", 503);
    let mut command = rig.cmd(&api);
    command.env("CM_PATIENCE_SECONDS", "0");
    let launch = first_worker_ends(&rig, "build", &api, command);
    let kept = rig.path(&format!("trees.noindex/build/{launch}/.cm/unsent.json"));
    assert!(kept.exists());
    refuse(&rig, "release", 409);
    one_pass(&rig, &api);
    let releases = requests(&api, "/claim-1/release");
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[0].json()["until"], json!({"live":"app"}));
    assert_eq!(releases[0].body, releases[1].body);
    let asks = requests(&api, "/claim-1/asks");
    assert_eq!(asks.len(), 1);
    assert!(
        asks[0].json()["reason"]
            .as_str()
            .unwrap()
            .contains("the stand-in refused it")
    );
    assert!(!kept.exists());
}
