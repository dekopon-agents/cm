use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use cm::commands::{self, Declaration};
use cm::host::System;
use cm::state::{Evidence, Lane, Phase};
use cm::store;
use serde_json::{Value, json};

#[path = "support/campaign.rs"]
mod fixture;

const STEP: &str = "01-a/unit/build";
const PR: &str = "https://github.com/o/r/pull/7";
const CARD: &str = "01-a/unit/build/evidence/reviews/card-o~r-7.md";
const LEDGER: &str = ".cm/verdicts.json";

fn campaign(pr: Option<&str>) -> fixture::Campaign {
    let campaign = fixture::campaign(&System);
    let root = &campaign.root;
    let declaration = Declaration {
        lane: Some(Lane::Pi),
        ..Default::default()
    };
    assert!(
        commands::declare(&System, &root.join(STEP), &declaration)
            .unwrap()
            .ok()
    );
    campaign.kickoff(STEP, "Build the change.\n");
    let dir = root.join("01-a/unit");
    let mut unit = store::load_unit(&dir).unwrap();
    unit.steps.get_mut("build").unwrap().track.apply(
        Phase::PrOpen,
        "2026-11-29T00:00Z",
        &Evidence {
            pr: pr.map(str::to_owned),
            sha: Some("abcdef0".into()),
            ..Default::default()
        },
    );
    commands::write_unit(&dir, &unit).unwrap();
    fixture::git(root, &["add", "."]);
    fixture::git(root, &["commit", "-qm", "seed campaign"]);
    campaign
}

fn cli(root: &Path, args: &[&str]) -> (Output, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(root)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
    (output, value)
}

fn record(root: &Path, name: &str, head: &str, body: &str, reviewer: &str) -> (Output, Value) {
    let report = format!("{name}.md");
    fs::write(
        root.join(&report),
        format!("```cm-review\nhead: {head}\n{body}```\n"),
    )
    .unwrap();
    cli(
        root,
        &["review", "record", STEP, &report, "--reviewer", reviewer],
    )
}

fn set_pr(root: &Path, pr: &str) {
    let dir = root.join("01-a/unit");
    let mut unit = store::load_unit(&dir).unwrap();
    unit.steps.get_mut("build").unwrap().track.evidence.pr = Some(pr.into());
    commands::write_unit(&dir, &unit).unwrap();
}

fn card_of(pr: &str) -> String {
    format!("{STEP}/evidence/reviews/{pr}")
}

fn ok(result: (Output, Value)) -> Value {
    assert!(result.0.status.success(), "{}", result.1);
    result.1
}

fn read(root: &Path, path: &str) -> String {
    fs::read_to_string(root.join(path)).unwrap()
}

fn rules(result: &(Output, Value)) -> Vec<&str> {
    assert!(!result.0.status.success(), "{}", result.1);
    result.1["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|violation| violation["rule"].as_str().unwrap())
        .collect()
}

#[test]
fn migration_keeps_each_logged_status_and_indexes_the_card() {
    let campaign = campaign(Some(PR));
    let root = &campaign.root;
    store::write_json(
        &root.join(LEDGER),
        &json!({
            "reviews": [{
                "number": 1, "at": "2026-11-29T00:00Z", "step": STEP, "pr": PR,
                "reviewer": "astra", "head": "abcdef0", "verdict": "fix-required",
                "report": "missing-report.md",
                "findings": [
                    {"id": "F1", "type": "contract", "origin": "introduced",
                     "at": "src/lib.rs:20", "summary": "first defect", "blocking": true},
                    {"id": "F2", "type": "guideline", "origin": "introduced",
                     "at": "src/lib.rs:30", "summary": "unclosed follow-up", "blocking": false},
                    {"id": "F3", "type": "taste", "origin": "inherited",
                     "at": "src/lib.rs:40", "summary": "closed follow-up", "blocking": false,
                     "closed": {"at": "2026-11-29T00:01Z", "by": "abcdef0"}}
                ]
            }]
        }),
    )
    .unwrap();

    let migrated = ok(record(root, "migrate", "abcdef0", "", "sol"));
    assert_eq!(migrated["card"], CARD);
    let first = read(root, CARD);
    assert!(first.contains("R1.F1 | contract | src/lib.rs:20 | open"));
    assert!(first.contains("R1.F2 | guideline | src/lib.rs:30 | follow-up"));
    assert!(first.contains("R1.F3 | taste | src/lib.rs:40 | fixed at abcdef0"));
    assert_eq!(
        ok(cli(root, &["brief", STEP]))["review_cards"],
        json!([CARD])
    );

    let ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
    assert_eq!(
        ledger["cards"],
        json!([{"step": STEP, "pr": PR, "card": CARD, "rounds": 2, "head": "abcdef0",
                "sha256": ledger["cards"][0]["sha256"]}])
    );
}

fn refused_for(result: &(Output, Value), expected: &[(&str, &str)], name: &str) {
    assert!(!result.0.status.success(), "{name}: {}", result.1);
    let violations = result.1["violations"].as_array().unwrap();
    assert_eq!(violations.len(), expected.len(), "{name}: {}", result.1);
    for (violation, (rule, id)) in violations.iter().zip(expected) {
        assert_eq!(violation["rule"], *rule, "{name}");
        assert!(
            violation["message"].as_str().unwrap().contains(id),
            "{name}: {violation}"
        );
    }
}

#[test]
fn a_report_owes_the_baseline_and_open_ids_raised_at_earlier_heads() {
    const PRIOR: &str = "R1.F1";
    const SAME: &str = "R2.F1";
    let raise = "F1 | contract | introduced | src/lib.rs:1 | prior-head defect\n";
    let answer = |id: &str, at: &str, status: Option<&str>| {
        status
            .map(|status| format!("answer: {id} | {at} | {status}\n"))
            .unwrap_or_default()
    };
    let open = |status: Option<&str>| status == Some("open");
    let statuses = [None, Some("open"), Some("fixed at abcdef1")];

    let (unanswered, answered) = statuses.split_at(1);
    let mut cases = Vec::new();
    for second in [false, true] {
        for &earlier in if second { answered } else { unanswered } {
            for marker in [false, true] {
                let answers = if marker { &statuses[..] } else { unanswered };
                for &prior in answers {
                    for &same in answers {
                        cases.push((second, earlier, marker, prior, same));
                    }
                }
            }
        }
    }
    for (second, earlier, marker, prior, same) in cases {
        let name = format!(
            "second {second}, earlier {earlier:?}, marker {marker}, prior {prior:?}, same {same:?}"
        );
        let campaign = campaign(Some(PR));
        let root = &campaign.root;
        ok(record(root, "raise", "abcdef0", raise, "astra"));
        if second {
            let body = format!(
                "confirm:\n{}F1 | contract | introduced | src/main.rs:1 | same-head defect\n",
                answer(PRIOR, "src/lib.rs:5", earlier)
            );
            ok(record(root, "earlier", "abcdef1", &body, "claude"));
        }
        let card = read(root, CARD);
        let ledger = read(root, LEDGER);
        let body = format!(
            "{}{}{}",
            if marker { "confirm:\n" } else { "" },
            answer(PRIOR, "src/lib.rs:2", prior),
            answer(SAME, "src/main.rs:2", same)
        );
        let result = record(root, "report", "abcdef100", &body, "sol");

        let mut refusals = Vec::new();
        if prior.is_none() {
            refusals.push(("card-open-unanswered", PRIOR));
        }
        if same.is_some() && !second {
            refusals.push(("card-answer-unknown", SAME));
        }
        if !refusals.is_empty() {
            refused_for(&result, &refusals, &name);
            assert_eq!(read(root, CARD), card, "{name}");
            assert_eq!(read(root, LEDGER), ledger, "{name}");
            continue;
        }
        let verdict = if open(prior) || open(same) {
            "FIX REQUIRED"
        } else {
            "ACCEPT"
        };
        assert_eq!(ok(result)["verdict"], verdict, "{name}");
        let next = read(root, CARD);
        let added = next.strip_prefix(&card).unwrap();
        assert_eq!(added.matches("## R").count(), 1, "{name}");
        for (id, at, status) in [
            (PRIOR, "src/lib.rs:2", prior),
            (SAME, "src/main.rs:2", same),
            (
                SAME,
                "src/main.rs:1",
                (second && same.is_none()).then_some("open"),
            ),
        ] {
            if let Some(status) = status {
                let line = format!("- {id} | contract | {at} | {status}\n");
                assert!(added.contains(&line), "{name}: {added}");
            }
        }

        let owed: Vec<_> = [(PRIOR, open(earlier) || open(prior)), (SAME, second)]
            .into_iter()
            .filter(|(_, owed)| *owed)
            .map(|(id, _)| ("card-open-unanswered", id))
            .collect();
        let later = record(root, "later", "abcdef2", "confirm:\n", "sol");
        if owed.is_empty() {
            assert_eq!(ok(later)["verdict"], "ACCEPT", "{name}");
        } else {
            refused_for(&later, &owed, &name);
            let closed: String = owed
                .iter()
                .map(|(_, id)| answer(id, "src/lib.rs:9", Some("fixed at abcdef2")))
                .collect();
            let closing = record(
                root,
                "closing",
                "abcdef2",
                &format!("confirm:\n{closed}"),
                "sol",
            );
            assert_eq!(ok(closing)["verdict"], "ACCEPT", "{name}");
        }
        let after = record(root, "after", "abcdef3", "", "sol");
        assert_eq!(ok(after)["verdict"], "ACCEPT", "{name}");
    }

    let campaign = campaign(Some(PR));
    let root = &campaign.root;
    ok(record(root, "raise", "abcdef0", raise, "astra"));
    let later_head = format!(
        "confirm:\n{}F1 | contract | introduced | src/main.rs:1 | later-head defect\n",
        answer(PRIOR, "src/lib.rs:2", Some("open"))
    );
    ok(record(root, "later", "abcdef1", &later_head, "sol"));
    let earlier_head = format!(
        "confirm:\n{}",
        answer(PRIOR, "src/lib.rs:3", Some("fixed at abcdef0"))
    );
    assert_eq!(
        ok(record(root, "earlier", "abcdef0", &earlier_head, "sol"))["verdict"],
        "ACCEPT"
    );
    refused_for(
        &record(root, "next", "abcdef2", "confirm:\n", "sol"),
        &[
            ("card-open-unanswered", PRIOR),
            ("card-open-unanswered", SAME),
        ],
        "an earlier head neither owes a later head's id nor closes an id open there",
    );
}

#[test]
fn lint_refuses_an_indexed_card_with_changed_history_or_an_unrecorded_tail() {
    let campaign = campaign(Some(PR));
    let root = &campaign.root;
    ok(record(root, "first", "abcdef0", "", "astra"));
    let card = read(root, CARD);
    ok(cli(root, &["lint"]));

    for (changed, remedy) in [
        (
            card.replacen("abcdef0", "abcdef1", 1),
            "restore the recorded review card from campaign history",
        ),
        (
            format!("{card}## R2 @abcdef1\nCapped round: no\nStep report SHA-256: -\n\n"),
            "remove the unrecorded tail and submit the report through cm review record",
        ),
    ] {
        fs::write(root.join(CARD), changed).unwrap();
        let lint = cli(root, &["lint"]);
        assert_eq!(rules(&lint), ["review-card-unreadable"]);
        assert_eq!(lint.1["violations"][0]["path"], CARD);
        assert_eq!(lint.1["violations"][0]["next"][0]["why"], remedy);
    }

    fs::write(root.join(CARD), card).unwrap();
    let mut ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
    ledger.as_object_mut().unwrap().remove("cards");
    store::write_json(&root.join(LEDGER), &ledger).unwrap();
    let refused = record(root, "second", "abcdef1", "", "claude");
    assert_eq!(rules(&refused), ["review-card-unreadable"]);
    assert_eq!(
        refused.1["violations"][0]["next"][0]["why"],
        "restore the matching index entry in .cm/verdicts.json or move an unrecorded card aside"
    );
}

#[test]
fn migration_uses_logged_findings_and_carries_the_step_cap_into_the_bound_card() {
    let campaign = campaign(None);
    let root = &campaign.root;
    let old_card = format!("{STEP}/evidence/reviews/card.md");
    assert_eq!(
        ok(cli(root, &["brief", STEP]))["review_cards"],
        json!([old_card])
    );
    fs::write(
        root.join(LEDGER),
        json!({
            "reviews": [
                {
                    "number": 1, "at": "2026-11-29T00:00Z", "step": STEP,
                    "reviewer": "astra", "head": "abcdef0", "verdict": "fix-required",
                    "report": "missing-report.md",
                    "findings": [{
                        "id": "F1", "type": "contract", "origin": "introduced",
                        "at": "src/lib.rs:7", "summary": "stored finding", "blocking": true
                    }]
                },
                {
                    "number": 2, "at": "2026-11-29T00:00Z", "step": STEP,
                    "reviewer": "claude", "head": "abcdef1", "verdict": "accept",
                    "report": "another-missing-report.md"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    ok(record(
        root,
        "third",
        "abcdef2",
        "confirm:\nanswer: R1.F1 | src/lib.rs:9 | open\n",
        "astra",
    ));
    let migrated = read(root, &old_card);
    assert_eq!(migrated.matches("## R").count(), 3);
    assert_eq!(migrated.matches("R1.F1 | contract").count(), 3);
    assert!(migrated.contains("stored finding"));

    set_pr(root, PR);

    let mut ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
    for row in ledger["reviews"].as_array_mut().unwrap() {
        row["reviewer"] = "sol".into();
    }
    store::write_json(&root.join(LEDGER), &ledger).unwrap();
    let fourth = record(root, "fourth", "abcdef3", "", "claude");
    assert_eq!(rules(&fourth), ["review-round-cap"]);
    assert!(!root.join(CARD).exists());
    assert_eq!(read(root, &old_card), migrated);
    ok(cli(
        root,
        &[
            "owner-queue",
            "add",
            "Review again",
            "--context",
            STEP,
            "--question",
            "Continue reviewing?",
            "--recommendation",
            "Continue.",
        ],
    ));
    ok(record(
        root,
        "fourth",
        "abcdef3",
        "confirm:\nanswer: R1.F1 | src/lib.rs:10 | fixed at abcdef3\n",
        "claude",
    ));
    let bound = read(root, &old_card);
    assert!(
        bound
            .strip_prefix(&migrated)
            .unwrap()
            .starts_with("## R4 @abcdef3")
    );
    assert!(!root.join(CARD).exists());
}

#[test]
fn malformed_or_missing_indexed_card_refuses_without_recording() {
    let campaign = campaign(Some(PR));
    let root = &campaign.root;
    ok(record(root, "first", "abcdef0", "", "astra"));
    let ledger = read(root, LEDGER);
    for damage in [Some("unexpected prose\n"), Some(""), None] {
        match damage {
            Some(text) => fs::write(root.join(CARD), text).unwrap(),
            None => fs::remove_file(root.join(CARD)).unwrap(),
        }
        let refused = record(root, "second", "abcdef1", "confirm:\n", "claude");
        assert_eq!(rules(&refused), ["review-card-unreadable"]);
        assert_eq!(refused.1["violations"][0]["path"], CARD);
        assert_eq!(read(root, LEDGER), ledger);
        assert!(
            !root
                .join(format!("{STEP}/evidence/reviews/R2-claude.md"))
                .exists()
        );
    }
}

#[test]
fn a_failed_index_write_leaves_the_card_and_report_ready_for_retry() {
    let campaign = campaign(Some(PR));
    let root = &campaign.root;
    ok(record(root, "first", "abcdef0", "", "astra"));
    let first = read(root, CARD);
    let ledger = read(root, LEDGER);

    let temporary = root.join(".cm/.verdicts.json.cm-tmp");
    fs::create_dir(&temporary).unwrap();
    let (failed, _) = record(root, "second", "abcdef1", "", "claude");
    assert!(!failed.status.success());
    assert_eq!(read(root, CARD), first);
    assert_eq!(read(root, LEDGER), ledger);
    assert!(
        !root
            .join(format!("{STEP}/evidence/reviews/R2-claude.md"))
            .exists()
    );

    fs::remove_dir(&temporary).unwrap();
    ok(record(root, "second", "abcdef1", "", "claude"));
    assert!(read(root, CARD).starts_with(&first));
    assert_eq!(read(root, CARD).matches("## R").count(), 2);
}

#[test]
fn a_carried_finding_keeps_its_card_id_in_output_lookup_and_resolve() {
    let campaign = campaign(Some(PR));
    let root = &campaign.root;
    ok(record(
        root,
        "first",
        "abcdef0",
        concat!(
            "F1 | contract | introduced | src/lib.rs:1 | defect\n",
            "F2 | guideline | introduced | src/lib.rs:2 | follow-up\n",
        ),
        "astra",
    ));
    ok(cli(
        root,
        &["review", "resolve", STEP, "R1.F1", "--by", "abcdef1"],
    ));
    fs::write(
        root.join("reopen.md"),
        "```cm-review\nhead: abcdef1\nconfirm:\nanswer: R1.F1 | src/lib.rs:3 | open\n```\n",
    )
    .unwrap();

    let resolve = |id| vec!["review", "resolve", STEP, id, "--by", "abcdef2"];
    type Expected<'a> = Result<(&'a str, Value), &'a str>;
    let cases: [(&str, Vec<&str>, Expected); 5] = [
        (
            "record output",
            vec![
                "review",
                "record",
                STEP,
                "reopen.md",
                "--reviewer",
                "claude",
            ],
            Ok(("/blocking", json!(["R1.F1"]))),
        ),
        (
            "follow-up listing",
            vec!["followups"],
            Ok(("/followups/0/id", json!("R1.F2"))),
        ),
        (
            "resolve finds the carried occurrence",
            resolve("R1.F1"),
            Ok(("/id", json!("R1.F1"))),
        ),
        (
            "every occurrence is resolved",
            resolve("R1.F1"),
            Err("resolve-done"),
        ),
        (
            "a review-qualified spelling names the same finding",
            resolve("R2.R1.F1"),
            Err("resolve-done"),
        ),
    ];
    for (name, args, expected) in cases {
        let result = cli(root, &args);
        match expected {
            Ok((pointer, value)) => assert_eq!(ok(result).pointer(pointer), Some(&value), "{name}"),
            Err(rule) => assert_eq!(rules(&result), [rule], "{name}"),
        }
    }
    let ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
    for review in ledger["reviews"].as_array().unwrap() {
        assert!(review["findings"][0]["resolution"].is_object(), "{review}");
    }
}

#[test]
fn the_first_pr_inherits_pre_pr_review_history_once() {
    const LATER: &str = "https://github.com/o/r/pull/8";
    let pre_pr = card_of("card.md");
    let first_pr = card_of("card-o~r-7.md");
    let cases = [
        ("recorded card", true, &pre_pr),
        ("legacy rows", false, &first_pr),
    ];
    for (name, recorded, history) in cases {
        let campaign = campaign(None);
        let root = &campaign.root;
        if recorded {
            ok(record(
                root,
                "first",
                "abcdef0",
                "F1 | contract | introduced | src/lib.rs:1 | defect\n",
                "astra",
            ));
        } else {
            store::write_json(
                &root.join(LEDGER),
                &json!({"reviews": [{
                    "number": 1, "at": "2026-11-29T00:00Z", "step": STEP,
                    "reviewer": "astra", "head": "abcdef0", "verdict": "fix-required",
                    "report": "missing-report.md",
                    "findings": [{"id": "F1", "type": "contract", "origin": "introduced",
                                  "at": "src/lib.rs:1", "summary": "defect", "blocking": true}]
                }]}),
            )
            .unwrap();
        }
        let before = fs::read_to_string(root.join(history)).unwrap_or_default();
        set_pr(root, PR);
        let brief = || ok(cli(root, &["brief", STEP]))["review_cards"].clone();
        assert_eq!(brief(), json!([history]), "{name}");

        let unanswered = record(root, "empty", "abcdef1", "confirm:\n", "claude");
        assert_eq!(rules(&unanswered), ["card-open-unanswered"], "{name}");
        let answered = ok(record(
            root,
            "answered",
            "abcdef1",
            "confirm:\nanswer: R1.F1 | src/lib.rs:2 | fixed at abcdef1\n",
            "claude",
        ));
        assert_eq!(answered["card"], json!(history), "{name}");
        let card = read(root, history);
        assert!(card.starts_with(&before), "{name}");
        assert_eq!(card.matches("## R").count(), 2, "{name}");
        assert_eq!(card.matches("Capped round: yes").count(), 2, "{name}");
        for other in [&pre_pr, &first_pr]
            .into_iter()
            .filter(|path| *path != history)
        {
            assert!(!root.join(other).exists(), "{name}: {other}");
        }
        let ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
        assert_eq!(
            ledger["cards"],
            json!([{"step": STEP, "pr": PR, "card": history, "rounds": 2,
                    "head": "abcdef1", "sha256": ledger["cards"][0]["sha256"]}]),
            "{name}"
        );
        assert_eq!(brief(), json!([history]), "{name}");
        ok(cli(root, &["lint"]));

        set_pr(root, LATER);
        let later = ok(record(root, "later", "abcdef2", "", "claude"));
        assert_eq!(later["card"], json!(card_of("card-o~r-8.md")), "{name}");
        assert_eq!(read(root, history), card, "{name}");
        ok(cli(root, &["lint"]));
    }
}

#[test]
fn a_pr_is_its_repository_and_number_wherever_a_card_is_named() {
    const SPELLINGS: [&str; 4] = [
        "https://github.com/o/r/pull/7",
        "https://github.com/O/R/pull/7",
        "https://github.com/o/r/pull/007",
        "https://github.com/O/r/pull/0007",
    ];
    const HISTORY: &str = "https://github.com/O/R/pull/007";
    let pre_pr = card_of("card.md");
    let raise = |number: u32, pr: Option<&str>| {
        json!({
            "number": number, "at": "2026-11-29T00:00Z", "step": STEP, "pr": pr,
            "reviewer": "sol", "head": "abcdef0", "verdict": "fix-required",
            "report": "missing-report.md",
            "findings": [{"id": "F1", "type": "contract", "origin": "introduced",
                          "at": "src/lib.rs:1", "summary": "defect", "blocking": true}]
        })
    };
    let accept = |number: u32, pr: &str| {
        json!({
            "number": number, "at": "2026-11-29T00:00Z", "step": STEP, "pr": pr,
            "reviewer": "sol", "head": "abcdef1", "verdict": "accept",
            "report": "missing-report.md"
        })
    };
    let histories: [(&str, &str, usize); 4] = [
        ("indexed card", CARD, 2),
        ("pre-PR card bound to the PR", &pre_pr, 3),
        ("verdict rows", CARD, 3),
        ("pre-PR verdict rows", CARD, 3),
    ];
    for (history, expected, rounds) in histories {
        for spelling in SPELLINGS {
            let name = format!("{history}, {spelling}");
            let campaign = campaign(None);
            let root = &campaign.root;
            let defect = "F1 | contract | introduced | src/lib.rs:1 | defect\n";
            match history {
                "indexed card" => {
                    set_pr(root, HISTORY);
                    ok(record(root, "first", "abcdef0", defect, "sol"));
                    let mut ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
                    ledger["cards"][0]["pr"] = HISTORY.into();
                    store::write_json(&root.join(LEDGER), &ledger).unwrap();
                }
                "pre-PR card bound to the PR" => {
                    ok(record(root, "first", "abcdef0", defect, "sol"));
                    set_pr(root, HISTORY);
                    ok(record(
                        root,
                        "bound",
                        "abcdef1",
                        "confirm:\nanswer: R1.F1 | src/lib.rs:1 | open\n",
                        "sol",
                    ));
                }
                "verdict rows" => store::write_json(
                    &root.join(LEDGER),
                    &json!({"reviews": [raise(1, Some(HISTORY)), accept(2, SPELLINGS[0])]}),
                )
                .unwrap(),
                _ => store::write_json(
                    &root.join(LEDGER),
                    &json!({"reviews": [raise(1, None), accept(2, HISTORY)]}),
                )
                .unwrap(),
            }
            let before = fs::read_to_string(root.join(expected)).unwrap_or_default();
            set_pr(root, spelling);
            let brief = || ok(cli(root, &["brief", STEP]))["review_cards"].clone();
            assert_eq!(brief(), json!([expected]), "{name}");

            let unanswered = record(root, "unanswered", "abcdef5", "confirm:\n", "sol");
            refused_for(&unanswered, &[("card-open-unanswered", "R1.F1")], &name);
            let answered = ok(record(
                root,
                "answered",
                "abcdef5",
                "confirm:\nanswer: R1.F1 | src/lib.rs:2 | fixed at abcdef5\n",
                "sol",
            ));
            assert_eq!(answered["card"], json!(expected), "{name}");
            let card = read(root, expected);
            assert!(card.starts_with(&before), "{name}");
            assert_eq!(card.matches("## R").count(), rounds, "{name}");
            let cards: Vec<_> = fs::read_dir(root.join(STEP).join("evidence/reviews"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|file| file.starts_with("card"))
                .collect();
            assert_eq!(cards.len(), 1, "{name}: {cards:?}");
            let ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
            assert_eq!(ledger["cards"].as_array().unwrap().len(), 1, "{name}");
            assert_eq!(ledger["cards"][0]["card"], json!(expected), "{name}");
            assert_eq!(ledger["cards"][0]["pr"], SPELLINGS[0], "{name}");
            assert_eq!(brief(), json!([expected]), "{name}");
            ok(cli(root, &["lint"]));
        }
    }

    let cases = [
        ("https://github.com/o/r/pull/7", "card-o~r-7.md"),
        ("https://github.com/o/other/pull/7", "card-o~other-7.md"),
        ("https://github.com/o.r/x/pull/7", "card-o.r~x-7.md"),
        ("https://github.com/o/r.x/pull/7", "card-o~r.x-7.md"),
        ("https://github.com/O/R/pull/8", "card-o~r-8.md"),
    ];
    let live = campaign(None);
    let root = &live.root;
    for (index, (pr, card)) in cases.iter().enumerate() {
        set_pr(root, pr);
        let head = format!("abcdef{index}");
        assert_eq!(
            ok(cli(root, &["brief", STEP]))["review_cards"],
            json!([card_of(card)]),
            "{pr}"
        );
        let recorded = ok(record(root, &format!("r{index}"), &head, "", "sol"));
        assert_eq!(recorded["card"], json!(card_of(card)), "{pr}");
        assert!(
            read(root, &card_of(card)).contains(&format!("@{head}")),
            "{pr}"
        );
    }
    ok(cli(root, &["lint"]));
    let ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
    assert_eq!(ledger["cards"].as_array().unwrap().len(), cases.len());

    let legacy = campaign(Some(cases[0].0));
    let root = &legacy.root;
    let rows: Vec<_> = cases
        .iter()
        .enumerate()
        .map(|(index, (pr, _))| {
            json!({
                "number": index + 1, "at": "2026-11-29T00:00Z", "step": STEP, "pr": pr,
                "reviewer": "sol", "head": format!("abcdef{index}"), "verdict": "accept",
                "report": "missing-report.md"
            })
        })
        .collect();
    store::write_json(&root.join(LEDGER), &json!({ "reviews": rows })).unwrap();
    ok(record(root, "migrate", "abcdef9", "", "sol"));
    for (index, (pr, card)) in cases.iter().enumerate() {
        assert!(
            read(root, &card_of(card)).contains(&format!("## R{} @abcdef{index}", index + 1)),
            "{pr}"
        );
    }
    ok(cli(root, &["lint"]));
}
