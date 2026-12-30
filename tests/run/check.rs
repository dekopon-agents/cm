//! A check gate, which the ship script judges before any review: the required checks at the
//! submitted head, and nothing armed, posted or merged.

use super::*;

/// A pass whose claim is a check card's. The forge writes a check may make are re-runs alone.
fn check_card(w: &World, notes: &[String], calls: &[(&str, Vec<Value>)]) -> Shipped {
    let s = ship_with(w, notes, calls, |api| {
        api.claim["card_kind"] = json!("check")
    });
    let read = [REPORTED, RUN, JOBS, RERUN];
    let others: Vec<_> = (writes(w).into_iter())
        .filter(|call| !read.contains(&call.as_str()))
        .collect();
    assert!(others.is_empty(), "{others:?}");
    s
}

/// An accept that names no merge commit, which the API takes only from a ship gate.
fn accepted(s: &Shipped) {
    s.accepted("");
    assert_eq!(s.report.1.get("merge_commit"), None);
    assert_eq!(s.report.1["findings"], json!([]));
}

fn conflicting(pull: Value) -> Value {
    set(pull, "mergeable", json!("CONFLICTING"))
}

/// Several Actions jobs of run 123, each a required check: its name, state, bucket and job.
fn jobs(checks: &[(&str, &str, &str, u32)]) -> Value {
    let checks: Vec<Value> = (checks.iter())
        .map(|(name, state, bucket, job)| {
            json!({"name": name, "state": state, "bucket": bucket, "link": first_run(*job)})
        })
        .collect();
    ok(json!(checks))
}

/// Whatever way the head would ship: through a queue, on a base with none, directly, or not
/// at all for a grant that names another repository.
#[test]
fn a_green_head_is_accepted_and_nothing_is_enqueued() {
    for way in ["queue", "no queue", "direct", "wrong grant"] {
        let w = world();
        match way {
            "direct" => drop(grant_on(&w, &w.merge, GRANT)),
            "wrong grant" => drop(grant_on(&w, &w.merge, "repository = 'o/other'\n")),
            _ => {}
        }
        let pull = set(pr(&w.r), "isMergeQueueEnabled", json!(way == "queue"));
        let calls = [(READ, vec![ok(pull)]), (CHECKS, vec![passed()])];
        let s = check_card(&w, &[], &calls);
        accepted(&s);
        assert!(s.notes.is_empty(), "{way}: {:?}", s.notes);
        assert_eq!(w.log("log"), [READ, RULES, CHECKS, READ, RULES], "{way}");
        assert!(!s.requests.iter().any(|r| r.path.ends_with("/faults")));
    }
}

#[test]
fn an_app_waits_for_a_missing_check_then_judges_it() {
    for green in [true, false] {
        let w = world();
        let reported = if green {
            passed()
        } else {
            status_failed("test")
        };
        let calls = [
            (READ, vec![partial(app_pull(pr(&w.r)))]),
            (CHECKS, vec![ok(json!([])), reported]),
        ];
        let s = check_card(&w, &[], &calls);
        if green {
            accepted(&s);
        } else {
            s.fixed("the required check test");
        }
        assert_eq!(w.count(CHECKS), 2);
    }
}

/// Both checks fail, are re-run once together, and fail again: the fix names both.
#[test]
fn a_red_head_whose_rerun_is_red_is_a_fix_naming_the_checks() {
    let w = world();
    let red = |a, b| {
        jobs(&[
            ("lint", "FAILURE", "fail", a),
            ("build", "SUCCESS", "pass", 5),
            ("test", "FAILURE", "fail", b),
        ])
    };
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![red(9, 10), red(11, 12)]),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = check_card(&w, &[], &c);
    let why = format!("the required checks lint, test on {} failed", w.r);
    s.finding("fix", &why);
    assert_eq!(w.count(RERUN), 1);
    let told = [
        told("lint", "FAILURE", "job lint (failure)", 9),
        told("test", "FAILURE", "job test (failure)", 10),
    ];
    assert_eq!(
        s.notes,
        [
            retry(&w.r, "9 10", &told),
            format!("rerun for {} did not pass: {why}; {}", w.r, told.join("; ")),
        ]
    );
}

/// A failed status nothing can re-run is a fix at once, naming the failed job beside it too.
#[test]
fn a_failure_with_nothing_to_rerun_names_every_failing_check() {
    let w = world();
    let red = ok(json!([
        {"name": "status", "state": "FAILURE", "bucket": "fail", "link": ""},
        {"name": "test", "state": "FAILURE", "bucket": "fail", "link": first_run(9)},
    ]));
    let c = [(READ, vec![ok(pr(&w.r))]), (CHECKS, vec![red])];
    let s = check_card(&w, &[], &c);
    s.finding(
        "fix",
        &format!("the required checks status, test on {} failed", w.r),
    );
    assert_eq!(w.count(RERUN), 0);
}

#[test]
fn a_red_head_whose_rerun_is_green_is_accepted() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (
            CHECKS,
            vec![
                check("FAILURE", "fail", 9),
                check("IN_PROGRESS", "pending", 10),
                check("SUCCESS", "pass", 10),
            ],
        ),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = check_card(&w, &[], &c);
    accepted(&s);
    assert_eq!(w.count(RERUN), 1);
    let test = told("test", "FAILURE", "job test (failure)", 9);
    assert_eq!(
        s.notes,
        [
            retry(&w.r, "9", std::slice::from_ref(&test)),
            format!("rerun for {} passed; {test}", w.r),
        ]
    );
}

/// A pass killed after the re-run's note leaves the next claim no second one.
#[test]
fn a_restarted_check_makes_no_second_rerun() {
    let w = world();
    let test = told("test", "FAILURE", "job test (failure)", 9);
    let notes = [retry(&w.r, "9", &[test])];
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![check("FAILURE", "fail", 10)]),
    ];
    check_card(&w, &notes, &c).fixed("the required check test on");
    assert_eq!(w.count(RERUN), 0);
}

/// GitHub answers differently for a head with no required check and one with no check at all.
#[test]
fn checks_that_never_report_are_a_question() {
    for none in [
        "no required checks reported on the 'card' branch",
        "no checks reported on the 'card' branch",
    ] {
        let w = world();
        let c = [
            (READ, vec![ok(protected(&w.r))]),
            (CHECKS, vec![refused(1, none)]),
        ];
        let s = check_card(&w, &[], &c);
        s.asked("two hours ran out with missing required checks: CI result, build");
        #[cfg(debug_assertions)]
        assert_eq!(w.count(CHECKS), 120);
    }
}

#[test]
fn a_check_that_times_out_again_after_the_rerun_is_a_question() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (CHECKS, vec![timed_out(9), timed_out(10)]),
        (RERUN, vec![ok(json!({}))]),
        (RUN, vec![run_is("completed")]),
    ];
    check_card(&w, &[], &c).asked("timed out or was cancelled");
    assert_eq!(w.count(RERUN), 1);
}

#[test]
fn a_repository_with_no_required_checks_is_accepted_at_once() {
    let w = world();
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (
            CHECKS,
            vec![refused(1, "no checks reported on the 'card' branch")],
        ),
    ];
    accepted(&check_card(&w, &[], &c));
    assert_eq!(w.count(CHECKS), 1);
}

/// GitHub starts no run for a pull request that conflicts, so there is nothing to wait for.
#[test]
fn a_conflict_goes_to_merge_unless_the_checks_have_passed() {
    let why = "conflicts with the base";
    for checks in [
        refused(1, "no checks reported on the 'card' branch"),
        check("FAILURE", "fail", 9),
    ] {
        let w = world();
        let c = [
            (READ, vec![ok(conflicting(protected(&w.r)))]),
            (CHECKS, vec![checks]),
        ];
        check_card(&w, &[], &c).finding("conflict", why);
        assert_eq!(w.count(CHECKS), 1);
    }

    let w = world();
    let c = [
        (READ, vec![ok(conflicting(pr(&w.r)))]),
        (CHECKS, vec![passed()]),
    ];
    accepted(&check_card(&w, &[], &c));

    // The conflict shows only on the read after the two hours.
    let w = world();
    let mut reads = vec![ok(pr(&w.r)); 120];
    reads.push(ok(conflicting(pr(&w.r))));
    let c = [
        (READ, reads),
        (CHECKS, vec![check("IN_PROGRESS", "pending", 9)]),
    ];
    check_card(&w, &[], &c).finding("conflict", why);
}

#[test]
fn a_conflict_found_while_reading_a_rerun_goes_to_merge_unless_it_passed() {
    for (result, passed) in [
        (check("SUCCESS", "pass", 10), true),
        (check("FAILURE", "fail", 10), false),
    ] {
        let w = world();
        let test = told("test", "FAILURE", "job test (failure)", 9);
        let notes = [retry(&w.r, "9", &[test])];
        let unknown = set(pr(&w.r), "mergeable", json!("UNKNOWN"));
        let c = [
            (READ, vec![ok(unknown), ok(conflicting(pr(&w.r)))]),
            (CHECKS, vec![result]),
        ];
        let s = check_card(&w, &notes, &c);
        if passed {
            accepted(&s);
        } else {
            s.finding("conflict", "conflicts with the base");
            assert!(s.notes.is_empty());
        }
        assert_eq!(w.count(READ), 2);
        assert_eq!(w.count(RERUN), 0);
    }
}

#[test]
fn a_pull_request_that_moved_closed_or_merged_is_not_judged_by_its_checks() {
    let w = world();
    let moved = [(READ, vec![ok(pr(&w.merge))])];
    check_card(&w, &[], &moved).finding("fix", "the branch changed after it was submitted");

    let w = world();
    let closed = [(READ, vec![ok(set(pr(&w.r), "state", json!("CLOSED")))])];
    check_card(&w, &[], &closed).fixed("closed without a merge");

    let w = world();
    let merged = [(READ, vec![ok(merged(&w.r, &w.merge))])];
    check_card(&w, &[], &merged).asked("merged before its required checks were judged");
    assert_eq!(w.log("log"), [READ]);

    // It moves while the checks are read: the green ones are another head's.
    let w = world();
    let meanwhile = [
        (READ, vec![ok(pr(&w.r)), ok(pr(&w.merge))]),
        (CHECKS, vec![passed()]),
    ];
    check_card(&w, &[], &meanwhile).fixed("the branch changed after it was submitted");
}

/// Every check the head reported, required or not.
const REPORTED: &str = "pr checks 7 -R o/r --json name,state,bucket,link";

/// GitHub's refusal of the rules read in a private repository on its free plan.
fn no_rules() -> Value {
    let said = "gh: Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 403)";
    refused(1, said)
}

#[test]
fn a_repository_that_cannot_have_rules_is_judged_by_the_checks_it_reported() {
    let none = refused(1, "no checks reported on the 'card' branch");
    for reported in [passed(), none] {
        let w = world();
        let c = [
            (READ, vec![ok(pr(&w.r))]),
            (RULES, vec![no_rules()]),
            (REPORTED, vec![reported]),
        ];
        let s = check_card(&w, &[], &c);
        accepted(&s);
        assert!(s.notes.is_empty(), "{:?}", s.notes);
        assert_eq!(w.log("log"), [READ, RULES, REPORTED, READ, RULES]);
    }
}

/// A pending check is waited for, and a red one gets its one re-run before the fix names it.
#[test]
fn a_red_check_where_there_can_be_no_rules_is_a_fix_naming_it() {
    let w = world();
    let red = |state, bucket, job| {
        jobs(&[
            ("index", "SUCCESS", "pass", 5),
            ("checks", state, bucket, job),
        ])
    };
    let c = [
        (READ, vec![ok(pr(&w.r))]),
        (RULES, vec![no_rules()]),
        (
            REPORTED,
            vec![
                red("IN_PROGRESS", "pending", 9),
                red("FAILURE", "fail", 9),
                red("FAILURE", "fail", 10),
            ],
        ),
        (RUN, vec![run_is("completed")]),
        (RERUN, vec![ok(json!({}))]),
    ];
    let s = check_card(&w, &[], &c);
    s.finding("fix", &format!("the check checks on {} failed", w.r));
    assert_eq!(w.count(RERUN), 1);
}

/// Any other refusal says nothing of the rules, so it is tried again and then asked about.
#[test]
fn another_refusal_of_the_rules_read_is_a_question() {
    for said in [
        "gh: Resource not accessible by personal access token (HTTP 403)",
        "gh: Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 500)",
    ] {
        let w = world();
        let c = [(READ, vec![ok(pr(&w.r))]), (RULES, vec![refused(1, said)])];
        check_card(&w, &[], &c).asked(said);
        assert_eq!(w.count(CHECKS) + w.count(REPORTED), 0);
    }
}
