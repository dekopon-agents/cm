//! The API and gh append to one log so the order across them is observable.
use super::*;
use std::cell::Cell;
use std::io::Write;

const WORK: &str = "card-1";
const BUG: &str = "card-1~bug~1";
const REVIEW: &str = "card-1~review~1";
const SECOND: &str = "card-1~ship~2";
const HEAD: &str = "1111111111111111111111111111111111111111";
const COMMIT: &str = "2222222222222222222222222222222222222222";
const REVERT: &str = "3333333333333333333333333333333333333333";
const CLEAR: &str = "/v1/epochs/demo/cards/card-1/landing/clear";
const CHECKED: &str = "/v1/epochs/demo/claims/claim-1/cards/card-1/landing";
const CANCEL: &[&str] = &[
    "force",
    "--card",
    WORK,
    "cancel",
    "--dependents",
    "keep",
    "--reason",
    "stop",
];
const REPLACE: &[&str] = &[
    "force", "--card", BUG, "ship", "--result", "replace", "--reason", "split",
];
const RESULT: &[&str] = &[
    "bug-result",
    "replace",
    "--lane",
    "disputes",
    "--claim",
    "claim-1",
    "--reason",
    "split",
];
const ANSWER: &[&str] = &[
    "answer",
    "--card",
    BUG,
    "replace",
    "--commit",
    COMMIT,
    "--summary",
    "split",
];

fn submit(index: u32, head: &str, gate: &str) -> Value {
    json!({"seq": index, "at": 1, "actor":"build","verb":"submit","opened":[gate],
        "event":{"verb":"submit","card":WORK,"generation":index,"adopts":[],
            "revision":{"kind":"pull","head":head,"patch":HEAD,"pull":"https://forge.example.invalid/o/r/pull/7"}},
        "receipt":{"kind":"submitted","card":WORK,"submission":index}})
}

struct Scene {
    work: Value,
    notes: Vec<String>,
    second_notes: Vec<String>,
    refusals: usize,
    stale: bool,
    submitted_during_cancel: bool,
    lost_reply: bool,
    joins_after_refusal: Option<bool>,
    gate: &'static str,
}

impl Scene {
    fn queued() -> Self {
        let mut work = view(WORK, "build", work_role(&[]), &[], 1);
        work["detail"]["submissions"] = json!(1);
        work["detail"]["role"]["landing"] = json!(true);
        work["detail"]["role"]["ship_generation"] = json!(7);
        work["history"] = json!([submit(1, HEAD, REVIEW)]);
        Self {
            work,
            notes: vec![arming(HEAD, "none"), armed(HEAD, "E1")],
            second_notes: vec![],
            refusals: 1,
            stale: false,
            submitted_during_cancel: false,
            lost_reply: false,
            joins_after_refusal: None,
            gate: "ship",
        }
    }

    fn unmarked() -> Self {
        let mut scene = Self::queued();
        scene.work["detail"]["role"] = work_role(&[]);
        scene.refusals = 0;
        scene
    }

    fn resubmitted_after_drop(head: &str) -> Self {
        let mut scene = Self::queued();
        scene.work["detail"]["submissions"] = json!(2);
        scene.work["history"]
            .as_array_mut()
            .unwrap()
            .push(submit(2, head, SECOND));
        scene.second_notes.push(arming(head, "M1"));
        scene
    }

    fn run(self, w: &World, args: &[&str], calls: &[(&str, Vec<Value>)]) -> (Output, StandIn) {
        w.gh(calls);
        let tokens = w.path("tokens");
        for scope in ["read", "admin", "plan"] {
            token(&tokens, "demo", scope, None);
        }
        token(&tokens, "demo", "work", Some("disputes"));
        let log = w.path("gh/log");
        let attempts = Cell::new(0);
        let clears = Cell::new(0);
        let reads = Cell::new(0);
        let mut bug = view(BUG, "disputes", json!({"kind":"bug","why":"hand"}), &[], 1);
        bug["line"]["subject"] = json!(WORK);
        if args == RESULT {
            bug["line"]["state"] = json!("working");
            bug["detail"]["standing"] = json!({"kind":"working","claim":"claim-1","launch":"one","generation":1,"cut":false});
        }
        let patience = if self.lost_reply { "4" } else { "0" };
        let runs = RunStore::default();
        let base = w.r.clone();
        let api = StandIn::start(move |req, _| {
            let record = |what: &str| {
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&log)
                    .unwrap();
                writeln!(file, "{what}").unwrap();
            };
            let written = |receipt: Value| {
                (
                    200,
                    json!({"repeated":false,"receipt":receipt,"opened":[]}).to_string(),
                )
            };
            let path = req.path.as_str();
            if path.starts_with("/v1/epochs/demo/runs") {
                return runs.answer(req);
            }
            if board_read(req) {
                let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
                let mut line = self.work["line"].clone();
                if self
                    .joins_after_refusal
                    .is_none_or(|joins| joins == (attempts.get() > 0))
                {
                    line["waits_on"] = json!([{"card":"root","lane":"build"}]);
                }
                board["cards"] = if self.lost_reply && attempts.get() > self.refusals {
                    json!([line])
                } else {
                    json!([bug["line"], line])
                };
                return (200, board.to_string());
            }
            if events_read(req) {
                return (200,json!({"lineage":"l-1","page":"all","entries":[{
                    "seq":1,"at":1,"actor":"t","verb":"create",
                    "event":{"verb":"create","lane":"build","parent":{"card":BUG,"generation":1,"front":true},
                    "file":{"reference":format!("file@{COMMIT}"),"hash":"00"}}}]}).to_string());
            }
            if req.method == "GET" {
                let card = path.rsplit('/').next().unwrap();
                let mut seen = match card {
                    WORK => {
                        reads.set(reads.get() + 1);
                        if self.submitted_during_cancel && attempts.get() == 0 {
                            return (200, view(WORK, "build", work_role(&[]), &[], 1).to_string());
                        }
                        let mut seen = self.work.clone();
                        if seen["detail"]["role"]["landing"] == true {
                            seen["detail"]["generation"] = json!(reads.get());
                        }
                        seen
                    }
                    "root" => view("root", "build", work_role(&[]), &[], 1),
                    BUG => bug.clone(),
                    REVIEW => {
                        let mut seen = view(REVIEW, "review", ship_role(), &[], 1);
                        seen["detail"]["role"]["gate"] = json!("review");
                        seen["history"][0]["opened"] = json!([CARD]);
                        seen
                    }
                    CARD => {
                        let mut gate = view(CARD, "ship", ship_role(), &self.notes, 1);
                        gate["detail"]["role"]["gate"] = json!(self.gate);
                        if self.work["detail"]["role"]["landing"] == true
                            && self.work["detail"]["role"]["ship_generation"].is_null()
                        {
                            gate["line"]["state"] = json!("working");
                            gate["detail"]["standing"] = json!({"kind":"working","claim":"ship-1","launch":"two","generation":1,"cut":false});
                        }
                        gate
                    }
                    SECOND => {
                        let mut seen = view(SECOND, "ship", ship_role(), &self.second_notes, 1);
                        seen["detail"]["role"]["submission"] = json!(2);
                        seen
                    }
                    _ => panic!("{path}"),
                };
                if matches!(card, REVIEW | CARD | SECOND) {
                    seen["line"]["subject"] = json!(WORK);
                }
                return (200, seen.to_string());
            }
            match path {
                CLEAR | CHECKED => {
                    quota::assert_scope(req, if path == CHECKED { "work" } else { "plan" });
                    let body = req.json();
                    assert_eq!(body["lineage"], "l-1");
                    assert_eq!(body["submissions"], self.work["detail"]["submissions"]);
                    assert_eq!(body["generation"], reads.get());
                    assert_eq!(body["ship_generation"], 7);
                    assert!(body["reason"].as_str().is_some_and(|s| !s.is_empty()));
                    let name = if path == CHECKED {
                        assert_eq!(body["form"], "checked");
                        "disputes"
                    } else {
                        "plan"
                    };
                    let token = std::fs::read_to_string(tokens.join(crate::common::filename(name)))
                        .unwrap();
                    assert!(
                        req.header("authorization")
                            == Some(format!("Bearer {}", token.trim()).as_str())
                    );
                    record("clear");
                    clears.set(clears.get() + 1);
                    if self.stale && clears.get() == 1 {
                        return (409, problem("stale_edit", "gate changed"));
                    }
                    written(json!({"kind":"edited","card":WORK}))
                }
                _ if path.ends_with("/starts") => (
                    200,
                    json!({"lane":"disputes","launch":req.json()["launch"]}).to_string(),
                ),
                _ if path.ends_with("/claims") => {
                    let claim = json!({"kind":"claimed","repeated":false,"claim":"claim-1",
                        "card":BUG,"card_kind":"bug","generation":1,"pins":[],
                        "target":{"repository":"o/r","branch":"card/demo/card-1","base":{"from":"client","commit":base}},
                        "lease_until":4000000000u64,"packet":"Read the bug."});
                    (200, claim.to_string())
                }
                _ if path.ends_with("/notes") => written(json!({"kind":"noted","card":BUG})),
                _ if path.ends_with("/release") => written(json!({"kind":"released","card":BUG})),
                _ if path.ends_with("/force")
                    || path.ends_with("/result")
                    || path.ends_with("/cancel") =>
                {
                    if path.ends_with("/force") {
                        quota::assert_scope(req, "admin");
                        assert!(
                            !req.claims()["scopes"]
                                .as_array()
                                .unwrap()
                                .contains(&json!("landing:clear:all"))
                        );
                    }
                    attempts.set(attempts.get() + 1);
                    if attempts.get() <= self.refusals {
                        record("refused");
                        return (409, problem("landing", "card-1 may land"));
                    }
                    if self.lost_reply && attempts.get() == self.refusals + 1 {
                        record("lost");
                        return (
                            502,
                            problem("store", "receipt lost after accepting the result"),
                        );
                    }
                    record("accepted");
                    written(json!({"kind":"submitted","card":BUG,"submission":1}))
                }
                _ => panic!("{path}"),
            }
        });
        let out = cm_command()
            .env("XDG_STATE_HOME", w.path("state"))
            .env("XDG_CONFIG_HOME", w.path("config"))
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", w.path("tokens"))
            .env("CM_PATIENCE_SECONDS", patience)
            .env("GH_STANDIN", w.path("gh"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    w.path("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .args(["--epoch", "demo"])
            .args(args)
            .output()
            .unwrap();
        assert!(w.log("refused").is_empty(), "{:?}", w.log("refused"));
        (out, api)
    }
}

fn live(back: Value) -> Vec<(&'static str, Vec<Value>)> {
    vec![
        (READ, vec![ok(queued(HEAD, "E1")), back]),
        (DEQUEUE, vec![ok(json!({}))]),
    ]
}

#[test]
fn cancel_and_replace_remove_read_clear_then_retry_the_same_write() {
    for args in [
        CANCEL,
        REPLACE,
        RESULT,
        ANSWER,
        &[
            "force",
            "--card",
            "root",
            "cancel",
            "--dependents",
            "cancel",
            "--reason",
            "stop",
        ],
    ] {
        let w = world();
        let (out, api) = Scene::queued().run(&w, args, &live(ok(pr(HEAD))));
        assert!(out.status.success(), "{args:?} {:?}", text(&out));
        assert_eq!(
            w.log("log"),
            ["refused", READ, DEQUEUE, READ, "clear", "accepted"]
        );
        let writes = api.writes();
        let n = writes.len();
        assert_eq!(
            writes[n - 2].path,
            if args == RESULT || args == ANSWER {
                CHECKED
            } else {
                CLEAR
            }
        );
        assert_eq!(writes[n - 3].json(), writes[n - 1].json());
    }
}

fn saved_replace(w: &World) -> PathBuf {
    std::fs::create_dir(w.path(".cm")).unwrap();
    let unsent = w.path(".cm/unsent.json");
    std::fs::write(&unsent,json!({"signer":"lane","epoch":"demo","lane":"disputes","claim":"claim-1","launch":"one","card":BUG,
        "report":{"route":"submit_result","files":[],"body":{"kind":"result","result":"replace","reason":"split","adopts":[],
            "revision":{"kind":"commit","commit":COMMIT}}}}).to_string()).unwrap();
    unsent
}

#[test]
fn resend_checks_the_queue_under_the_saved_bug_claim() {
    let w = world();
    let unsent = saved_replace(&w);
    let (out, api) = Scene::queued().run(
        &w,
        &[
            "work",
            "--resend",
            "--worktree",
            w.dir.path().to_str().unwrap(),
        ],
        &live(ok(pr(HEAD))),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.writes()[1].path, CHECKED);
    assert!(!unsent.exists());
}

#[test]
fn an_app_needs_the_update_rule_and_no_other_pull_error() {
    let mut missing = app_pull(pr(HEAD));
    missing["data"]["repository"]["pullRequest"]["baseRef"]["refUpdateRule"] = Value::Null;
    let mut mixed = app_pull(pr(HEAD));
    mixed["errors"] = json!([mixed["errors"][0], {
        "type": "FORBIDDEN", "message": "Resource not accessible by integration",
        "path": ["repository", "pullRequest", "mergeQueueEntry"]
    }]);
    let mut incomplete = mixed.clone();
    incomplete["data"] = Value::Null;
    let mut other = app_pull(pr(HEAD));
    other["errors"][0]["type"] = json!("INTERNAL");
    for (pull, field) in [
        (missing, "branchProtectionRule"),
        (mixed, "mergeQueueEntry"),
        (incomplete, "mergeQueueEntry"),
        (other, "branchProtectionRule"),
    ] {
        let w = world();
        let (out, _) = Scene::queued().run(&w, CANCEL, &[(READ, vec![partial(pull)])]);
        let stderr = text(&out).1;
        assert!(!out.status.success() && stderr.contains(field), "{stderr}");
        assert!(stderr.contains("branchProtectionRule"), "{stderr}");
        assert!(
            stderr.contains("Resource not accessible by integration"),
            "{stderr}"
        );
        assert_eq!(w.log("log"), ["refused", READ]);
    }
}

#[test]
fn merge_on_readback_failed_dequeue_and_uncertain_reads_keep_the_mark() {
    for args in [CANCEL, REPLACE, RESULT] {
        for (calls, reason) in [
            (live(ok(merged(HEAD, COMMIT))), COMMIT),
            (live(refused(1, "cannot read back")), "cannot read back"),
            (live(ok(queued(HEAD, "E1"))), "E1"),
            (
                live(ok(removed(HEAD, "M", Some("merged"), QUEUE))),
                "not confirmed",
            ),
            (
                vec![
                    (READ, vec![ok(queued(HEAD, "E1"))]),
                    (DEQUEUE, vec![refused(1, "cannot remove")]),
                ],
                "cannot remove",
            ),
            (vec![(READ, vec![refused(1, "cannot read")])], "cannot read"),
            (
                vec![(
                    READ,
                    vec![ok(set(
                        pr(HEAD),
                        "mergeQueueEntry",
                        entry("other", "someone", HEAD),
                    ))],
                )],
                "someone",
            ),
        ] {
            let w = world();
            let (out, _) = Scene::queued().run(&w, args, &calls);
            let stderr = text(&out).1;
            assert!(
                !out.status.success() && stderr.contains(reason),
                "{args:?} {reason}: {stderr}"
            );
            if reason == COMMIT && args != CANCEL {
                assert!(stderr.contains("resume or a forced ship"), "{stderr}");
            }
            assert_eq!(w.count("clear") + w.count("accepted"), 0);
            assert_eq!(w.count(DEQUEUE), usize::from(calls.len() > 1));
        }
    }
}

#[test]
fn cancel_and_replace_dequeue_the_apps_entry_after_a_lost_reply() {
    for args in [CANCEL, REPLACE] {
        let w = world();
        let mut scene = Scene::queued();
        scene.notes = vec![arming(HEAD, "none")];
        let calls = [
            (READ, vec![ok(queued_by_app(HEAD)), ok(pr(HEAD))]),
            (DEQUEUE, vec![ok(json!({}))]),
        ];
        let (out, _) = scene.run(&w, args, &calls);
        assert!(out.status.success(), "{args:?} {:?}", text(&out));
        assert_eq!(
            w.log("log"),
            ["refused", READ, DEQUEUE, READ, "clear", "accepted"]
        );
    }
}

#[test]
fn cancel_dequeues_the_new_entry_on_a_resubmitted_pull() {
    let w = world();
    let mut scene = Scene::resubmitted_after_drop(&w.r);
    scene.second_notes.push(armed(&w.r, "E2"));
    let calls = [
        (READ, vec![ok(queued(&w.r, "E2")), ok(pr(&w.r))]),
        (DEQUEUE, vec![ok(json!({}))]),
    ];
    let (out, _) = scene.run(&w, CANCEL, &calls);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        w.log("log"),
        ["refused", READ, DEQUEUE, READ, "clear", "accepted"]
    );
}

#[test]
fn cancel_keeps_the_mark_when_only_the_earlier_drop_is_confirmed() {
    let w = world();
    let scene = Scene::resubmitted_after_drop(&w.r);
    let earlier_drop = removed(&w.r, "M1", Some("merge_conflict"), QUEUE);
    let (out, _) = scene.run(&w, CANCEL, &[(READ, vec![ok(earlier_drop)])]);
    assert_eq!(w.log("log"), ["refused", READ]);
    let stderr = text(&out).1;
    assert!(
        !out.status.success() && stderr.contains("not confirmed"),
        "{stderr}"
    );
}

#[test]
fn direct_commit_and_revert_on_an_earlier_gate_use_its_own_head() {
    for args in [CANCEL, REPLACE, RESULT] {
        for (status, reason) in [
            (None, COMMIT),
            (Some(held()), ""),
            (Some(json!({"out":"diverged"})), COMMIT),
            (Some(refused(1, "main unavailable")), "main unavailable"),
        ] {
            let w = world();
            let mut scene = Scene::queued();
            scene.work["detail"]["submissions"] = json!(2);
            scene.work["history"]
                .as_array_mut()
                .unwrap()
                .push(submit(2, REVERT, SECOND));
            scene.notes = vec![landing(HEAD, COMMIT, HEAD)];
            let (commit, revert) = (holds_on(COMMIT), holds_on(REVERT));
            let mut calls = vec![
                (commit.as_str(), vec![held()]),
                (READ, vec![ok(pr(REVERT))]),
            ];
            if let Some(status) = status {
                scene
                    .notes
                    .push(format!("reverting {COMMIT} as {REVERT}: red"));
                calls.push((&revert, vec![status]));
            }
            let (out, _) = scene.run(&w, args, &calls);
            assert_eq!(
                out.status.success(),
                reason.is_empty(),
                "{args:?} {:?}",
                text(&out)
            );
            assert!(text(&out).1.contains(reason), "{:?}", text(&out));
            assert_eq!(w.count("clear"), usize::from(reason.is_empty()));
            assert_eq!(w.count("accepted"), usize::from(reason.is_empty()));
        }
    }
}

#[test]
fn failed_checks_after_a_direct_attempt_check_main_before_giving_a_fix() {
    let w = world();
    let s = ship(
        &w,
        &[landing(&w.r, COMMIT, HEAD)],
        &[
            (READ, vec![ok(pr(&w.r))]),
            (CHECKS, vec![status_failed("test")]),
        ],
    );
    s.fixed("failed");
    s.marks(&["clear"]);
}

#[test]
fn a_continue_between_submissions_has_its_own_ship_gate() {
    let w = world();
    let mut scene = Scene::queued();
    let first = submit(1, HEAD, REVIEW);
    scene.work["detail"]["submissions"] = json!(3);
    scene.work["history"] = json!([first, {
        "seq":2, "at":2, "actor":"admin", "verb":"force", "opened":[SECOND],
        "event":{"verb":"force","card":WORK,"reason":"retry",
            "form":{"kind":"continue","adopts":[],"revision":first["event"]["revision"]}}
    }, submit(3, REVERT, "review-3")]);
    scene.work["history"][2]["opened"] = json!([]);
    let (out, _) = scene.run(&w, CANCEL, &live(ok(pr(REVERT))));
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        w.log("log"),
        ["refused", READ, DEQUEUE, READ, "clear", "accepted"]
    );
}

#[test]
fn unmarked_hand_merge_open_unreadable_or_no_submission() {
    for args in [CANCEL, REPLACE, RESULT] {
        for (answer, reason) in [
            (ok(merged(HEAD, COMMIT)), COMMIT),
            (ok(pr(HEAD)), ""),
            (refused(1, "forge down"), "couldn't check"),
        ] {
            let w = world();
            let (out, _) = Scene::unmarked().run(&w, args, &[(READ, vec![answer])]);
            assert_eq!(out.status.success(), reason != COMMIT, "{:?}", text(&out));
            assert!(text(&out).1.contains(reason), "{:?}", text(&out));
            assert_eq!(w.count(READ), 1);
            assert_eq!(w.count("accepted"), usize::from(reason != COMMIT));
        }
    }
    let w = world();
    let mut scene = Scene::unmarked();
    scene.work["history"] = json!([]);
    let (out, api) = scene.run(&w, CANCEL, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.requests().len(), 2);
    assert_eq!(w.log("log"), ["accepted"]);
}

#[test]
fn manual_clear_needs_a_reason_and_release_never_clears() {
    let w = world();
    let command = ["card", "clear-landing", "--card", WORK];
    let (out, api) = Scene::queued().run(&w, &command, &[]);
    assert!(!out.status.success() && text(&out).1.contains("--reason"));
    assert!(api.requests().is_empty());
    let reason = "Reverted on main";
    let (out, api) = Scene::queued().run(&w, &[&command[..], &["--reason", reason]].concat(), &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.writes()[0].json()["reason"], reason);
    let mut scene = Scene::queued();
    scene.refusals = 0;
    let (out, api) = scene.run(
        &w,
        &["force", "--card", WORK, "release", "--reason", "stuck"],
        &[],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.writes().len(), 1);
    assert_eq!(api.writes()[0].json()["form"], "release");
}

#[test]
fn busy_ship_and_unanswered_enqueue_stop_before_clear() {
    let w = world();
    let mut scene = Scene::queued();
    scene.work["detail"]["role"]
        .as_object_mut()
        .unwrap()
        .remove("ship_generation");
    let (out, _) = scene.run(&w, CANCEL, &[]);
    assert!(text(&out).1.contains("working"), "{:?}", text(&out));
    assert_eq!(w.log("log"), ["refused"]);
    let mut scene = Scene::queued();
    scene.notes.pop();
    let (out, _) = scene.run(&w, CANCEL, &[(READ, vec![ok(pr(HEAD))])]);
    assert!(text(&out).1.contains("not confirmed"), "{:?}", text(&out));
    assert_eq!(w.count("clear"), 0);
}

#[test]
fn stale_clear_and_new_marks_repeat_both_reads_with_a_bound() {
    let w = world();
    let mut scene = Scene::queued();
    scene.stale = true;
    scene.refusals = 3;
    let (out, _) = scene.run(
        &w,
        CANCEL,
        &[(READ, vec![ok(removed(HEAD, "M", None, "shipper"))])],
    );
    assert!(
        !out.status.success() && text(&out).1.contains("refused landing"),
        "{:?}",
        text(&out)
    );
    assert_eq!(
        w.log("log"),
        [
            "refused", READ, "clear", READ, "clear", "refused", READ, "clear", "refused"
        ]
    );
}

#[test]
fn no_enqueue_or_direct_push_without_a_mark_reply() {
    for disconnect in [true, false] {
        let fail = |api: &mut Api| {
            api.landing_failure = Some(if disconnect {
                Reply::Disconnect
            } else {
                Reply::Answer(409, problem("landing_gate", "wrong gate"))
            });
        };
        let w = world();
        let s = ship_with(&w, &[], &calls(&arms(&w, 0)), fail);
        s.marks(&["set"]);
        assert_eq!(w.count(&enqueue(&w.r)), 0);
        assert!(!s.out.status.success());
        let (w, origin, before) = direct_world();
        let s = direct(&w, &[], &[(READ, vec![titled(&w.r)])], fail);
        s.marks(&["set"]);
        assert_eq!(main_of(&origin), before);
        assert!(!s.out.status.success());
    }
}

#[test]
fn moved_head_dequeue_reads_back_before_clearing_or_fixing() {
    for merged_back in [false, true] {
        let w = world();
        let notes = [arming(&w.r, "none"), armed(&w.r, "E1")];
        let back = if merged_back {
            ok(merged(&w.r, &w.merge))
        } else {
            ok(pr(&w.merge))
        };
        let s = ship(
            &w,
            &notes,
            &[
                (READ, vec![ok(queued(&w.merge, "E1")), back]),
                (DEQUEUE, vec![ok(json!({}))]),
            ],
        );
        assert_eq!(w.log("log"), [READ, DEQUEUE, READ]);
        if merged_back {
            s.accepted(&w.merge);
            s.marks(&[]);
        } else {
            s.fixed("the branch changed");
            s.marks(&["clear"]);
        }
    }
}

#[test]
fn unreadable_final_pull_and_merge_in_progress_keep_the_mark() {
    for refused_read in [false, true] {
        let w = world();
        let mut c = arms(&w, 0);
        let last = if refused_read {
            refused(1, "can't read")
        } else {
            ok(removed(&w.r, "M1", Some("merged"), QUEUE))
        };
        c[0].1 = vec![ok(pr(&w.r)), ok(pr(&w.r)), last];
        let s = ship(&w, &[], &calls(&c));
        s.asked(if refused_read {
            "can't read"
        } else {
            "two hours ran out"
        });
        s.marks(&["set"]);
    }
}

#[test]
fn plain_cancel_respects_busy_work_and_checks_a_landing_refusal() {
    let args = [
        "card",
        "cancel",
        "--card",
        "root",
        "--dependents",
        "cancel",
        "--reason",
        "stop",
    ];
    let w = world();
    let (out, api) = Scene::queued().run(&w, &args, &[]);
    assert!(
        !out.status.success() && text(&out).1.contains("cm force"),
        "{:?}",
        text(&out)
    );
    assert!(api.writes().is_empty());
    let mut scene = Scene::queued();
    scene.submitted_during_cancel = true;
    let (out, api) = scene.run(&w, &args, &live(ok(pr(HEAD))));
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        w.log("log"),
        ["refused", READ, DEQUEUE, READ, "clear", "accepted"]
    );
    assert!(api.writes()[2].path.ends_with("/root/cancel"));
}

#[test]
fn work_replaces_under_its_bug_claim_after_a_verified_dequeue() {
    let w = world();
    let args = replace_worker(&w);
    let (out, api) = Scene::queued().run(&w, &args, &live(ok(pr(HEAD))));
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        w.log("log"),
        ["refused", READ, DEQUEUE, READ, "clear", "accepted"]
    );
    assert!(api.writes().iter().any(|r| r.path == CHECKED));
}

fn replace_worker(w: &World) -> Vec<&str> {
    vec![
        "work",
        "--lane",
        "disputes",
        "--launch",
        "one",
        "--card",
        BUG,
        "--worktree",
        w.checkout.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        r#"printf '{"result":"replace","reason":"split"}' > .cm/result.json"#,
    ]
}

#[test]
fn a_revert_push_without_the_commit_on_main_keeps_the_mark() {
    let (w, origin, before) = direct_world();
    let landed = landed_by_hand(&w, &origin, &before);
    // The receive side acknowledges the revert but still advertises the landing.
    executable(
        &origin.join("hooks/post-receive"),
        &format!("#!/bin/sh\ngit update-ref refs/heads/main {landed}\n"),
    );
    let red = listed(&[(5, "cm API", "completed", "failure")]);
    let s = direct(
        &w,
        &[landing(&w.r, &landed, &before)],
        &[(READ, vec![ok(pr(&w.r))]), (RUNS, vec![red])],
        |_| {},
    );
    s.asked("does not show revert");
    s.marks(&[]);
    assert_eq!(main_of(&origin), landed);
}

#[test]
fn a_refused_clear_never_reports_a_conflict() {
    let w = world();
    let s = ship_with(
        &w,
        &[arming(&w.r, "none"), armed(&w.r, "E1")],
        &[(
            READ,
            vec![ok(removed(&w.r, "M1", Some("merge_conflict"), QUEUE))],
        )],
        |api| {
            api.landing_failure = Some(Reply::Answer(409, problem("landing_gate", "gate changed")))
        },
    );
    s.marks(&["clear"]);
    s.released("gate changed");
}

#[test]
fn unmarked_current_submission_without_history_checks_the_pull() {
    let w = world();
    let mut scene = Scene::unmarked();
    scene.work["detail"]["standing"] = json!({"kind":"submitted","stage":1,
        "submission":{"adopts":[],"revision":scene.work["history"][0]["event"]["revision"]}});
    scene.work["history"] = json!([]);
    let (out, api) = scene.run(&w, CANCEL, &[(READ, vec![ok(merged(HEAD, COMMIT))])]);
    assert!(
        !out.status.success() && text(&out).1.contains(COMMIT),
        "{:?}",
        text(&out)
    );
    assert!(api.writes().is_empty());
}

#[test]
fn bare_replace_recovers_the_receipt_after_the_claim_closes() {
    let w = world();
    let mut scene = Scene::queued();
    scene.lost_reply = true;
    let (out, api) = scene.run(&w, RESULT, &live(ok(pr(HEAD))));
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        w.log("log"),
        ["refused", READ, DEQUEUE, READ, "clear", "lost", "accepted"]
    );
    assert_eq!(api.requests().iter().filter(|r| board_read(r)).count(), 1);
    let writes = api.writes();
    assert_eq!(writes[2].json(), writes[3].json());
}

#[test]
fn work_keeps_a_replace_on_forge_failure_and_resends_it() {
    for calls in [
        vec![(READ, vec![refused(1, "HTTP 502")])],
        vec![
            (READ, vec![ok(queued(HEAD, "E1"))]),
            (DEQUEUE, vec![refused(1, "HTTP 502")]),
        ],
        vec![(HOLDS, vec![refused(1, "HTTP 502")])],
    ] {
        let w = world();
        let mut scene = Scene::queued();
        if calls[0].0 == HOLDS {
            scene.notes = vec![landing(HEAD, COMMIT, HEAD)];
        }
        let (out, api) = scene.run(&w, &replace_worker(&w), &calls);
        let unsent = w.checkout.join(".cm/unsent.json");
        assert!(!out.status.success() && unsent.exists(), "{:?}", text(&out));
        assert!(text(&out).1.contains("HTTP 502"));
        assert_eq!(w.count("clear"), 0);
        let saved: Value = serde_json::from_slice(&std::fs::read(&unsent).unwrap()).unwrap();
        assert_eq!(saved["report"]["body"]["result"], "replace");
        let (out, resent) = Scene::queued().run(
            &w,
            &[
                "work",
                "--resend",
                "--worktree",
                w.checkout.to_str().unwrap(),
            ],
            &[(READ, vec![ok(removed(HEAD, "M1", None, "shipper"))])],
        );
        assert!(out.status.success() && !unsent.exists(), "{:?}", text(&out));
        let result = |api: &StandIn| {
            api.writes()
                .into_iter()
                .find(|r| r.path.ends_with("/result"))
                .unwrap()
                .json()
        };
        assert_eq!(result(&api), result(&resent));
        assert_eq!(w.count("accepted"), 1);
    }
}

#[test]
fn work_returns_a_blocked_replace_with_the_landing_reason() {
    for (pull, reason) in [
        (merged(HEAD, COMMIT), COMMIT),
        (pr(HEAD), "clear-landing"),
        (
            set(pr(HEAD), "mergeQueueEntry", entry("other", "someone", HEAD)),
            "someone",
        ),
    ] {
        let w = world();
        let (out, api) = Scene::queued().run(&w, &replace_worker(&w), &[(READ, vec![ok(pull)])]);
        let release = api
            .writes()
            .into_iter()
            .find(|r| r.path.ends_with("/release"))
            .unwrap_or_else(|| panic!("{:?}", text(&out)));
        assert!(
            release.json()["reason"].as_str().unwrap().contains(reason),
            "{:?}",
            release.json()
        );
        assert!(!out.status.success() && text(&out).1.contains(reason));
        assert!(!w.checkout.join(".cm/unsent.json").exists());
        assert_eq!(w.count("clear") + w.count("accepted"), 0);
    }
}

#[test]
fn resend_stops_on_a_landed_replace() {
    let w = world();
    let unsent = saved_replace(&w);
    let (out, api) = Scene::queued().run(
        &w,
        &[
            "work",
            "--resend",
            "--worktree",
            w.dir.path().to_str().unwrap(),
        ],
        &[(READ, vec![ok(merged(HEAD, COMMIT))])],
    );
    assert!(
        !out.status.success() && text(&out).1.contains(COMMIT),
        "{:?}",
        text(&out)
    );
    let released = api
        .writes()
        .into_iter()
        .find(|r| r.path.ends_with("/release"))
        .unwrap();
    assert!(released.json()["reason"].as_str().unwrap().contains(COMMIT));
    assert!(!unsent.exists(), "{:?}", text(&out));
}

#[test]
fn working_gate_and_uncertain_enqueue_show_a_way_to_finish() {
    let w = world();
    let mut scene = Scene::queued();
    scene.work["detail"]["role"]
        .as_object_mut()
        .unwrap()
        .remove("ship_generation");
    let (out, _) = scene.run(&w, CANCEL, &live(ok(pr(HEAD))));
    let stderr = text(&out).1;
    assert!(
        !out.status.success()
            && stderr.contains(&format!("cm force --card {CARD} release --reason")),
        "{stderr}"
    );
    assert!(
        stderr.contains("retry") && stderr.contains("cancel"),
        "{stderr}"
    );
    assert_eq!(w.log("log"), ["refused"]);
    for notes in [vec![arming(HEAD, "none")], vec![]] {
        let mut scene = Scene::queued();
        scene.notes = notes;
        let (out, _) = scene.run(&w, CANCEL, &[(READ, vec![ok(pr(HEAD))])]);
        assert!(
            !out.status.success()
                && text(&out)
                    .1
                    .contains("cm card clear-landing --card card-1 --reason"),
            "{:?}",
            text(&out)
        );
    }
    assert_eq!(w.count("clear") + w.count("accepted"), 0);
}

#[test]
fn a_custom_gate_name_on_the_ship_lane_owns_its_entry() {
    let w = world();
    let mut scene = Scene::queued();
    scene.gate = "land";
    let (out, _) = scene.run(&w, CANCEL, &live(ok(pr(HEAD))));
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(w.count(DEQUEUE), 1);
}

#[test]
fn a_new_pull_does_not_hide_an_earlier_hand_merge() {
    let w = world();
    let mut scene = Scene::unmarked();
    let mut next = submit(2, REVERT, SECOND);
    next["event"]["revision"]["pull"] = json!("https://forge.example.invalid/o/r/pull/8");
    scene.work["history"].as_array_mut().unwrap().push(next);
    scene.work["detail"]["submissions"] = json!(2);
    let (out, api) = scene.run(
        &w,
        CANCEL,
        &[
            (READ, vec![ok(merged(HEAD, COMMIT))]),
            (&READ.replace("number=7", "number=8"), vec![ok(pr(REVERT))]),
        ],
    );
    assert!(
        !out.status.success() && text(&out).1.contains(COMMIT),
        "{:?}",
        text(&out)
    );
    assert!(api.writes().is_empty());
}

fn earlier_gate(api: &mut Api, prior: &[String]) {
    let mut work = view(WORK, "build", work_role(&[]), &[], 1);
    work["detail"]["submissions"] = json!(2);
    work["detail"]["role"]["landing"] = json!(true);
    work["history"] = json!([
        submit(1, HEAD, REVIEW),
        submit(2, api.claim["judges"]["head"].as_str().unwrap(), CARD)
    ]);
    let mut gate = view(CARD, "ship", ship_role(), &api.notes, 1);
    gate["detail"]["role"]["submission"] = json!(2);
    let mut review = view(REVIEW, "review", ship_role(), &[], 1);
    review["line"]["subject"] = json!(WORK);
    review["history"][0]["opened"] = json!(["prior"]);
    let mut old = view("prior", "ship", ship_role(), prior, 1);
    old["line"]["subject"] = json!(WORK);
    old["detail"]["role"]["gate"] = json!("land");
    api.histories = vec![
        (WORK.into(), work),
        (CARD.into(), gate),
        (REVIEW.into(), review),
        ("prior".into(), old),
    ];
}

const EARLIER_PULL: &str = "https://forge.example.invalid/o/r/pull/8";

fn failed_check_with_earlier_pull(w: &World, earlier: Value) -> Shipped {
    let read_earlier = READ.replace("number=7", "number=8");
    let earlier = set(earlier, "id", json!("PR_8"));
    ship_with(
        w,
        &[],
        &[
            (READ, vec![ok(pr(&w.r))]),
            (CHECKS, vec![status_failed("test")]),
            (&read_earlier, vec![ok(earlier)]),
        ],
        |api| {
            earlier_gate(api, &[arming(HEAD, "none"), armed(HEAD, "E1")]);
            let work = &mut api.histories[0].1;
            work["history"][0]["event"]["revision"]["pull"] = json!(EARLIER_PULL);
        },
    )
}

#[test]
fn failed_check_keeps_the_mark_when_an_earlier_pull_is_queued() {
    let w = world();
    let s = failed_check_with_earlier_pull(&w, queued(HEAD, "E1"));
    s.marks(&[]);
    s.asked(&format!("Check the earlier queue entry for {EARLIER_PULL}"));
}

#[test]
fn failed_check_returns_to_the_builder_after_an_earlier_pull_was_dropped() {
    let w = world();
    let s = failed_check_with_earlier_pull(&w, removed(HEAD, "M1", Some("merge_conflict"), QUEUE));
    s.marks(&["clear"]);
    s.fixed(&format!("test on {} failed", w.r));
}

#[test]
fn a_later_revert_does_not_clear_an_earlier_landing() {
    let (w, origin, before) = direct_world();
    let first = on_main(&w, &before, "first", "still here");
    sh(&origin, &["update-ref", "refs/heads/main", &first]);
    let prior = [landing(HEAD, &first, &before)];
    let s = direct(
        &w,
        &[],
        &[
            (READ, vec![ok(pr(&w.r))]),
            (RUNS, vec![listed(&[(5, "cm API", "completed", "failure")])]),
        ],
        |api| earlier_gate(api, &prior),
    );
    s.marks(&["set"]);
    s.asked(&first);
    let revert = main_of(&origin);
    let landed = sh(&origin, &["rev-parse", &format!("{revert}^")]);
    let notes = [
        landing(&w.r, &landed, &first),
        format!("reverting {landed} as {revert}: failed"),
    ];
    let resumed = direct(&w, &notes, &[(READ, vec![ok(pr(&w.r))])], |api| {
        earlier_gate(api, &prior)
    });
    resumed.marks(&[]);
    resumed.asked(&first);
}

#[test]
fn a_queue_drop_checks_earlier_landings_and_their_reverts() {
    for reverted in [false, true] {
        let w = world();
        let before = sh(&w.checkout, &["rev-parse", &format!("{}^", w.merge)]);
        let mut prior = vec![landing(HEAD, &before, HEAD)];
        if reverted {
            prior.push(format!("reverting {before} as {}: red", w.merge));
        }
        let s = ship_with(
            &w,
            &[arming(&w.r, "none"), armed(&w.r, "E1")],
            &[(
                READ,
                vec![ok(removed(&w.r, "M1", Some("merge_conflict"), QUEUE))],
            )],
            |api| earlier_gate(api, &prior),
        );
        if reverted {
            s.marks(&["clear"]);
            assert_eq!(s.verdict().0, "conflict");
        } else {
            s.marks(&[]);
            s.asked(&before);
        }
    }
}

#[test]
fn queue_after_a_reverted_direct_attempt_can_clear() {
    let w = world();
    let landed = sh(&w.checkout, &["rev-parse", &format!("{}^", w.merge)]);
    let notes = [
        landing(&w.r, &landed, HEAD),
        format!("reverting {landed} as {}: red", w.merge),
    ];
    let s = ship(
        &w,
        &notes,
        &[
            (READ, vec![ok(pr(&w.r))]),
            (CHECKS, vec![status_failed("test")]),
        ],
    );
    s.marks(&["clear"]);
    s.fixed("failed");
}

#[test]
fn cancel_refreshes_dependents_before_touching_the_queue() {
    for joins in [true, false] {
        let w = world();
        let mut scene = Scene::queued();
        scene.joins_after_refusal = Some(joins);
        let (out, _) = scene.run(
            &w,
            &[
                "force",
                "--card",
                "root",
                "cancel",
                "--dependents",
                "cancel",
                "--reason",
                "stop",
            ],
            &live(ok(pr(HEAD))),
        );
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(w.count(DEQUEUE), usize::from(joins));
        assert_eq!(w.count("clear"), usize::from(joins));
    }
}

#[test]
fn an_inconclusive_main_comparison_keeps_the_mark() {
    for answer in [refused(1, "HTTP 404"), json!({"out":"unexpected"})] {
        let w = world();
        let mut scene = Scene::queued();
        scene.notes = vec![landing(HEAD, COMMIT, HEAD)];
        let (out, _) = scene.run(
            &w,
            CANCEL,
            &[(HOLDS, vec![answer]), (READ, vec![ok(pr(HEAD))])],
        );
        assert!(
            !out.status.success() && text(&out).1.contains(COMMIT),
            "{:?}",
            text(&out)
        );
        assert_eq!(w.count("clear") + w.count("accepted"), 0);
    }
}

#[test]
fn force_release_after_enqueue_leaves_the_ship_mark() {
    let w = world();
    let tokens = w.path("tokens");
    for scope in ["run", "read", "admin"] {
        token(&tokens, "demo", scope, None);
    }
    token(&tokens, "demo", "work", Some("ship"));
    let api = std::cell::RefCell::new(Api::ship(&w.r, &[]));
    let released = Cell::new(false);
    let server = StandIn::start(move |req, _| {
        if req.path.ends_with("/force") {
            assert_eq!(req.json()["form"], "release");
            released.set(true);
            return (
                200,
                json!({"repeated":false,"receipt":{"kind":"released","card":CARD},"opened":[]})
                    .to_string(),
            );
        }
        if released.get() && req.path.contains("/claims/") {
            return (
                409,
                problem("not_holder", "the ship claim was force released"),
            );
        }
        api.borrow_mut().answer(req)
    });
    let mut replies = arms(&w, 0);
    let cm = env!("CARGO_BIN_EXE_cm");
    replies[3].1 = vec![after(
        format!("'{cm}' --epoch demo force --card {CARD} release --reason stop >/dev/null"),
        entered("E1"),
    )];
    w.gh(&calls(&replies));
    let out = run(
        &w,
        &server.url,
        &["--worktree", w.checkout.to_str().unwrap()],
    );
    assert!(
        !out.status.success() && text(&out).1.contains("force released"),
        "{:?}",
        text(&out)
    );
    let marks: Vec<_> = server
        .writes()
        .into_iter()
        .filter(|r| r.path.ends_with("/landing"))
        .map(|r| r.json()["form"].clone())
        .collect();
    assert_eq!(marks, [json!("set")]);
    assert_eq!(w.count(DEQUEUE), 0);
}
