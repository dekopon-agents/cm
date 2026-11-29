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
fn confirm_answers_every_open_id_and_preserves_the_written_prefix() {
    let campaign = campaign(Some(PR));
    let root = &campaign.root;
    let recorded = ok(record(
        root,
        "initial",
        "abcdef0",
        concat!(
            "F1 | contract | introduced | src/lib.rs:20 | first defect\n",
            "F2 | guideline | exposed | src/lib.rs:30 | second finding\n",
        ),
        "astra",
    ));
    assert_eq!(recorded["card"], CARD);
    let first = read(root, CARD);
    assert!(first.contains("R1.F1 | contract | src/lib.rs:20 | open"));
    assert!(first.contains("R1.F2 | guideline | src/lib.rs:30 | open"));
    assert_eq!(
        ok(cli(root, &["brief", STEP]))["review_cards"],
        json!([CARD])
    );

    let before = read(root, LEDGER);
    let missing = record(root, "missing", "abcdef1", "confirm:\n", "claude");
    assert_eq!(
        rules(&missing),
        ["card-open-unanswered", "card-open-unanswered"]
    );
    for (violation, id) in missing.1["violations"]
        .as_array()
        .unwrap()
        .iter()
        .zip(["R1.F1", "R1.F2"])
    {
        assert!(violation["message"].as_str().unwrap().ends_with(id));
    }
    assert_eq!(read(root, CARD), first);
    assert_eq!(read(root, LEDGER), before);

    let second = ok(record(
        root,
        "confirm-one",
        "abcdef1",
        concat!(
            "confirm:\n",
            "answer: R1.F1 | src/lib.rs:21 | open\n",
            "answer: R1.F2 | src/lib.rs:31 | disputed: the rule allows it\n",
        ),
        "claude",
    ));
    assert_eq!(second["verdict"], "FIX REQUIRED");
    let next = read(root, CARD);
    assert!(next.starts_with(&first));
    assert!(next[first.len()..].contains("R1.F1 | contract | src/lib.rs:21 | open"));
    assert!(
        next[first.len()..]
            .contains("R1.F2 | guideline | src/lib.rs:31 | disputed: the rule allows it")
    );

    ok(cli(
        root,
        &["review", "resolve", STEP, "R1.F1", "--by", "abcdef2"],
    ));
    assert_eq!(read(root, CARD), next);
    let resolved: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
    for round in resolved["reviews"].as_array().unwrap() {
        assert_eq!(
            round["findings"][0]["resolution"]["by"]["commit"],
            "abcdef2"
        );
    }

    let third = ok(record(
        root,
        "confirm-two",
        "abcdef2",
        concat!(
            "confirm:\n",
            "answer: R1.F1 | src/lib.rs:22 | fixed at abcdef2\n",
        ),
        "astra",
    ));
    assert_eq!(third["verdict"], "ACCEPT");
    let card = read(root, CARD);
    assert!(card.starts_with(&next));
    assert_eq!(card.matches("## R").count(), 3);
    assert!(card[next.len()..].contains("R1.F1 | contract | src/lib.rs:22 | fixed at abcdef2"));
    assert!(!card[next.len()..].contains("R1.F2"));
    let ledger: Value = serde_json::from_str(&read(root, LEDGER)).unwrap();
    let index = &ledger["cards"][0];
    assert_eq!(index["step"], STEP);
    assert_eq!(index["pr"], PR);
    assert_eq!(index["card"], CARD);
    assert_eq!(index["rounds"], 3);
    assert_eq!(index["head"], "abcdef2");

    ok(cli(root, &["lint"]));
    fs::write(
        root.join(CARD),
        card.replacen("first defect", "changed wording", 1),
    )
    .unwrap();
    let lint = cli(root, &["lint"]);
    assert!(rules(&lint).contains(&"review-card-unreadable"));
    assert_eq!(lint.1["violations"][0]["path"], CARD);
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
