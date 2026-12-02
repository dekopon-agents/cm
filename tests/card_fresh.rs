#[path = "support/campaign.rs"]
mod campaign_fixture;
#[path = "support/forge.rs"]
mod forge_fixture;
#[allow(dead_code)]
mod support;

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use cm::host::Host;
use cm::sync::CARD;
use jiff::Timestamp;

use campaign_fixture::campaign;
use forge_fixture::FakeForge;

const STEP: &str = "01-first/alpha/work";

struct Clock(&'static str);

impl Host for Clock {
    fn now(&self) -> Timestamp {
        self.0.parse().unwrap()
    }

    fn free_bytes(&self, _: &Path) -> io::Result<u64> {
        Ok(100 << 30)
    }

    fn heavy_builds(&self) -> io::Result<u32> {
        Ok(0)
    }
}

const BEFORE: Clock = Clock("2026-10-23T03:10:00Z");
const AFTER: Clock = Clock("2026-10-24T04:11:00Z");

fn has_card_warning(root: &Path, now: Timestamp) -> bool {
    let lint = cm::lint::lint_at(root, now).unwrap();
    assert!(lint.ok(), "{:?}", lint.violations);
    lint.fields["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning.as_str().unwrap().starts_with("card-stale:"))
}

fn sync_card(root: &Path, host: &dyn Host) -> String {
    let outcome = cm::sync::sync(host, &FakeForge::default(), root).unwrap();
    assert!(outcome.ok(), "{:?}", outcome.violations);
    fs::read_to_string(root.join(CARD)).unwrap()
}

#[test]
fn scoped_writes_refresh_existing_card_and_mac_lane_done_drops_the_item() {
    let add = [
        "owner-queue",
        "add",
        "Ask owner",
        "--context",
        "Context",
        "--question",
        "Proceed?",
        "--recommendation",
        "Proceed",
    ];
    let mut add_block = add.to_vec();
    add_block.extend(["--block", STEP]);
    let cases: &[(&[&str], Option<&str>)] = &[
        (&["mac-lane", "add", "Mac work"], Some("#1 Mac work (open)")),
        (
            &["mac-lane", "partial", "1", "--receipt", "started"],
            Some("#1 Mac work (partial)"),
        ),
        (&["mac-lane", "done", "1", "--receipt", "finished"], None),
        (&add, None),
        (
            &["owner-queue", "strike", "1", "--reason", "superseded"],
            None,
        ),
        (&add_block, Some("condition does not hold")),
        (
            &["owner-queue", "answer", "2", "--body-file", "answer.md"],
            Some("condition holds"),
        ),
        (&["unblock", STEP], Some("Nothing is blocked.")),
        (&["launch", STEP], Some("`01-first/alpha/work` launched")),
        (
            &["advance", STEP, "blocked:needs-proof"],
            Some("blocked:needs-proof"),
        ),
    ];

    for existing in [true, false] {
        let c = campaign(&BEFORE);
        let gh = support::FakeGh::new("exit 1\n");
        let run = |args: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_cm"))
                .current_dir(&c.root)
                .args(args)
                .env("PATH", gh.path())
                .env_remove("CM_CODEX_WEEKLY_PCT")
                .output()
                .unwrap()
        };
        let execute = |args: &[&str]| {
            let output = run(args);
            assert!(output.status.success(), "{args:?}: {output:?}");
        };
        fs::write(c.root.join("answer.md"), "Proceed.\n").unwrap();
        fs::write(c.root.join("kickoff.md"), "Do the work.\n").unwrap();
        execute(&[
            "init",
            STEP,
            "--lane",
            "codex",
            "--kickoff-file",
            "kickoff.md",
        ]);
        let card = c.root.join(CARD);
        for (args, expected) in cases {
            if existing {
                let previous = fs::read_to_string(&card).unwrap_or_default();
                fs::write(&card, format!("{previous}\nManual edit.\n")).unwrap();
            }
            execute(args);
            if existing {
                let rendered = fs::read_to_string(&card).unwrap();
                assert!(!rendered.contains("Manual edit."), "{args:?}");
                if let Some(expected) = expected {
                    assert!(rendered.contains(expected), "{args:?}: {rendered}");
                }
                if *args == ["mac-lane", "done", "1", "--receipt", "finished"] {
                    assert!(!rendered.contains("Mac work"), "{rendered}");
                }
            } else {
                assert!(!card.exists(), "{args:?} created {CARD}");
            }
        }

        let before = c.files();
        let refused = run(&["--json", "mac-lane", "done", "1", "--receipt", "again"]);
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        assert_eq!(c.files(), before);
    }
}

#[test]
fn card_stale_warns_on_a_hand_edit() {
    let c = campaign(&BEFORE);
    let rendered = sync_card(&c.root, &BEFORE);
    assert!(!has_card_warning(&c.root, BEFORE.now()));
    fs::write(
        c.root.join(CARD),
        rendered.replace("Actionable: 0", "Actionable: 9"),
    )
    .unwrap();
    assert!(has_card_warning(&c.root, BEFORE.now()));
}

#[test]
fn clock_only_threshold_crossings_do_not_warn() {
    let c = campaign(&BEFORE);
    let target = cm::store::parse_target(STEP, true).unwrap();
    let declared = cm::commands::declare(
        &BEFORE,
        &c.root.join(STEP),
        &cm::commands::Declaration {
            lane: Some(cm::state::Lane::Coordinator),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(declared.ok(), "{:?}", declared.violations);
    for signal in ["log:expires", "log:withdrawn"] {
        let added =
            cm::holds::watch_add(&BEFORE, &c.root, &target, signal, "2026-10-23T05:00Z").unwrap();
        assert!(added.ok(), "{:?}", added.violations);
    }
    let withdrawn =
        cm::holds::watch_withdraw(&BEFORE, &c.root, &target, 2, "wrong signal").unwrap();
    assert!(withdrawn.ok(), "{:?}", withdrawn.violations);

    let old = sync_card(&c.root, &BEFORE);
    let units = cm::plan::load_units(&c.root).unwrap();
    let current = cm::render::card(
        &c.root,
        AFTER.now(),
        "campaign",
        &units,
        &cm::plan::summary(&c.root, &units),
    );
    assert_ne!(old, current);
    assert!(old.contains("open 1; expired-unresolved 0; withdrawn-recent 1"));
    assert!(current.contains("open 0; expired-unresolved 1; withdrawn-recent 0"));
    assert!(!has_card_warning(&c.root, AFTER.now()));

    fs::write(
        c.root.join(CARD),
        old.replace("log:expires", "log:hand-edit"),
    )
    .unwrap();
    assert!(has_card_warning(&c.root, AFTER.now()));
}

#[test]
fn a_card_refresh_failure_preserves_the_state_write_and_journal() {
    let c = campaign(&BEFORE);
    fs::create_dir(c.root.join(CARD)).unwrap();
    let added = cm::ledger::mac_lane_add(&BEFORE, &c.root, "Mac work", "").unwrap();
    assert!(added.ok(), "{:?}", added.violations);
    assert!(
        added
            .lines
            .iter()
            .any(|line| line.starts_with("warning: card-stale:"))
    );

    let done = cm::ledger::mac_lane_done(&BEFORE, &c.root, 1, "finished").unwrap();
    assert!(done.ok(), "{:?}", done.violations);
    assert!(cm::ledger::mac_lane_open(&c.root).unwrap().is_empty());
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(journal.contains(done.fields["journal"].as_str().unwrap()));
    assert!(c.root.join(CARD).is_dir());
}
