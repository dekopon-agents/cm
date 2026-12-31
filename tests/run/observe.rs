//! Replay the same full observations with and without conditional REST reads.
//! The stand-in counts each gh pr checks as a GraphQL operation in both runs.
use super::*;

const FIRST: &str = "api repos/o/r/rules/branches/main --include --paginate";
const AGAIN: &str =
    "api repos/o/r/rules/branches/main --include --paginate -H If-None-Match: W/\"rules\"";
const PULL: &str = "api repositories/42/pulls/7 --include";

fn runs(w: &World) -> String {
    format!(
        "api repositories/42/commits/{}/check-runs?per_page=100 --include",
        w.r
    )
}

fn identified(mut pull: Value) -> Value {
    pull["data"]["repository"]["databaseId"] = json!(42);
    ok(pull)
}

fn page(tag: &str, body: Value) -> Value {
    json!({"out": format!("HTTP/2.0 200 OK\nEtag: W/\"{tag}\"\r\n\r\n{body}")})
}

fn same(tag: &str) -> Value {
    json!({"code":1,"err":"gh: HTTP 304","out":format!("HTTP/2.0 304 Not Modified\nETAG: \"{tag}\"\r\n\r\n")})
}

fn green() -> Value {
    page(
        "green",
        json!({"total_count":1,"check_runs":[{"name":"test","status":"completed","conclusion":"success"}]}),
    )
}

fn running(tag: &str) -> Value {
    page(
        tag,
        json!({"total_count":2,"check_runs":[{"name":"test","status":"in_progress"},{"status":"completed","name":tag}]}),
    )
}

fn clock(s: &Shipped) -> Vec<u32> {
    s.said()
        .1
        .lines()
        .filter_map(|line| line.strip_prefix("ship test clock "))
        .map(|seconds| seconds.parse().unwrap())
        .collect()
}

fn counts(w: &World) -> (usize, usize, usize) {
    let calls = w.log("log");
    let graphql = calls
        .iter()
        .filter(|call| call.starts_with("api graphql") || *call == CHECKS)
        .count();
    let charged = calls.len() - graphql - w.log("unchanged").len();
    (charged, graphql, calls.len())
}

fn check_gate(w: &World, script: &[(String, Vec<Value>)]) -> Shipped {
    let s = ship_with(w, &[], &calls(script), |api| {
        api.claim["card_kind"] = json!("check")
    });
    assert!(
        w.log("log")
            .iter()
            .all(|c| [READ, RULES, CHECKS, RUN, RERUN].contains(&c.as_str())
                || c.starts_with("api repos/o/r/rules/")
                || c.starts_with(&runs(w)))
    );
    s
}

fn pending(n: usize) -> Vec<Value> {
    let mut checks = vec![check("IN_PROGRESS", "pending", 9); n];
    checks.push(passed());
    checks
}

fn script(w: &World, n: usize) -> Vec<(String, Vec<Value>)> {
    vec![
        (READ.into(), vec![identified(pr(&w.r))]),
        (CHECKS.into(), pending(n)),
        (FIRST.into(), vec![page("rules", json!([]))]),
        (AGAIN.into(), vec![same("rules")]),
    ]
}

#[test]
fn weak_rules_validator_matches_a_strong_304_without_waiting() {
    let w = world();
    let s = check_gate(&w, &script(&w, 0));
    s.accepted("");
    assert!(clock(&s).is_empty(), "{:?}", s.said());
    assert_eq!(w.log("log"), [READ, FIRST, CHECKS, READ, AGAIN]);
}

#[test]
fn exhausted_final_rules_restart_the_proof_before_judging_or_writing() {
    for case in ["check", "ship", "rerun", "unchanged"] {
        let w = world();
        let mut c = script(&w, 0);
        c[0].1 = vec![
            identified(pr(&w.r)),
            identified(pr(&w.r)),
            identified(pr(&w.other)),
        ];
        if case == "rerun" {
            c[1].1 = vec![check("FAILURE", "fail", 9)];
            c.extend([
                (RUN.into(), vec![run_is("completed")]),
                (RERUN.into(), vec![ok(json!({}))]),
            ]);
        }
        let mut exhausted = if case == "unchanged" {
            same("rules")
        } else {
            page("new", json!([]))
        };
        exhausted["out"] = json!(exhausted["out"].as_str().unwrap().replace(
            "\r\n\r\n",
            "\r\nX-RateLimit-Remaining: 0\r\nRetry-After: 120\r\n\r\n",
        ));
        c[3].1 = vec![exhausted];
        let s = if case == "ship" {
            c.extend([
                (status(&w.r), vec![ok(json!({}))]),
                (enqueue(&w.r), vec![entered("E1")]),
            ]);
            let s = ship(&w, &[], &calls(&c));
            s.fixed("the branch changed after review");
            s
        } else {
            let s = check_gate(&w, &c);
            s.fixed("the branch changed after it was submitted");
            s
        };
        assert_eq!(clock(&s), [60, 120]);
        assert_eq!(w.log("log"), [READ, FIRST, CHECKS, READ, AGAIN, READ]);
    }
}

#[test]
fn check_observations_spend_only_saved_rules_reads() {
    // Seconds to green, charged REST / GraphQL / total with the minute loop and with hints.
    for (case, green_at, base, expected) in [
        ("green", 488, (11, 21, 32), (3, 21, 39)),
        ("short", 95, (4, 7, 11), (1, 7, 11)),
        ("deadline", 7200, (120, 241, 361), (2, 241, 370)),
        ("churn", 689, (14, 27, 41), (10, 27, 50)),
        ("no validator", 488, (11, 21, 32), (11, 21, 32)),
    ] {
        for hints in [false, true] {
            let w = world();
            let n = usize::div_ceil(green_at, 60);
            let mut c = script(&w, n);
            if !hints {
                c[0].1 = vec![ok(pr(&w.r))];
                c.truncate(2);
                // The old reader makes one charged REST call per rules read.
                c.push((RULES.into(), vec![ok(json!([[]]))]));
            } else if case == "no validator" {
                c[2].1 = vec![json!({"out":"HTTP/2.0 200 OK\n\r\n[]"})];
            } else if case == "churn" {
                let mut call = runs(&w);
                for i in 0..9 {
                    let tag = format!("unrelated-{i}");
                    c.push((call, vec![running(&tag)]));
                    call = format!("{} -H If-None-Match: W/\"{tag}\"", runs(&w));
                }
            } else {
                c.push((runs(&w), vec![running("pending")]));
                let mut probes = vec![same("pending"); 5];
                if case == "green" {
                    probes.push(green());
                }
                c.push((
                    format!("{} -H If-None-Match: W/\"pending\"", runs(&w)),
                    probes,
                ));
            }
            let s = check_gate(&w, &c);
            if case == "deadline" {
                s.asked("two hours ran out");
                assert_eq!(w.log("log").last().unwrap(), READ);
            } else {
                s.accepted("");
                assert_eq!(s.report.1.get("merge_commit"), None);
                assert_eq!(w.count(CHECKS), n + 1);
            }
            assert_eq!(counts(&w), if hints { expected } else { base }, "{case}");
            assert_eq!(w.count(RERUN), 0);
            if hints {
                let times = clock(&s);
                if case == "green" {
                    assert_eq!(
                        times,
                        [
                            60, 120, 180, 240, 300, 360, 375, 390, 405, 420, 435, 450, 465, 480,
                            495
                        ]
                    );
                    assert!(times.last().copied().unwrap() >= green_at as u32);
                    assert!(w.log("log").ends_with(&[
                        READ.into(),
                        AGAIN.into(),
                        CHECKS.into(),
                        READ.into(),
                        AGAIN.into()
                    ]));
                } else {
                    assert_eq!(times.last().copied(), Some((n * 60) as u32));
                }
            }
        }
    }
}

fn queue_script(w: &World, last: Value) -> Vec<(String, Vec<Value>)> {
    let mut c = arms(w, 3);
    c[0].1 = vec![identified(pr(&w.r)); 2];
    c[0].1.extend(vec![identified(queued(&w.r, "E1")); 3]);
    c[0].1.push(identified(last));
    c.extend([
        (FIRST.into(), vec![page("rules", json!([]))]),
        (AGAIN.into(), vec![same("rules")]),
        (PULL.into(), vec![page("merge", json!({"merged":true}))]),
    ]);
    c
}

#[test]
fn a_merge_at_205_seconds_gets_the_same_tree_proof_at_210() {
    let base = world();
    ship(&base, &[], &calls(&arms(&base, 3))).accepted(&base.merge);
    assert_eq!(counts(&base), (3, 8, 11));
    // Two charged rules pages leave no room for even one pull hint.
    let changed = world();
    let mut script = queue_script(&changed, merged(&changed.r, &changed.merge));
    script[5].1 = vec![page("changed", json!([]))];
    let s = ship(&changed, &[], &calls(&script));
    s.accepted(&changed.merge);
    assert_eq!(clock(&s), [60, 120, 180, 240]);
    assert_eq!(changed.count(PULL), 0);
    assert_eq!(counts(&changed), (3, 8, 11));
    for case in ["merged", "wrong tree", "removed", "still queued"] {
        let w = world();
        let last = match case {
            "wrong tree" => merged(&w.r, &w.other),
            "removed" => removed(&w.r, "M1", Some("merge_conflict"), QUEUE),
            "still queued" => queued(&w.r, "E1"),
            _ => merged(&w.r, &w.merge),
        };
        let mut c = queue_script(&w, last);
        if case == "still queued" {
            c[0].1.push(identified(merged(&w.r, &w.merge)));
        }
        let s = ship(&w, &[], &calls(&c));
        match case {
            "wrong tree" => s.asked("its tree is not the reviewed head"),
            "removed" => s.finding("conflict", "conflicts with the base"),
            _ => s.accepted(&w.merge),
        }
        let log = w.log("log");
        assert_eq!(&log[7..12], [READ, READ, READ, PULL, READ]);
        assert_eq!(w.count(&enqueue(&w.r)), 1);
        assert_eq!(w.count(&status(&w.r)), 1);
        assert_eq!(w.count(RERUN), 0);
        if case == "still queued" {
            // At 270 only the cancellation marker is read.
            assert_eq!(clock(&s), [60, 120, 180, 210, 270, 300]);
            assert_eq!(counts(&w), (3, 9, 13));
        } else {
            assert_eq!(clock(&s), [60, 120, 180, 210]);
            assert_eq!(counts(&w), (3, 8, 12));
        }
    }
}

#[test]
fn check_hints_need_the_pending_names_and_ignore_unrelated_runs() {
    for case in ["status", "missing", "unrelated"] {
        let w = world();
        let mut c = script(&w, 7);
        let hint = if case == "unrelated" {
            page(
                "green",
                json!({"total_count":2,"check_runs":[
                    {"name":"test","status":"completed"},
                    {"name":"optional","status":"in_progress"}
                ]}),
            )
        } else {
            if case == "status" {
                c[1].1[..7].fill(named_check("audit", "PENDING", "pending", 9));
            } else {
                let pull = set(
                    pr(&w.r),
                    "baseRef",
                    json!({
                        "refUpdateRule":{"requiredStatusCheckContexts":["audit"]}
                    }),
                );
                c[0].1 = vec![identified(pull)];
                c[1].1[..7].fill(passed());
            }
            c[1].1[7] = named_check("audit", "SUCCESS", "pass", 9);
            green()
        };
        c.push((runs(&w), vec![hint]));
        c.push((
            format!("{} -H If-None-Match: W/\"green\"", runs(&w)),
            vec![same("green")],
        ));
        let s = check_gate(&w, &c);
        s.accepted("");
        let times = clock(&s);
        if case == "unrelated" {
            assert_eq!(&times[6..], [375]);
        } else {
            assert_eq!(&times[6..], [375, 390, 405, 420]);
        }
        assert_eq!(w.count(CHECKS), 8);
        assert_eq!(counts(&w).1, 17);
    }
}

#[test]
fn a_stale_green_hint_never_judges_a_different_head_or_check_list() {
    for case in ["moved", "protection", "rules", "rerun", "pending"] {
        let w = world();
        let mut c = script(&w, 7);
        c.push((runs(&w), vec![green()]));
        c.push((
            format!("{} -H If-None-Match: W/\"green\"", runs(&w)),
            vec![same("green")],
        ));
        let mut open = pr(&w.r);
        c[0].1 = vec![identified(open.clone()); 8];
        match case {
            "moved" => c[0].1.push(identified(pr(&w.other))),
            "protection" | "rules" => {
                if case == "protection" {
                    open = set(
                        open,
                        "baseRef",
                        json!({"refUpdateRule":{"requiredStatusCheckContexts":["audit"]}}),
                    );
                } else {
                    c[3].1 = vec![same("rules"); 7];
                    c[3].1.push(page(
                        "new",
                        json!([{"type":"required_status_checks","parameters":{
                        "required_status_checks":[{"context":"audit"}]}}]),
                    ));
                    c.push((AGAIN.replace("rules\"", "new\""), vec![same("new")]));
                }
                c[0].1.extend(vec![identified(open); 2]);
                c[0].1.push(identified(pr(&w.other)));
            }
            "rerun" => {
                c[1].1[7] = check("FAILURE", "fail", 9);
                c[1].1.push(check("FAILURE", "fail", 10));
                c.extend([
                    (RUN.into(), vec![run_is("completed")]),
                    (RERUN.into(), vec![ok(json!({}))]),
                ]);
            }
            _ => {
                c[1].1 = pending(8);
                c[0].1.push(identified(pr(&w.other)));
            }
        }
        let s = check_gate(&w, &c);
        if case == "rerun" {
            s.fixed("the required check test on");
            assert_eq!(w.count(RERUN), 1);
        } else {
            s.fixed("the branch changed after it was submitted");
            assert_eq!(w.count(RERUN), 0);
        }
        assert_eq!(clock(&s)[6], 375);
        if matches!(case, "protection" | "rules") {
            assert_eq!(w.count(CHECKS), 9);
            assert_eq!(&clock(&s)[7..9], [435, 480]);
        }
        if case == "pending" {
            assert_eq!(w.count(CHECKS), 8);
            assert_eq!(&clock(&s)[7..], [435, 450, 465, 480]);
        }
    }
}

#[test]
fn failed_or_partial_hints_stop_without_spending_another_read() {
    for (reply, cause, next) in [
        (refused(1, "gh: refused (HTTP 401)"), "HTTP 401", 0),
        (refused(4, "sign in"), "sign in", 0),
        (refused(1, "gh: disconnected"), "disconnected", 420),
        (
            json!({"out":"HTTP/2.0 429 Too Many Requests\nRetry-After: 90\r\n\r\n","code":1,"err":"gh: rest quota (HTTP 429)"}),
            "rate limit",
            465,
        ),
        (
            json!({"out":"HTTP/2.0 403 Forbidden\n\r\nsecondary rate limit","code":1,"err":"gh: HTTP 403"}),
            "rate limit",
            435,
        ),
        (
            json!({"out":"HTTP/2.0 302 Found\nLocation: /other\r\n\r\n"}),
            "HTTP 302",
            420,
        ),
        (
            page(
                "partial",
                json!({"total_count":2,"check_runs":[{"name":"test","status":"completed"}]}),
            ),
            "incomplete check runs",
            420,
        ),
        (
            json!({"out":"HTTP/2.0 200 OK\n\r\n{}"}),
            "no validator",
            420,
        ),
        (same("never seen"), "HTTP 304", 420),
    ] {
        let w = world();
        let mut c = script(&w, 8);
        c.push((runs(&w), vec![reply]));
        let s = check_gate(&w, &c);
        assert_eq!(w.count(&runs(&w)), 1);
        if next == 0 {
            s.released(cause);
            assert_eq!(w.log("log").last(), Some(&runs(&w)));
        } else {
            s.accepted("");
            assert!(s.said().1.contains(cause), "{:?}", s.said());
            if next == 465 {
                assert!(s.said().1.contains("rest quota"));
                assert_eq!(&clock(&s)[6..], [375, 435, 465, 525]);
            } else {
                assert_eq!(&clock(&s)[6..], [375, next, next + 60]);
            }
        }
    }
}

#[test]
fn throttles_remain_visible_after_validator_fallback() {
    let w = world();
    let mut c = script(&w, 1);
    let plain = json!({"out":"HTTP/2.0 200 OK\n\r\n[]"});
    c[2].1 = vec![
        plain.clone(),
        json!({"code":1,"err":"gh: rest quota (HTTP 429)","out":"HTTP/2.0 429 Rate limit\nRetry-After: 120\r\n\r\n"}),
        plain,
    ];
    let s = check_gate(&w, &c);
    s.accepted("");
    assert_eq!(clock(&s), [60, 120, 180]);
    assert!(s.said().1.contains("rate limit"));
    assert_eq!(s.said().1.matches("rest quota").count(), 1);
}

#[test]
fn a_rules_validator_only_covers_its_own_complete_page() {
    let extra = json!([{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"audit"}]}}]);
    for case in [
        "viewer",
        "branch",
        "304",
        "wrong tag",
        "partial",
        "two pages",
        "retry",
    ] {
        let w = world();
        let mut c = script(&w, 1);
        let mut later = pr(&w.r);
        let mut path = FIRST.to_owned();
        let mut first = page("rules", json!([]));
        match case {
            "viewer" => later["data"]["viewer"]["login"] = json!("another"),
            "branch" => {
                later = set(later, "baseRefName", json!("next/test"));
                path = FIRST.replace("main", "next%2Ftest");
            }
            "304" => first = same("rules"),
            "wrong tag" => c[3].1 = vec![same("wrong")],
            "partial" | "two pages" => {
                first["out"] = json!(
                    "HTTP/2.0 200 OK\nLink: </next>; rel=\"next\"\r\nEtag: W/\"rules\"\r\n\r\n[]"
                );
                if case == "two pages" {
                    first["out"] = json!(format!(
                        "{}\nHTTP/2.0 200 OK\n\r\n{}",
                        first["out"].as_str().unwrap(),
                        extra
                    ));
                    c[1].1 = vec![passed()];
                }
            }
            _ => {
                first = json!({"code":1,"err":"gh: rest quota (HTTP 429)","out":"HTTP/2.0 429 Rate limit\nRetry-After: 120\r\n\r\n"})
            }
        }
        c[0].1 = vec![identified(pr(&w.r)), identified(later)];
        c[2].1 = vec![first];
        if case != "branch" {
            c[2].1.push(refused(4, "stopped"));
        } else {
            c.push((path.clone(), vec![refused(4, "stopped")]));
        }
        let s = check_gate(&w, &c);
        s.released("stopped");
        assert_eq!(w.log("log").last(), Some(&path));
        assert_eq!(
            w.count(CHECKS),
            usize::from(matches!(
                case,
                "viewer" | "branch" | "two pages" | "wrong tag"
            ))
        );
        if case == "retry" {
            assert_eq!(clock(&s), [60, 120]);
        }
        if matches!(case, "two pages" | "wrong tag") {
            assert_eq!(clock(&s), [60]);
        }
    }
}
