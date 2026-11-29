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
const CARD: &str = "01-a/unit/build/evidence/reviews/card-7.md";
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
fn rounds_answer_the_earlier_head_baseline() {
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

    enum Expected<'a> {
        Refused(&'a str, &'a str),
        Recorded(&'a str, &'a [&'a str]),
    }

    use Expected::{Recorded, Refused};
    let cases = [
        (
            "missing marker",
            "abcdef1",
            "",
            "claude",
            Refused("card-open-unanswered", "R1.F1"),
        ),
        (
            "empty confirm",
            "abcdef1",
            "confirm:\n",
            "claude",
            Refused("card-open-unanswered", "R1.F1"),
        ),
        (
            "first at new head",
            "abcdef1",
            concat!(
                "confirm:\n",
                "answer: R1.F1 | src/lib.rs:21 | fixed at abcdef1\n",
                "F1 | contract | introduced | src/main.rs:11 | new defect\n",
            ),
            "claude",
            Recorded(
                "FIX REQUIRED",
                &[
                    "R1.F1 | contract | src/lib.rs:21 | fixed at abcdef1",
                    "R3.F1 | contract | src/main.rs:11 | open",
                ],
            ),
        ),
        (
            "same head, baseline only",
            "abcdef1",
            concat!("confirm:\n", "answer: R1.F1 | src/lib.rs:22 | open\n",),
            "astra",
            Recorded(
                "FIX REQUIRED",
                &[
                    "R1.F1 | contract | src/lib.rs:22 | open",
                    "R3.F1 | contract | src/main.rs:11 | open",
                ],
            ),
        ),
        (
            "same head, later fix",
            "abcdef100",
            concat!(
                "confirm:\n",
                "answer: R1.F1 | src/lib.rs:23 | fixed at abcdef1\n",
            ),
            "sol",
            Recorded(
                "ACCEPT",
                &[
                    "R1.F1 | contract | src/lib.rs:22 | open",
                    "R3.F1 | contract | src/main.rs:11 | open",
                ],
            ),
        ),
        (
            "unknown id",
            "abcdef1",
            concat!(
                "confirm:\n",
                "answer: R1.F1 | src/lib.rs:24 | fixed at abcdef1\n",
                "answer: R9.F1 | src/lib.rs:24 | fixed at abcdef1\n",
            ),
            "sol",
            Refused("card-answer-unknown", "R9.F1"),
        ),
        (
            "both still open at the next head",
            "abcdef2",
            concat!(
                "confirm:\n",
                "answer: R3.F1 | src/main.rs:12 | fixed at abcdef2\n",
            ),
            "sol",
            Refused("card-open-unanswered", "R1.F1"),
        ),
        (
            "both answered at the next head",
            "abcdef2",
            concat!(
                "confirm:\n",
                "answer: R1.F1 | src/lib.rs:25 | fixed at abcdef2\n",
                "answer: R3.F1 | src/main.rs:12 | disputed: this branch already handles it\n",
            ),
            "sol",
            Recorded(
                "ACCEPT",
                &[
                    "R1.F1 | contract | src/lib.rs:25 | fixed at abcdef2",
                    "R3.F1 | contract | src/main.rs:12 | disputed: this branch already handles it",
                ],
            ),
        ),
        (
            "late reviewer at a previously reviewed head",
            "abcdef1",
            concat!(
                "confirm:\n",
                "answer: R1.F1 | src/lib.rs:26 | fixed at abcdef1\n",
                "answer: R3.F1 | src/main.rs:13 | fixed at abcdef1\n",
            ),
            "sol",
            Refused("card-answer-unknown", "R3.F1"),
        ),
    ];

    let mut card = first;
    let mut rounds = 2;
    for (index, (name, head, body, reviewer, expected)) in cases.into_iter().enumerate() {
        let before = read(root, LEDGER);
        let result = record(root, &format!("case-{index}"), head, body, reviewer);
        match expected {
            Refused(rule, id) => {
                assert_eq!(rules(&result), [rule], "{name}");
                assert!(
                    result.1["violations"][0]["message"]
                        .as_str()
                        .unwrap()
                        .contains(id),
                    "{name}"
                );
                assert_eq!(read(root, CARD), card, "{name}");
                assert_eq!(read(root, LEDGER), before, "{name}");
            }
            Recorded(verdict, findings) => {
                assert_eq!(ok(result)["verdict"], verdict, "{name}");
                let next = read(root, CARD);
                let added = next.strip_prefix(&card).unwrap();
                assert_eq!(added.matches("## R").count(), 1, "{name}");
                for finding in findings {
                    assert!(added.contains(finding), "{name}: {added}");
                }
                assert!(
                    !added.contains("R1.F2") && !added.contains("R1.F3"),
                    "{name}: {added}"
                );
                card = next;
                rounds += 1;
            }
        }
    }

    ok(cli(
        root,
        &["review", "resolve", STEP, "R1.F1", "--by", "abcdef2"],
    ));
    assert_eq!(read(root, CARD), card);
    let ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
    for index in [0, 3] {
        assert_eq!(
            ledger["reviews"][index]["findings"][0]["resolution"]["by"]["commit"],
            "abcdef2"
        );
    }
    let index = &ledger["cards"][0];
    assert_eq!(index["step"], STEP);
    assert_eq!(index["pr"], PR);
    assert_eq!(index["card"], CARD);
    assert_eq!(index["rounds"], rounds);
    assert_eq!(index["head"], "abcdef2");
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
fn migration_uses_logged_findings_and_carries_the_step_cap_across_cards() {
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

    let dir = root.join("01-a/unit");
    let mut unit = store::load_unit(&dir).unwrap();
    unit.steps.get_mut("build").unwrap().track.evidence.pr = Some(PR.into());
    commands::write_unit(&dir, &unit).unwrap();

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
    ok(record(root, "fourth", "abcdef3", "", "claude"));
    assert!(read(root, CARD).contains("## R4 @abcdef3"));
    assert_eq!(read(root, &old_card), migrated);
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
