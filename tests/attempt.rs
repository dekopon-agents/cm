use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cm::attempt::{self, Act};
use cm::commands::{self, Declaration, Remote};
use cm::holds;
use cm::host::Host;
use cm::ledger::{self, QueueItem};
use cm::lint::lint;
use cm::outcome::Outcome;
use cm::review::{self, ReviewArgs};
use cm::state::{AttemptOutcome, Evidence, Lane, Phase, Step, Track};
use cm::store::{self, parse_target};
use cm::{sync, verdict};
use jiff::Timestamp;
use serde_json::Value;

#[allow(dead_code)]
mod support;

struct Fake {
    now: Timestamp,
}

impl Host for Fake {
    fn now(&self) -> Timestamp {
        self.now
    }

    fn free_bytes(&self, _: &Path) -> io::Result<u64> {
        Ok(100 << 30)
    }

    fn heavy_builds(&self) -> io::Result<u32> {
        Ok(0)
    }
}

fn at(now: &str) -> Fake {
    Fake {
        now: now.parse().unwrap(),
    }
}

fn rules(outcome: &Outcome) -> Vec<&'static str> {
    let mut rules: Vec<_> = outcome.violations.iter().map(|v| v.rule).collect();
    rules.sort_unstable();
    rules
}

#[path = "support/campaign.rs"]
mod campaign_fixture;
use campaign_fixture::{Campaign, campaign, git};

#[allow(dead_code)]
#[path = "support/forge.rs"]
mod forge_fixture;
use forge_fixture::FakeForge;

fn declare(host: &Fake, c: &Campaign, target: &str, lane: Lane, after: &[&str]) -> Outcome {
    let declaration = Declaration {
        lane: Some(lane),
        after: after.iter().map(|text| (*text).to_owned()).collect(),
        ..Declaration::default()
    };
    let outcome = commands::declare(host, &c.root.join(target), &declaration).unwrap();
    fs::write(c.root.join(target).join("kickoff.md"), "Go.\n").unwrap();
    outcome
}

fn target(text: &str) -> store::Target {
    parse_target(text, false).unwrap()
}

fn note(c: &Campaign, name: &str) -> PathBuf {
    let path = c.root.join(name);
    fs::write(&path, "The owner answered.\n").unwrap();
    path
}

fn advance(host: &Fake, c: &Campaign, step: &str, to: &str, file: Option<&Path>) -> Outcome {
    commands::advance(
        host,
        &c.root,
        &target(step),
        &to.parse().unwrap(),
        &Evidence::default(),
        file,
        None,
    )
    .unwrap()
}

fn launch(host: &Fake, c: &Campaign, step: &str, cap_min: Option<u32>) -> Outcome {
    let remote = Remote {
        no_parts: None,
        coordinator: Some("session_a".into()),
        cap_min,
    };
    commands::launch_remote(host, &c.root, &target(step), None, &remote).unwrap()
}

fn act(host: &Fake, root: &Path, claim: &str, act: Act) -> Outcome {
    attempt::attempt(host, root, &target("01-a/u/S1"), Some(claim), &act).unwrap()
}

fn begin(host: &Fake, root: &Path, claim: &str, kind: &str) -> Outcome {
    act(host, root, claim, Act::Begin { kind: kind.into() })
}

fn historical_pending_thread(host: &Fake, c: &Campaign) {
    let path = store::state_path(&c.root.join("01-a/u"));
    let mut state: serde_json::Value = store::read_json(&path).unwrap();
    state["steps"]["S1"]["attempt"]["actions"] = serde_json::json!([{
        "kind": "thread", "began": cm::host::stamp(host.now()), "generation": 1,
    }]);
    store::write_json(&path, &state).unwrap();
}

fn record(host: &Fake, root: &Path, claim: &str, kind: &str, id: &str) -> Outcome {
    let record = Act::Record {
        kind: kind.into(),
        id: id.into(),
    };
    act(host, root, claim, record)
}

fn end(
    host: &Fake,
    root: &Path,
    claim: &str,
    outcome: AttemptOutcome,
    file: Option<PathBuf>,
) -> Outcome {
    act(
        host,
        root,
        claim,
        Act::End {
            outcome,
            file,
            at: None,
        },
    )
}

/// Claims the attempt for `coordinator`, returning the new claim token on success.
fn claim(host: &Fake, root: &Path, coordinator: &str, expect: u32) -> Option<String> {
    let claim = Act::Claim {
        coordinator: coordinator.into(),
        expect,
    };
    let claimed = attempt::attempt(host, root, &target("01-a/u/S1"), None, &claim).unwrap();
    claimed
        .ok()
        .then(|| claimed.fields["claim"].as_str().unwrap().to_owned())
}

fn status(host: &Fake, root: &Path) -> Outcome {
    attempt::attempt(host, root, &target("01-a/u/S1"), None, &Act::Status).unwrap()
}

fn launched(host: &Fake, c: &Campaign, cap_min: Option<u32>) -> String {
    assert!(declare(host, c, "01-a/u/S1", Lane::ClaudeCloud, &[]).ok());
    let launched = launch(host, c, "01-a/u/S1", cap_min);
    assert!(launched.ok(), "{:?}", launched.violations);
    assert_eq!(launched.fields["attempt"]["id"], "01-a/u/S1#1");
    launched.fields["attempt"]["claim"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// The remote runtime: each creation is counted, so a redispatch shows.
#[derive(Default)]
struct Runtime {
    threads: u32,
    turns: u32,
}

/// A coordinator that runs the attempt from committed state, stopping at `kill` boundaries.
fn coordinate(host: &Fake, c: &Campaign, runtime: &mut Runtime, token: &str, kill: usize) {
    let mut boundary = 0;
    loop {
        let plan = status(host, &c.root);
        let code = plan.fields["plan"].as_str().unwrap().to_owned();
        let last = plan.fields["attempt"]["actions"]
            .as_array()
            .and_then(|actions| actions.last().cloned());
        let kind = last.map(|last| last["kind"].as_str().unwrap().to_owned());
        let next = match (code.as_str(), kind.as_deref()) {
            ("dispatch", _) => "thread",
            ("resume", Some("thread")) => "turn",
            ("resume", Some("turn")) | ("unknown" | "ended" | "expired", _) => return,
            other => panic!("{other:?}"),
        };
        if boundary == kill {
            return;
        }
        boundary += 1;
        assert!(begin(host, &c.root, token, next).ok());
        let id = if next == "thread" {
            runtime.threads += 1;
            format!("thread-{}", runtime.threads)
        } else {
            runtime.turns += 1;
            format!("turn-{}", runtime.turns)
        };
        let recorded = record(host, &c.root, token, next, &id);
        assert!(recorded.ok(), "{:?}", recorded.violations);
    }
}

#[test]
fn a_replacement_coordinator_resumes_one_execution_from_committed_state() {
    for kill in 0..3 {
        let host = at("2026-10-19T09:00:00Z");
        let c = campaign(&host);
        let first = launched(&host, &c, None);
        let mut runtime = Runtime::default();
        coordinate(&host, &c, &mut runtime, &first, kill);
        let second = claim(&host, &c.root, "session_b", 1).expect("the claim");
        coordinate(&host, &c, &mut runtime, &second, usize::MAX);
        assert_eq!((runtime.threads, runtime.turns), (1, 1), "killed at {kill}");
        assert_eq!(status(&host, &c.root).fields["plan"], "resume");
    }
}

#[test]
fn a_historical_action_with_no_id_closes_only_as_unknown() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let token = launched(&host, &c, None);
    historical_pending_thread(&host, &c);
    assert_eq!(status(&host, &c.root).fields["plan"], "unknown");
    assert_eq!(
        rules(&begin(&host, &c.root, &token, "thread")),
        vec!["attempt-unknown"]
    );
    let notes = note(&c, "notes.md");
    for outcome in [AttemptOutcome::Complete, AttemptOutcome::Partial] {
        assert_eq!(
            rules(&end(&host, &c.root, &token, outcome, Some(notes.clone()))),
            vec!["attempt-unknown"]
        );
    }
    assert!(end(&host, &c.root, &token, AttemptOutcome::Unknown, None).ok());
    assert!(advance(&host, &c, "01-a/u/S1", "blocked:lost", None).ok());
    assert!(launch(&host, &c, "01-a/u/S1", None).ok());
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn a_launched_step_with_an_ended_attempt_relaunches_from_its_newest_resume() {
    for outcome in [
        AttemptOutcome::Complete,
        AttemptOutcome::Partial,
        AttemptOutcome::Unknown,
    ] {
        let host = at("2026-10-19T09:00:00Z");
        let c = campaign(&host);
        let token = launched(&host, &c, Some(30));
        let notes = note(&c, "partial.md");
        assert!(end(&host, &c.root, &token, outcome, Some(notes)).ok());
        for name in ["resume.md", "resume-1.md", "resume-2.md"] {
            fs::write(c.root.join("01-a/u/S1").join(name), "Resume.\n").unwrap();
        }

        let relaunched = launch(&host, &c, "01-a/u/S1", None);
        assert!(relaunched.ok(), "{:?}", relaunched.violations);
        assert_eq!(relaunched.fields["prompt"], "01-a/u/S1/resume-2.md");
        assert_eq!(relaunched.fields["launches"], 2);
        let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
        let step = &unit.steps["S1"];
        assert_eq!(step.track.state, Phase::Launched);
        assert_eq!(step.launches, 2);
        let attempt = step.attempt.as_ref().unwrap();
        assert_eq!(attempt.id, "01-a/u/S1#2");
        assert!(attempt.ended.is_none());
    }
}

#[test]
fn a_launched_step_with_an_open_attempt_refuses_relaunch_even_past_its_cap() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    launched(&host, &c, Some(30));
    for now in ["2026-10-19T09:00:00Z", "2026-10-19T09:31:00Z"] {
        let before = c.files();
        let refused = launch(&at(now), &c, "01-a/u/S1", None);
        assert_eq!(rules(&refused), vec!["attempt-open", "launch-state"]);
        assert_eq!(c.files(), before);
    }
}

#[test]
fn a_launched_local_step_without_an_attempt_refuses_relaunch() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    let (repo, _) = campaign_fixture::repo(c.root.parent().unwrap());
    let target = target("01-a/u/S1");
    assert!(
        commands::launch(&host, &c.root, &target, Some(&repo))
            .unwrap()
            .ok()
    );
    let step = &store::load_unit(&c.root.join("01-a/u")).unwrap().steps["S1"];
    assert!(step.attempt.is_none());
    let before = c.files();
    let refused = commands::launch(&host, &c.root, &target, Some(&repo)).unwrap();
    assert_eq!(rules(&refused), vec!["launch-state"]);
    assert_eq!(c.files(), before);
}

#[test]
fn two_coordinators_racing_one_claim_fence_the_loser() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let first = launched(&host, &c, None);
    let won: Vec<Option<String>> = std::thread::scope(|scope| {
        let racers: Vec<_> = ["session_b", "session_c"]
            .into_iter()
            .map(|name| {
                let (host, c) = (&host, &c);
                scope.spawn(move || claim(host, &c.root, name, 1))
            })
            .collect();
        racers
            .into_iter()
            .map(|racer| racer.join().unwrap())
            .collect()
    });
    let winners: Vec<&String> = won.iter().flatten().collect();
    assert_eq!(winners.len(), 1, "{won:?}");
    for stale in [first.as_str(), "2:session_x:2026-10-19T09:00:00Z"] {
        assert_eq!(
            rules(&begin(&host, &c.root, stale, "thread")),
            vec!["attempt-fenced"]
        );
    }
    assert!(begin(&host, &c.root, winners[0], "thread").ok());
}

/// Two clones each claim generation 2; the push race keeps one, and the loser rebases onto it.
#[test]
fn a_clone_that_lost_the_push_race_is_fenced_after_it_rebases() {
    let host = at("2026-10-19T09:00:00Z");
    let a = campaign(&host);
    launched(&host, &a, None);
    let b = campaign(&host);
    copy(&a.root, &b.root);
    let winner = claim(&host, &a.root, "session_b", 1).expect("b claims in its clone");
    let loser = claim(&host, &b.root, "session_c", 1).expect("c claims in its clone");
    assert_ne!(winner, loser);
    assert!(winner.starts_with("2:session_b:") && loser.starts_with("2:session_c:"));
    copy(&a.root, &b.root);
    assert_eq!(
        rules(&begin(&host, &b.root, &loser, "thread")),
        vec!["attempt-fenced"]
    );
    assert_eq!(
        rules(&end(&host, &b.root, &loser, AttemptOutcome::Unknown, None)),
        vec!["attempt-fenced"]
    );
    assert!(begin(&host, &b.root, &winner, "thread").ok());
}

/// What a rebase onto the winner leaves in the loser's clone: the winner's campaign files.
fn copy(from: &Path, to: &Path) {
    for file in ["JOURNAL.md", "01-a/u/.cm/state.json", "01-a/u/STATE.md"] {
        fs::create_dir_all(to.join(file).parent().unwrap()).unwrap();
        fs::copy(from.join(file), to.join(file)).unwrap();
    }
}

#[test]
fn a_capped_attempt_keeps_its_deadline_across_a_replacement() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let first = launched(&host, &c, Some(30));
    assert_eq!(
        status(&host, &c.root).fields["attempt"]["deadline"],
        "2026-10-19T09:30:00Z"
    );
    for (kind, id) in [("thread", "t1"), ("turn", "u1")] {
        assert!(begin(&host, &c.root, &first, kind).ok());
        assert!(record(&host, &c.root, &first, kind, id).ok());
    }
    let later = at("2026-10-19T09:20:00Z");
    let second = claim(&later, &c.root, "session_b", 1).expect("the claim");
    assert_eq!(status(&later, &c.root).fields["plan"], "resume");
    let overrun = at("2026-10-19T09:30:30Z");
    let expired = status(&overrun, &c.root);
    assert_eq!(expired.fields["plan"], "expired");
    let next = expired.fields["next"].as_str().unwrap();
    assert!(next.contains("cancel turn u1"), "{next}");
    assert_eq!(
        rules(&begin(&overrun, &c.root, &second, "turn")),
        vec!["attempt-deadline"]
    );
    assert!(begin(&overrun, &c.root, &second, "cancel").ok());
    assert!(record(&overrun, &c.root, &second, "cancel", "u1").ok());
    let after_cancel = status(&overrun, &c.root);
    let next = after_cancel.fields["next"].as_str().unwrap();
    assert!(
        next.contains("inspect recorded cancellation u1; cancel turn u1; cancel thread t1"),
        "{next}"
    );
    assert!(!next.contains("cancel cancel"), "{next}");
    assert_eq!(
        rules(&end(
            &overrun,
            &c.root,
            &second,
            AttemptOutcome::Partial,
            None
        )),
        vec!["evidence-missing"]
    );
    let partial = note(&c, "partial.md");
    assert!(
        end(
            &overrun,
            &c.root,
            &second,
            AttemptOutcome::Partial,
            Some(partial)
        )
        .ok()
    );
    let ended = status(&overrun, &c.root);
    assert_eq!(ended.fields["plan"], "ended");
    assert_eq!(ended.fields["attempt"]["ended"]["outcome"], "partial");
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn an_expired_session_attempt_names_the_session_to_cancel() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let first = launched(&host, &c, Some(30));
    assert!(begin(&host, &c.root, &first, "session").ok());
    assert!(record(&host, &c.root, &first, "session", "s1").ok());
    let overrun = at("2026-10-19T09:30:30Z");
    let expired = status(&overrun, &c.root);
    assert_eq!(expired.fields["plan"], "expired");
    let next = expired.fields["next"].as_str().unwrap();
    assert!(next.contains("cancel session s1"), "{next}");
    assert!(!next.contains("nothing was admitted"), "{next}");
}

#[test]
fn an_expired_thread_only_attempt_names_the_thread_to_cancel() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let first = launched(&host, &c, Some(30));
    assert!(begin(&host, &c.root, &first, "thread").ok());
    assert!(record(&host, &c.root, &first, "thread", "t1").ok());
    let overrun = at("2026-10-19T09:30:30Z");
    let expired = status(&overrun, &c.root);
    assert_eq!(expired.fields["plan"], "expired");
    let next = expired.fields["next"].as_str().unwrap();
    assert!(next.contains("cancel thread t1"), "{next}");
}

#[test]
fn an_expired_attempt_names_every_admitted_handle_newest_first() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let first = launched(&host, &c, Some(30));
    assert!(begin(&host, &c.root, &first, "thread").ok());
    assert!(record(&host, &c.root, &first, "thread", "t1").ok());
    assert!(begin(&host, &c.root, &first, "session").ok());
    assert!(record(&host, &c.root, &first, "session", "s1").ok());
    assert!(begin(&host, &c.root, &first, "turn").ok());
    assert!(record(&host, &c.root, &first, "turn", "u1").ok());
    assert!(begin(&host, &c.root, &first, "turn").ok());
    assert!(record(&host, &c.root, &first, "turn", "u2").ok());
    let overrun = at("2026-10-19T09:30:30Z");
    let expired = status(&overrun, &c.root);
    assert_eq!(expired.fields["plan"], "expired");
    let next = expired.fields["next"].as_str().unwrap();
    assert!(
        next.contains("cancel turn u2; cancel turn u1; cancel session s1; cancel thread t1"),
        "{next}"
    );
}

#[test]
fn an_expired_attempt_without_admitted_work_says_so() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    launched(&host, &c, Some(30));
    let overrun = at("2026-10-19T09:30:30Z");
    let expired = status(&overrun, &c.root);
    assert_eq!(expired.fields["plan"], "expired");
    let next = expired.fields["next"].as_str().unwrap();
    assert!(next.contains("nothing was admitted to cancel"), "{next}");
}

#[test]
fn an_expired_attempt_with_an_in_flight_action_stays_unknown() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let first = launched(&host, &c, Some(30));
    assert!(begin(&host, &c.root, &first, "session").ok());
    let overrun = at("2026-10-19T09:30:30Z");
    assert_eq!(status(&overrun, &c.root).fields["plan"], "unknown");
}

#[test]
fn an_ended_attempt_stays_ended_past_its_deadline() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let first = launched(&host, &c, Some(30));
    assert!(end(&host, &c.root, &first, AttemptOutcome::Complete, None).ok());
    let overrun = at("2026-10-19T09:30:30Z");
    assert_eq!(status(&overrun, &c.root).fields["plan"], "ended");
}

fn restart(host: &Fake, root: &Path, token: &str, file: Option<PathBuf>) -> Outcome {
    act(
        host,
        root,
        token,
        Act::Restart {
            lane: Lane::Codex,
            file,
        },
    )
}

#[test]
fn restart_refuses_a_requested_or_declared_mac_lane_without_writing() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let token = launched(&host, &c, Some(30));
    assert!(end(&host, &c.root, &token, AttemptOutcome::Unknown, None).ok());

    let before = c.files();
    let requested_mac = act(
        &host,
        &c.root,
        &token,
        Act::Restart {
            lane: Lane::Mac,
            file: None,
        },
    );
    assert_eq!(rules(&requested_mac), ["mac-lane-dispatch"]);
    assert_eq!(c.files(), before);

    let amended = commands::amend(
        &host,
        &c.root,
        &target("01-a/u/S1"),
        &commands::Amendment {
            lane: Some(Lane::Mac),
            ..commands::Amendment::default()
        },
    )
    .unwrap();
    assert!(amended.ok(), "{:?}", amended.violations);
    let before = c.files();
    assert_eq!(
        rules(&restart(&host, &c.root, &token, None)),
        ["mac-lane-dispatch"]
    );
    assert_eq!(c.files(), before);
}

#[test]
fn restart_archives_unknown_and_dispatches_under_the_same_claim_and_cap() {
    for pending in [false, true] {
        let host = at("2026-10-19T09:00:00Z");
        let c = campaign(&host);
        let token = launched(&host, &c, Some(30));
        if pending {
            historical_pending_thread(&host, &c);
        }
        assert_eq!(
            rules(&restart(&host, &c.root, &token, None)),
            vec!["attempt-restart"]
        );
        let ended = act(
            &host,
            &c.root,
            &token,
            Act::End {
                outcome: AttemptOutcome::Unknown,
                file: None,
                at: Some("2026-10-19T09:00:00Z".into()),
            },
        );
        assert!(ended.ok(), "{:?}", ended.violations);
        assert_eq!(
            ended.fields["attempt"]["ended"]["reported"],
            "2026-10-19T09:00:00Z"
        );
        let before = status(&host, &c.root).fields["attempt"].clone();
        let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
        let notes = note(&c, "relane.md");
        let restarted = restart(&host, &c.root, &token, Some(notes));
        assert!(restarted.ok(), "{:?}", restarted.violations);
        let current = status(&host, &c.root);
        assert_eq!(current.fields["plan"], "dispatch");
        assert_eq!(current.fields["attempt"]["id"], "01-a/u/S1#2");
        assert_eq!(current.fields["attempt"]["lane"], "codex");
        for field in [
            "generation",
            "claim",
            "deadline",
            "coordinator",
            "claimed_at",
        ] {
            assert_eq!(current.fields["attempt"][field], before[field], "{field}");
        }
        let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
        let step = &unit.steps["S1"];
        assert_eq!(step.launches, 2);
        assert_eq!(step.lane, Some(Lane::ClaudeCloud));
        let archived = &step.attempt_history[0];
        assert_eq!(archived.id, "01-a/u/S1#1");
        assert_eq!(archived.actions.len(), usize::from(pending));
        assert_eq!(
            archived.ended.as_ref().unwrap().outcome,
            AttemptOutcome::Relaned
        );
        assert!(archived.ended.as_ref().unwrap().evidence.is_some());
        assert!(archived.ended.as_ref().unwrap().reported.is_none());
        assert_eq!(
            fs::read_to_string(c.root.join("JOURNAL.md"))
                .unwrap()
                .strip_prefix(&journal)
                .unwrap()
                .trim(),
            "## 2026-10-19T09:00Z — attempt 01-a/u/S1: relaned 01-a/u/S1#1 → 01-a/u/S1#2 (codex)"
        );
        assert!(lint(&c.root).unwrap().ok());
    }
}

#[test]
fn restart_fences_a_stale_claim_and_refuses_an_expired_cap() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let stale = launched(&host, &c, Some(30));
    let token = claim(&host, &c.root, "session_b", 1).unwrap();
    assert!(end(&host, &c.root, &token, AttemptOutcome::Unknown, None).ok());
    assert_eq!(
        rules(&restart(&host, &c.root, &stale, None)),
        vec!["attempt-fenced"]
    );
    let late = at("2026-10-19T09:30:00Z");
    assert_eq!(
        rules(&restart(&late, &c.root, &token, None)),
        vec!["attempt-deadline"]
    );
    assert_eq!(
        status(&host, &c.root).fields["attempt"]["id"],
        "01-a/u/S1#1"
    );
}

#[test]
fn begin_and_record_each_journal_one_line_with_every_action_field() {
    let host = at("2026-10-19T09:00:00Z");
    let c = campaign(&host);
    let token = launched(&host, &c, None);
    let begun = begin(&host, &c.root, &token, "thread");
    let request = begun.fields["dispatch_request"].as_str().unwrap();
    let begin_heading = format!(
        "## 2026-10-19T09:00Z — attempt 01-a/u/S1: 01-a/u/S1#1 begins thread (generation 1) request {request}"
    );
    assert!(begun.ok());
    assert_eq!(begun.fields["journal"], begin_heading);
    let recorded = record(&host, &c.root, &token, "thread", "t1");
    let record_heading =
        "## 2026-10-19T09:00Z — attempt 01-a/u/S1: 01-a/u/S1#1 thread t1 (generation 1)";
    assert!(recorded.ok());
    assert_eq!(recorded.fields["journal"], record_heading);
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    let tail: Vec<_> = journal.lines().rev().take(3).collect();
    assert_eq!(tail, [record_heading, "", &begin_heading]);
}

#[test]
fn launch_and_claim_default_to_the_remote_session_unless_a_label_is_given() {
    let host = at("2026-10-08T07:00:00Z");
    let gh = support::FakeGh::new(
        r#"printf '%s\n' "$*" >>"$FAKE_GH/requests"
exit 1
"#,
    );
    let requests = gh.fixture().join("requests");
    for (session, label, expected) in [
        (Some("session_cloud"), None, Some("session_cloud")),
        (Some("cse_cloud"), None, Some("session_cloud")),
        (Some(" \tcse_cloud\n"), None, Some("session_cloud")),
        (Some(" session_cloud "), None, Some("session_cloud")),
        (Some(" custom "), None, Some("custom")),
        (None, None, None),
        (Some(""), None, None),
        (Some(" \t\n"), None, None),
        (Some("cse_cloud"), Some("explicit"), Some("explicit")),
        (
            Some("cse_cloud"),
            Some("cse_explicit"),
            Some("cse_explicit"),
        ),
        (None, Some("explicit"), Some("explicit")),
        (
            Some("session_cloud\n## stray"),
            Some("explicit"),
            Some("explicit"),
        ),
    ] {
        fs::write(&requests, "").unwrap();
        let c = campaign(&host);
        let step = "01-a/u/S1";
        assert!(declare(&host, &c, step, Lane::ClaudeCloud, &[]).ok());
        for args in [
            vec!["launch", step],
            vec!["attempt", step, "claim", "--expect", "1"],
        ] {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_cm"));
            command
                .arg("--json")
                .arg("-C")
                .arg(&c.root)
                .args(&args)
                .env("PATH", gh.path())
                .env_remove("CLAUDE_CODE_REMOTE_SESSION_ID")
                .env("CLAUDE_CODE_SESSION_ID", "local_session");
            if let Some(session) = session {
                command.env("CLAUDE_CODE_REMOTE_SESSION_ID", session);
            }
            if let Some(label) = label {
                command.args(["--coordinator", label]);
            }
            let output = command.output().unwrap();
            if args[0] == "attempt" && expected.is_none() {
                assert_eq!(output.status.code(), Some(2), "{output:?}");
                let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
                assert_eq!(unit.steps["S1"].attempt.as_ref().unwrap().generation, 1);
                continue;
            }
            assert!(output.status.success(), "{args:?}: {output:?}");
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["ok"], true, "{report}");
            let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
            assert_eq!(
                unit.steps["S1"].attempt.as_ref().unwrap().coordinator,
                expected.unwrap_or("—")
            );
        }
        assert_eq!(fs::read_to_string(&requests).unwrap(), "api rate_limit\n");
    }
}

#[test]
fn launch_refuses_invalid_coordinator_labels_without_changing_state_or_journal() {
    let host = at("2026-10-08T07:00:00Z");
    let gh = support::FakeGh::new("exit 1\n");
    for (session, label) in [
        (Some("session_cloud\n## stray"), None),
        (Some("session_cloud\r## stray"), None),
        (Some(" cse_cloud\n## stray "), None),
        (Some("session_cloud"), Some("session_flag\n## stray")),
        (Some("session_cloud"), Some("session_flag\r## stray")),
        (None, Some("")),
        (None, Some(" \t")),
    ] {
        let c = campaign(&host);
        let step = "01-a/u/S1";
        assert!(declare(&host, &c, step, Lane::ClaudeCloud, &[]).ok());
        let before = c.files();
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_cm"));
        command
            .arg("--json")
            .arg("-C")
            .arg(&c.root)
            .args(["launch", step])
            .env("PATH", gh.path())
            .env_remove("CLAUDE_CODE_REMOTE_SESSION_ID");
        if let Some(session) = session {
            command.env("CLAUDE_CODE_REMOTE_SESSION_ID", session);
        }
        if let Some(label) = label {
            command.args(["--coordinator", label]);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["ok"], false, "{report}");
        let rules: Vec<_> = report["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["rule"].as_str().unwrap())
            .collect();
        assert_eq!(rules, ["attempt-claim"], "{report}");
        assert_eq!(c.files(), before);
    }
}

#[test]
fn dispatch_reconciliation_recovers_an_interrupted_request_without_creating_another_worker() {
    use std::cell::{Cell, RefCell};
    use std::ffi::OsStr;
    use std::rc::Rc;
    use std::time::Duration;

    use cm::tick::act::{ActLine, Ctx, Env, Outcome as TickOutcome};
    use cm::tick::exec::registry;
    use cm::tick::proc::{Cmd, FakeProc, Proc, Ran, SystemProc};
    use serde_json::{Value, json};

    const STEP: &str = "01-a/u/S1";
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    assert!(declare(&host, &c, STEP, Lane::Codex, &[]).ok());
    c.kickoff(STEP, "Lane: codex-cloud (gpt-6.2-sol xhigh)\n");
    let exe = OsStr::new(env!("CARGO_BIN_EXE_cm"));
    let bin = c.root.parent().unwrap().join("bin");
    fs::create_dir(&bin).unwrap();
    let gh = bin.join("gh");
    fs::write(&gh, "#!/bin/sh\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    let path =
        std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let request = Rc::new(RefCell::new(String::new()));
    let visible = Rc::new(Cell::new(false));
    let drive = FakeProc::new({
        let request = Rc::clone(&request);
        let visible = Rc::clone(&visible);
        let path = path.clone();
        move |cmd| {
            let args: Vec<_> = cmd.argv.iter().map(|arg| arg.to_str().unwrap()).collect();
            let answer = |value: Value| Ok(Ran::code(0, value.to_string()));
            match (cmd.program_name().as_str(), args.get(4).copied()) {
                ("cm", _) => SystemProc.run(
                    &cmd.clone()
                        .env("PATH", &path)
                        .env("CLAUDE_CODE_REMOTE_SESSION_ID", "cse_dispatch_fixture"),
                ),
                ("git", _) => Ok(Ran::code(0, "d".repeat(40))),
                ("uv", Some("--write")) => {
                    let index = args
                        .iter()
                        .position(|arg| *arg == "--client-message-id")
                        .unwrap();
                    assert!(request.borrow().is_empty(), "a worker was already created");
                    request.replace(args[index + 1].to_owned());
                    // The request reached the runtime, but cm never received the reply.
                    Ok(Ran::code(2, ""))
                }
                ("uv", Some("api")) => answer(json!({"data": [
                    {"id": "decoy-thread", "name": STEP},
                    {"id": "original-thread", "name": STEP},
                ]})),
                ("uv", Some("jobs")) => {
                    assert_eq!(args[5], "logs");
                    let thread = args[6];
                    let matches = thread == "original-thread" && visible.get();
                    let (id, turn) = if matches {
                        (request.borrow().clone(), "original-turn")
                    } else {
                        ("different-request".to_owned(), "decoy-turn")
                    };
                    answer(json!({"data": [{"turnId": turn, "item": {
                        "type": "userMessage", "clientId": id
                    }}]}))
                }
                _ => panic!("unexpected child {args:?}"),
            }
        }
    });
    let env: Env = [
        ("HOME", "/fixture-home"),
        ("CODEX_CLOUD_ENVIRONMENT_ID", "fixture-env"),
        ("CODEX_CLOUD_PY", "/fixture-runtime"),
    ]
    .into_iter()
    .collect();
    let registry = registry();
    let run = |line: Value| {
        let ctx = Ctx::new(
            &c.root,
            Path::new("."),
            &drive,
            &env,
            exe,
            Duration::from_secs(30),
        );
        let line = ActLine::read(line, &c.root);
        registry
            .lookup(&line.kind(), line.lane.as_deref())
            .unwrap()
            .1
            .run(&line, &ctx)
    };
    let cm = |args: &[&str]| {
        let ran = SystemProc
            .run(
                &Cmd::new(exe)
                    .args(["--json", "-C"])
                    .arg(&c.root)
                    .args(args)
                    .env("PATH", &path),
            )
            .unwrap();
        (
            ran.exit.success(),
            serde_json::from_slice::<Value>(&ran.stdout).unwrap(),
        )
    };
    let next = || {
        cm(&["next", "--act"]).1["actionable"]
            .as_array()
            .unwrap()
            .clone()
    };
    let launch = next()
        .into_iter()
        .find(|line| line["kind"] == "launchable-not-launched")
        .unwrap();
    assert!(matches!(run(launch.clone()), TickOutcome::Failed(_)));
    let recover = || {
        next()
            .into_iter()
            .find(|line| line["kind"] == "unreconciled")
            .unwrap()
    };
    let first = recover();
    let id = request.borrow().clone();
    assert_eq!(first["request"], id);
    assert_eq!(first["generation"], 1);
    let unknown =
        format!("request {id} remains unknown; coordinator must reconcile it before retrying");
    assert!(
        matches!(run(first.clone()), TickOutcome::Left(line) if line.ends_with(&format!("[{unknown}]")))
    );
    assert!(matches!(run(launch), TickOutcome::Failed(_)));

    visible.set(true);
    let claim = status(&host, &c.root).fields["claim"]
        .as_str()
        .unwrap()
        .to_owned();
    let found = format!(
        "accepted; `cm attempt {STEP} record thread original-thread --request {id} --turn original-turn --generation 1 --claim {claim}`"
    );
    for line in [first, recover()] {
        assert!(
            matches!(run(line), TickOutcome::Left(line) if line.ends_with(&format!("[{found}]")))
        );
    }
    let record = [
        "attempt",
        STEP,
        "--generation",
        "1",
        "--claim",
        &claim,
        "record",
        "thread",
        "original-thread",
        "--request",
        &id,
        "--turn",
        "original-turn",
    ];
    assert!(cm(&record).0);
    let journal = fs::read(c.root.join("JOURNAL.md")).unwrap();
    let (ok, duplicate) = cm(&record);
    assert!(ok, "{duplicate}");
    assert!(duplicate.get("journal").is_none(), "{duplicate}");
    assert_eq!(fs::read(c.root.join("JOURNAL.md")).unwrap(), journal);
    let mut conflict = record;
    conflict[12] = "decoy-turn";
    let (ok, refused) = cm(&conflict);
    assert!(!ok);
    assert_eq!(refused["violations"][0]["rule"], "attempt-receipt-conflict");
    assert!(!next().iter().any(|line| line["kind"] == "unreconciled"));
    let creates = drive
        .calls()
        .iter()
        .filter(|cmd| cmd.argv.iter().any(|arg| arg == "create"))
        .count();
    assert_eq!(creates, 1);
}

#[test]
fn a_verified_rejection_and_the_generation_fence_govern_dispatch_retry() {
    use serde_json::Value;
    use std::process::Command;

    const STEP: &str = "01-a/u/S1";
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    let old = launched(&host, &c, None);
    c.kickoff(STEP, "Dispatch: thread\n");
    let current = claim(&host, &c.root, "session_b", 1).unwrap();
    let cm = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_cm"))
            .args(["--json", "-C"])
            .arg(&c.root)
            .args(args)
            .output()
            .unwrap();
        (
            result.status.success(),
            serde_json::from_slice::<Value>(&result.stdout).unwrap(),
        )
    };
    let (ok, stale) = cm(&[
        "attempt",
        STEP,
        "begin",
        "thread",
        "--generation",
        "1",
        "--claim",
        &current,
    ]);
    assert!(!ok);
    assert_eq!(stale["violations"][0]["rule"], "attempt-fenced");
    assert!(
        stale["violations"][0]
            .to_string()
            .contains("claim --expect 2")
            || stale["violations"][0]
                .to_string()
                .contains(r#""claim","--expect","2""#),
        "{stale}"
    );
    let begin = [
        "attempt",
        STEP,
        "begin",
        "thread",
        "--generation",
        "2",
        "--claim",
        &current,
    ];
    let (ok, begun) = cm(&begin);
    assert!(ok, "{begun}");
    let id = begun["dispatch_request"].as_str().unwrap();
    assert!(!cm(&begin).0);
    let (ok, stale_lookup) = cm(&[
        "attempt",
        STEP,
        "reconcile",
        "thread",
        id,
        "--generation",
        "1",
        "--claim",
        &current,
    ]);
    assert!(!ok);
    assert!(
        stale_lookup["violations"][0]["message"]
            .as_str()
            .unwrap()
            .contains("claim --expect 2")
    );
    assert!(!end(&host, &c.root, &current, AttemptOutcome::Unknown, None).ok());
    let (ok, unknown) = cm(&[
        "attempt", STEP, "reject", "thread", id, "timeout", "--claim", &current,
    ]);
    assert!(!ok);
    assert_eq!(unknown["violations"][0]["rule"], "attempt-reject");
    let rejected = serde_json::json!({
        "error": "RPC thread/start: bad request",
        "code": -32602,
        "outcome": "rejected",
        "receipt": {"stage": "before-thread-start", "client_message_id": id},
    })
    .to_string();
    let rejection = [
        "attempt", STEP, "reject", "thread", id, &rejected, "--claim",
    ];
    assert!(!cm(&[&rejection[..], &[&old]].concat()).0);
    let (ok, refused) = cm(&[&rejection[..], &[&current]].concat());
    assert!(ok, "{refused}");
    let (ok, retried) = cm(&begin);
    assert!(ok, "{retried}");
    assert_ne!(retried["dispatch_request"], id);
    assert_eq!(retried["attempt"]["claim"], current);
    assert_eq!(retried["attempt"]["generation"], 2);
    let (ok, conflict) = cm(&[
        "attempt",
        STEP,
        "record",
        "thread",
        "old-thread",
        "--request",
        id,
        "--claim",
        &current,
    ]);
    assert!(!ok);
    assert_eq!(
        conflict["violations"][0]["rule"],
        "attempt-receipt-conflict"
    );
}

#[test]
fn every_later_dispatch_is_correlated_and_blocks_retry_until_reconciled() {
    let host = at("2026-10-19T09:00:00Z");
    for kind in ["thread", "turn", "session"] {
        let c = campaign(&host);
        let token = launched(&host, &c, None);
        for (first, id) in [("thread", "t-1"), ("turn", "u-1")] {
            assert!(begin(&host, &c.root, &token, first).ok());
            assert!(record(&host, &c.root, &token, first, id).ok());
        }
        let begun = begin(&host, &c.root, &token, kind);
        assert!(begun.ok(), "{kind}: {:?}", begun.violations);
        let before = c.files();
        let closed = end(&host, &c.root, &token, AttemptOutcome::Unknown, None);
        assert_eq!(rules(&closed), ["attempt-unknown"], "{kind}: {closed:?}");
        let restarted = restart(&host, &c.root, &token, None);
        assert!(!restarted.ok(), "{kind}: {restarted:?}");
        assert_eq!(
            rules(&begin(&host, &c.root, &token, kind)),
            ["attempt-unknown"],
            "{kind}",
        );
        assert_eq!(c.files(), before, "{kind}");
        let request = begun.fields["dispatch_request"].as_str().expect(kind);
        let current = status(&host, &c.root);
        assert_eq!(current.fields["attempt"]["actions"][2]["request"], request);
        assert!(current.fields["next"].as_str().unwrap().contains(request));
    }
}

#[path = "support/attention.rs"]
mod attention_fixture;

#[path = "support/timestamp_writes.rs"]
mod timestamp_writes;

#[test]
fn worker_pr_receipt_rejects_unknown_fields_before_writing_evidence() {
    let host = at("2026-11-29T01:02:00Z");
    let c = campaign(&host);
    let claim = launched(&host, &c, None);
    let before = c.files();
    let receipt = serde_json::json!({
        "step": "01-a/u/S1", "attempt": "01-a/u/S1#1", "generation": 1,
        "request": "request", "thread": "thread", "turn": "turn",
        "pr": "https://github.com/o/r/pull/1", "head": "a".repeat(40), "head_ref": "feature",
        "job_title": "untrusted matching field",
    });
    let refused = record(&host, &c.root, &claim, "worker-pr", &receipt.to_string());
    assert_eq!(rules(&refused), ["worker-pr-receipt"]);
    assert!(refused.violations[0].message.contains("unknown field"));
    assert_eq!(c.files(), before);
}

#[test]
fn every_cm_written_state_time_has_second_precision() {
    let host = at("2026-10-19T10:04:15Z");
    let began = at("2026-10-19T10:04:30Z");
    let recorded = at("2026-10-19T10:04:40Z");
    let c = campaign(&host);
    let root = &c.root;
    let step = target("01-a/u/S1");
    let writes = timestamp_writes::Writes(&c);
    writes.check();
    let ok = |result| {
        writes.wrote(result);
    };

    ok(commands::init(&host, &root.join("01-a/u")).unwrap());
    ok(declare(&host, &c, "01-a/u/S1", Lane::ClaudeCloud, &[]));
    let first = writes.wrote(launch(&host, &c, "01-a/u/S1", Some(30)));
    let first = first.fields["attempt"]["claim"].as_str().unwrap();
    assert_eq!(
        status(&host, root).fields["attempt"]["deadline"],
        "2026-10-19T10:34:15Z"
    );
    let claim = claim(&began, root, "session_b", 1).expect("the replacement claim");
    writes.check();
    assert_ne!(claim, first);
    ok(begin(&began, root, &claim, "turn"));
    assert!(
        status(&began, root).fields["attempt"]["actions"][0]
            .get("recorded")
            .is_none()
    );
    let returned = writes.wrote(record(&recorded, root, &claim, "turn", "turn-abc"));
    assert_eq!(
        returned.fields["attempt"]["actions"][0]["began"],
        "2026-10-19T10:04:30Z"
    );
    assert_eq!(
        returned.fields["attempt"]["actions"][0]["recorded"],
        "2026-10-19T10:04:40Z"
    );
    ok(end(&recorded, root, &claim, AttemptOutcome::Complete, None));

    let head = "abcdef0123456789abcdef0123456789abcdef01";
    ok(review::review(
        &recorded,
        root,
        &step,
        &ReviewArgs {
            pr: "https://github.com/o/r/pull/1",
            head,
            model: "astra",
            effort: "xhigh",
            verdict: "fix-required",
            findings: "1/0",
            cost: "1",
            wall: "2",
            delta: None,
        },
    )
    .unwrap());
    let report = root.join("report.md");
    fs::write(
        &report,
        format!(
            "```cm-review\nhead: {head}\nF1 | contract | introduced | src/lib.rs:40 | drops refusal details\nF2 | guideline | inherited | - | simplify a helper\n```\n"
        ),
    )
    .unwrap();
    ok(verdict::record(&recorded, root, &step, &report, Some("astra"), None).unwrap());
    ok(verdict::resolve(&recorded, root, &step, "R1.F1", head, &root.join(head)).unwrap());
    ok(verdict::close_followup(&recorded, root, "R1.F2", head).unwrap());

    ok(commands::amend(
        &recorded,
        root,
        &step,
        &commands::Amendment {
            parts: vec!["part-a".into()],
            ..commands::Amendment::default()
        },
    )
    .unwrap());
    for deadline in ["2026-10-19T10:04:50Z", "2026-10-19T10:08:37Z"] {
        ok(holds::watch_add(&recorded, root, &step, "log:errors", deadline).unwrap());
    }
    let later = at("2026-10-19T10:05:10Z");
    ok(sync::sync(&later, &FakeForge::default(), root).unwrap());
    ok(holds::watch_resolve(&later, root, &step, 1, &report).unwrap());
    ok(holds::watch_withdraw(&later, root, &step, 2, "no longer needed").unwrap());

    let resume = fs::read(root.join("RESUME.md")).unwrap();
    ok(ledger::owner_queue_add_blocking(
        &later,
        root,
        &QueueItem {
            title: "Choose the setting",
            context: "A decision is due.",
            question: "Proceed?",
            recommendation: "Yes.",
        },
        Some(&step),
    )
    .unwrap());
    let closed = at("2026-10-19T10:05:32Z");
    ok(ledger::owner_queue_answer(&closed, root, 1, "Yes.").unwrap());
    fs::write(root.join("RESUME.md"), resume).unwrap();
    ok(commands::advance(
        &closed,
        root,
        &target("01-a/u"),
        &Phase::Blocked("owner".into()),
        &Evidence::default(),
        None,
        None,
    )
    .unwrap());
    ok(commands::close(&closed, root).unwrap());
    let resume = fs::read_to_string(root.join("RESUME.md")).unwrap();
    let (_, body) = resume.split_once("\n\n# Resume").unwrap();
    fs::write(
        root.join("RESUME.md"),
        format!("> Campaign closed.\n\n# Resume{body}"),
    )
    .unwrap();
    ok(cm::lint::lint_at(root, closed.now()).unwrap());

    timestamp_writes::gated(&recorded);
    timestamp_writes::escalation(&recorded);
    timestamp_writes::dispatch(&began);
}

#[test]
fn reported_end_accepts_rfc3339_within_attempt_bounds() {
    let launch_time = at("2026-10-08T07:03:55Z");
    let later_action = at("2026-10-08T07:05:02Z");
    let host = at("2026-10-08T07:05:12.123456789Z");
    let first = Some("2026-10-08T07:04:20Z");
    let legacy = Some("2026-10-08T07:04Z");
    let cases = [
        (
            "UTC normalization to seconds",
            first,
            Some("2026-10-08T09:04:43.125+02:00"),
            Ok(Some("2026-10-08T07:04:43Z")),
        ),
        (
            "long fraction with an offset",
            first,
            Some("2026-10-08t08:04:43.123456789001+01:00"),
            Ok(Some("2026-10-08T07:04:43Z")),
        ),
        ("optional flag", first, None, Ok(None)),
        ("equal to first began", first, first, Ok(first)),
        (
            "equal to now",
            first,
            Some("2026-10-08T07:05:12.123456789Z"),
            Ok(Some("2026-10-08T07:05:12Z")),
        ),
        (
            "equal to now with trailing zeros",
            first,
            Some("2026-10-08T07:05:12.123456789000Z"),
            Ok(Some("2026-10-08T07:05:12Z")),
        ),
        (
            "subnanosecond above now",
            first,
            Some("2026-10-08T07:05:12.123456789001Z"),
            Err(()),
        ),
        (
            "subnanosecond below now",
            first,
            Some("2026-10-08T07:05:12.123456788999Z"),
            Ok(Some("2026-10-08T07:05:12Z")),
        ),
        (
            "floor used for storage across a second boundary",
            first,
            Some("2026-10-08T07:05:11.999999999001Z"),
            Ok(Some("2026-10-08T07:05:11Z")),
        ),
        (
            "subnanosecond above first began",
            first,
            Some("2026-10-08T07:04:20.000000000001Z"),
            Ok(first),
        ),
        (
            "subnanosecond below first began",
            first,
            Some("2026-10-08T07:04:19.999999999999Z"),
            Err(()),
        ),
        (
            "inside legacy minute",
            legacy,
            Some("2026-10-08T07:04:01Z"),
            Ok(Some("2026-10-08T07:04:01Z")),
        ),
        (
            "after legacy minute",
            legacy,
            Some("2026-10-08T07:05:01Z"),
            Ok(Some("2026-10-08T07:05:01Z")),
        ),
        (
            "no began lower bound",
            None,
            Some("2026-10-08T07:03:54Z"),
            Ok(Some("2026-10-08T07:03:54Z")),
        ),
        (
            "before first began",
            first,
            Some("2026-10-08T07:04:19Z"),
            Err(()),
        ),
        (
            "before legacy minute",
            legacy,
            Some("2026-10-08T07:03:59Z"),
            Err(()),
        ),
        (
            "future in the same second",
            first,
            Some("2026-10-08T07:05:12.124Z"),
            Err(()),
        ),
        (
            "future without began",
            None,
            Some("2026-10-08T07:05:13Z"),
            Err(()),
        ),
        ("unparsable", first, Some("tomorrow"), Err(())),
        ("caller input missing seconds", first, legacy, Err(())),
        (
            "caller offset missing colon",
            first,
            Some("2026-10-08T09:04:43+0200"),
            Err(()),
        ),
        (
            "lowercase separators",
            first,
            Some("2026-10-08t07:04:43z"),
            Ok(Some("2026-10-08T07:04:43Z")),
        ),
        (
            "space separator",
            first,
            Some("2026-10-08 07:04:43Z"),
            Err(()),
        ),
        (
            "missing offset",
            first,
            Some("2026-10-08T07:04:43"),
            Err(()),
        ),
        (
            "empty fraction",
            first,
            Some("2026-10-08T07:04:43.Z"),
            Err(()),
        ),
        (
            "positive offset limit",
            None,
            Some("2026-10-07T07:05:12+23:59"),
            Ok(Some("2026-10-06T07:06:12Z")),
        ),
        (
            "negative offset limit",
            None,
            Some("2026-10-07T07:05:12-23:59"),
            Ok(Some("2026-10-08T07:04:12Z")),
        ),
        (
            "negative zero offset",
            first,
            Some("2026-10-08T07:04:43-00:00"),
            Ok(Some("2026-10-08T07:04:43Z")),
        ),
    ];
    let invalid_offsets = [
        "2026-10-07T07:05:12+24:00",
        "2026-10-07T07:05:12-24:00",
        "2026-10-07T07:05:12+25:59",
        "2026-10-07T07:05:12-25:59",
        "2026-10-07T07:05:12+23:60",
        "2026-10-07T07:05:12-23:60",
    ]
    .into_iter()
    .map(|given| ("out-of-range offset", None, Some(given), Err(())));
    let fractional_inputs: Vec<_> = (1..=12)
        .map(|digits| format!("2026-10-08T07:04:43.{}Z", &"123456789012"[..digits]))
        .collect();
    let fractions = fractional_inputs.iter().map(|given| {
        (
            "fractional digits",
            first,
            Some(given.as_str()),
            Ok(Some("2026-10-08T07:04:43Z")),
        )
    });
    for (case, began, given, expected) in invalid_offsets.chain(fractions).chain(cases) {
        let c = campaign(&launch_time);
        let token = launched(&launch_time, &c, None);
        if let Some(began) = began {
            let start = at(began);
            if cm::host::is_stamp(began) {
                historical_pending_thread(&start, &c);
            } else {
                assert!(begin(&start, &c.root, &token, "thread").ok());
            }
            assert!(record(&start, &c.root, &token, "thread", "thread-abc").ok());
            assert!(begin(&later_action, &c.root, &token, "turn").ok());
            assert!(record(&later_action, &c.root, &token, "turn", "turn-abc").ok());
        }

        let before = c.files();
        let result = act(
            &host,
            &c.root,
            &token,
            Act::End {
                outcome: AttemptOutcome::Complete,
                file: None,
                at: given.map(str::to_owned),
            },
        );
        match expected {
            Ok(reported) => {
                assert!(result.ok(), "{case} {given:?}: {:?}", result.violations);
                let ended = &result.fields["attempt"]["ended"];
                assert_eq!(ended["at"], "2026-10-08T07:05:12Z", "{case}");
                assert_eq!(
                    ended.get("reported"),
                    reported.map(Value::from).as_ref(),
                    "{case}"
                );
                let dir = c.root.join("01-a/u");
                let path = store::state_path(&dir);
                let state = fs::read(&path).unwrap();
                let json: Value = store::read_json(&path).unwrap();
                assert_eq!(&json["steps"]["S1"]["attempt"]["ended"], ended, "{case}");
                let unit = store::load_unit(&dir).unwrap();
                commands::write_unit(&dir, &unit).unwrap();
                assert_eq!(fs::read(&path).unwrap(), state, "{case}");
                let lint = cm::lint::lint_at(&c.root, host.now()).unwrap();
                assert!(lint.ok(), "{case}: {:?}", lint.violations);
            }
            Err(()) => {
                assert_eq!(rules(&result), ["attempt-end-at"], "{case} {given:?}");
                assert_eq!(c.files(), before, "{case} {given:?}");
            }
        }
    }
}

#[test]
fn reported_leap_seconds_require_the_final_utc_minute_of_the_month() {
    let host = at("2026-10-08T07:05:12Z");
    for (given, reported) in [
        ("2026-10-08T07:04:60Z", None),
        ("2026-06-30T23:58:60.125Z", None),
        ("2026-06-30T22:59:60.123456789001Z", None),
        ("2024-02-28T23:59:60Z", None),
        ("2016-12-31T23:59:60-01:00", None),
        ("2026-10-08T08:04:60.123456789001+01:00", None),
        ("2016-12-31T23:59:60Z", Some("2016-12-31T23:59:59Z")),
        (
            "2017-01-01T00:59:60.999999999999+01:00",
            Some("2016-12-31T23:59:59Z"),
        ),
        (
            "2017-01-01T05:29:60.125+05:30",
            Some("2016-12-31T23:59:59Z"),
        ),
        ("2024-02-29T23:59:60Z", Some("2024-02-29T23:59:59Z")),
        ("2026-06-30T23:59:60Z", Some("2026-06-30T23:59:59Z")),
        ("2026-10-08T07:04:59Z", Some("2026-10-08T07:04:59Z")),
        (
            "2026-10-08T08:04:59.123456789001+01:00",
            Some("2026-10-08T07:04:59Z"),
        ),
    ] {
        let c = campaign(&host);
        let token = launched(&host, &c, None);
        let state = store::state_path(&c.root.join("01-a/u"));
        let journal = c.root.join("JOURNAL.md");
        let before = (fs::read(&state).unwrap(), fs::read(&journal).unwrap());
        let result = act(
            &host,
            &c.root,
            &token,
            Act::End {
                outcome: AttemptOutcome::Complete,
                file: None,
                at: Some(given.to_owned()),
            },
        );
        if let Some(reported) = reported {
            assert!(result.ok(), "{given}: {:?}", result.violations);
            let json: Value = store::read_json(&state).unwrap();
            assert_eq!(
                json["steps"]["S1"]["attempt"]["ended"]["reported"], reported,
                "{given}"
            );
        } else {
            assert_eq!(rules(&result), ["attempt-end-at"], "{given}");
            assert_eq!(fs::read(&state).unwrap(), before.0, "{given}");
            assert_eq!(fs::read(&journal).unwrap(), before.1, "{given}");
        }
    }
}

#[test]
fn a_reported_end_survives_a_second_sync_without_changes() {
    let host = at("2026-10-08T07:05:12Z");
    let c = campaign(&host);
    let token = launched(&host, &c, None);
    let result = act(
        &host,
        &c.root,
        &token,
        Act::End {
            outcome: AttemptOutcome::Complete,
            file: None,
            at: Some("2026-10-08T07:04:57Z".into()),
        },
    );
    assert!(result.ok(), "{:?}", result.violations);
    let path = store::state_path(&c.root.join("01-a/u"));
    let bytes = fs::read(&path).unwrap();
    let forge = FakeForge::default();
    assert!(sync::sync(&host, &forge, &c.root).unwrap().ok());
    git(&c.root, &["add", "."]);
    git(&c.root, &["commit", "-qm", "first sync"]);
    let later = at("2026-10-08T07:05:13Z");
    assert!(sync::sync(&later, &forge, &c.root).unwrap().ok());
    assert_eq!(git(&c.root, &["status", "--porcelain"]), "");
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert!(cm::lint::lint_at(&c.root, later.now()).unwrap().ok());
}

#[test]
fn legacy_and_second_precision_attempts_survive_reads_and_quiet_sync() {
    for (deadline, recorded, before, expires) in [
        (
            "2026-10-19T10:04Z",
            None,
            "2026-10-19T10:03:59Z",
            "2026-10-19T10:04:00Z",
        ),
        (
            "2026-10-19T10:04:30Z",
            Some("2026-10-19T10:02:13Z"),
            "2026-10-19T10:04:29Z",
            "2026-10-19T10:04:30Z",
        ),
    ] {
        let host = at("2026-10-19T10:01:12Z");
        let c = campaign(&host);
        let claim = launched(&host, &c, None);
        assert!(begin(&host, &c.root, &claim, "turn").ok());
        assert!(record(&host, &c.root, &claim, "turn", "turn-abc").ok());

        let dir = c.root.join("01-a/u");
        let path = store::state_path(&dir);
        let mut value: Value = store::read_json(&path).unwrap();
        let step = &mut value["steps"]["S1"];
        step["attempt"]["deadline"] = deadline.into();
        let action = step["attempt"]["actions"][0].as_object_mut().unwrap();
        if let Some(at) = recorded {
            action.insert("recorded".into(), at.into());
        } else {
            // Older writers omit the unknown field when rewriting the unit.
            action.remove("recorded");
            action.insert("began".into(), "2026-10-19T10:01Z".into());
            step["since"] = "2026-10-19T10:01Z".into();
        }
        store::write_json(&path, &value).unwrap();
        let unit = store::load_unit(&dir).unwrap();
        commands::write_unit(&dir, &unit).unwrap();
        assert_eq!(store::read_json::<Value>(&path).unwrap(), value);
        let state = fs::read(&path).unwrap();
        let rendered = fs::read(dir.join("STATE.md")).unwrap();
        assert!(
            std::str::from_utf8(&rendered)
                .unwrap()
                .contains(value["steps"]["S1"]["since"].as_str().unwrap())
        );
        let mut reader = at(before);
        let read = status(&reader, &c.root);
        assert_eq!(read.fields["plan"], "resume");
        assert_eq!(
            read.fields["attempt"]["actions"][0]
                .get("recorded")
                .and_then(Value::as_str),
            recorded
        );
        assert_eq!(status(&at(expires), &c.root).fields["plan"], "expired");

        let forge = FakeForge::default();
        assert!(sync::sync(&reader, &forge, &c.root).unwrap().ok());
        assert_eq!(fs::read(&path).unwrap(), state);
        assert_eq!(fs::read(dir.join("STATE.md")).unwrap(), rendered);
        git(&c.root, &["add", "."]);
        git(&c.root, &["commit", "-qm", "first sync"]);
        reader.now += jiff::SignedDuration::from_secs(1);
        assert!(sync::sync(&reader, &forge, &c.root).unwrap().ok());
        assert_eq!(git(&c.root, &["status", "--porcelain"]), "");
    }
}

#[test]
fn part_rollup_uses_the_latest_instant_across_timestamp_precisions() {
    let host = at("2026-10-19T10:04:55Z");
    let c = campaign(&host);
    let earlier = ("2026-10-19T10:04Z", "abcdef0");
    let later = ("2026-10-19T10:04:30Z", "abcdef1");
    for parts in [[earlier, later], [later, earlier]] {
        let mut step = Step::new("2026-10-19T10:03Z");
        step.track.state = Phase::Launched;
        for (i, (since, sha)) in parts.into_iter().enumerate() {
            let mut part = Track::new(since);
            part.apply(
                Phase::PrOpen,
                since,
                &Evidence {
                    sha: Some(sha.into()),
                    ..Evidence::default()
                },
            );
            step.parts.insert(format!("part-{i}"), part);
        }
        assert_eq!(
            step.roll_up_all(false, "2026-10-19T10:04:55Z", &Evidence::default(), &c.root,),
            vec![(Phase::Launched, Phase::PrOpen)]
        );
        assert_eq!(step.track.evidence.sha.as_deref(), Some(later.1));
    }
}
