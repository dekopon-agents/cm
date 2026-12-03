use std::process::Command;

use cm::attention;
use cm::forge::{CheckState, CommitSha, Pull, PullState};
use serde_json::json;

use super::{
    Act, Campaign, Evidence, Fake, FakeForge, Lane, Outcome, Path, Phase, Timestamp, Value, act,
    attempt, begin, campaign, commands, declare, fs, git, holds, launch, ledger, note, sync,
    target, verdict,
};

pub(super) struct Writes<'a>(pub &'a Campaign);

impl Writes<'_> {
    #[track_caller]
    pub(super) fn wrote(&self, result: Outcome) -> Outcome {
        assert!(result.ok(), "{:?}", result.violations);
        self.check();
        result
    }

    #[track_caller]
    fn cli(&self, args: &[&str]) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_cm"))
            .args(["--json", "-C"])
            .arg(&self.0.root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        self.check();
        serde_json::from_slice(&output.stdout).unwrap()
    }

    pub(super) fn check(&self) {
        fn check_times(value: &Value, path: &str) {
            match value {
                Value::Object(fields) => {
                    for (key, field) in fields {
                        let path = format!("{path}/{key}");
                        // A finding's at is a source location. A closed object holds its at inside.
                        let clock_field = matches!(
                            key.as_str(),
                            "at" | "since"
                                | "began"
                                | "recorded"
                                | "claimed_at"
                                | "deadline"
                                | "closed"
                                | "initialized"
                                | "added"
                                | "withdrawn"
                                | "expired"
                                | "read_at"
                                | "observed_at"
                                | "unread_since"
                        ) && !(key == "at" && fields.contains_key("origin"))
                            && !(key == "closed" && field.is_object());
                        if clock_field {
                            let stamp = field.as_str().unwrap_or_else(|| panic!("{path}: {field}"));
                            let time = stamp
                                .parse::<Timestamp>()
                                .unwrap_or_else(|e| panic!("{path}: {e}"));
                            assert_eq!(
                                stamp,
                                time.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
                                "{path}"
                            );
                        } else {
                            check_times(field, &path);
                        }
                    }
                }
                Value::Array(values) => {
                    for (i, value) in values.iter().enumerate() {
                        check_times(value, &format!("{path}/{i}"));
                    }
                }
                _ => {}
            }
        }

        let files = self.0.files();
        for (path, bytes) in &files {
            if path.extension().is_some_and(|ext| ext == "json")
                && path.components().any(|part| part.as_os_str() == ".cm")
            {
                check_times(
                    &serde_json::from_slice(bytes).unwrap(),
                    &path.display().to_string(),
                );
            }
        }
        let journal = std::str::from_utf8(&files[Path::new("JOURNAL.md")]).unwrap();
        for heading in journal.lines().filter_map(|line| line.strip_prefix("## ")) {
            let (stamp, _) = heading.split_once(" — ").unwrap();
            assert_eq!(stamp.len(), 17, "{heading}");
            assert!(cm::host::is_stamp(stamp), "{heading}");
        }
    }
}

pub(super) fn gated(host: &Fake) {
    const STEP: &str = "01-a/u/S1";
    const PR: &str = "https://github.com/o/r/pull/1";
    let c = campaign(host);
    let writes = Writes(&c);
    writes.check();
    let root = &c.root;
    let step = target(STEP);
    writes.wrote(declare(host, &c, STEP, Lane::Codex, &[]));
    writes.wrote(declare(host, &c, "01-a/u/dependency", Lane::Pi, &[]));
    writes.wrote(launch(host, &c, STEP, None));
    let (repo, head) = super::campaign_fixture::repo(root.parent().unwrap());
    let evidence = Evidence {
        pr: Some(PR.into()),
        sha: Some(head.clone()),
        ..Evidence::default()
    };
    writes.wrote(
        commands::advance(
            host,
            root,
            &step,
            &Phase::PrOpen,
            &evidence,
            None,
            Some(&repo),
        )
        .unwrap(),
    );

    let base = "b".repeat(40);
    let mut forge = FakeForge::default();
    forge.pulls.insert(
        PR.into(),
        Pull {
            state: PullState::Open,
            merge_commit: None,
            merged_at: None,
            head: Some(CommitSha::new(head.clone())),
            head_ref: None,
            head_repo: None,
            base: Some(CommitSha::new(base.clone())),
            mergeable_state: None,
        },
    );
    let check = |name: &str| CheckState {
        name: name.into(),
        state: "failure".to_owned().into(),
    };
    forge.checks_by_sha.insert(base, vec![check("lab")]);
    forge
        .checks_by_sha
        .insert(head.clone(), vec![check("lab"), check("build")]);
    writes.wrote(
        holds::known_red(
            host,
            &forge,
            root,
            &step,
            &holds::KnownRedArgs {
                commit: &head,
                standing: false,
                campaign: false,
                check: "lab",
                reason: "Fails on base as well.",
                owner: "fixture",
                until: "dependency",
            },
        )
        .unwrap(),
    );
    let waiver = note(&c, "waiver.md");
    writes.wrote(
        commands::advance_gated(
            host,
            root,
            &step,
            commands::Advance {
                to: &Phase::Merged,
                given: &Evidence {
                    sha: Some(head.clone()),
                    ..Evidence::default()
                },
                file: None,
                repo: Some(&repo),
                part: None,
                by: &[],
            },
            &commands::MergeGate {
                forge: Some(&forge),
                waiver: Some(waiver),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    writes.wrote(
        commands::amend(
            host,
            root,
            &step,
            &commands::Amendment {
                parts: vec!["existing".into(), "new".into()],
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let unit = cm::store::load_unit(&root.join("01-a/u")).unwrap();
    assert_eq!(unit.history.last().unwrap().to, Phase::Launched);

    writes.wrote(
        ledger::evidence_pinned(
            host,
            root,
            &step,
            "test-run",
            "Checked the candidate.",
            &ledger::PinArgs {
                candidate: Some(&format!("{STEP}#existing@{head}")),
                harness: None,
            },
        )
        .unwrap(),
    );

    let github = super::attention_fixture::Fixture(attention::Evidence {
        pr: Some(attention::PullRequest {
            url: PR.into(),
            head_ref_oid: head,
            base_ref_oid: "b".repeat(40),
            state: "MERGED".into(),
            is_draft: false,
            merge_state_status: "CLEAN".into(),
            updated_at: "2026-10-19T10:01:00Z".into(),
            merged_at: Some("2026-10-19T10:01:11Z".into()),
            closed_at: None,
        }),
        required_checks: Vec::new(),
        error: None,
    });
    writes.wrote(
        attention::run(
            host,
            &github,
            root,
            &[PR.into()],
            "worker",
            "coordinator",
            true,
        )
        .unwrap(),
    );
    writes.wrote(sync::sync(host, &forge, root).unwrap());
    writes.wrote(cm::lint::lint_at(root, host.now).unwrap());
}

pub(super) fn escalation(host: &Fake) {
    const STEP: &str = "01-a/u/S1";
    let c = campaign(host);
    let writes = Writes(&c);
    writes.check();
    let root = &c.root;
    let step = target(STEP);
    writes.wrote(declare(host, &c, STEP, Lane::Codex, &[]));
    let ruling = note(&c, "ruling.md");
    git(root, &["add", "ruling.md"]);
    git(root, &["commit", "-qm", "Owner ruling"]);
    writes.wrote(verdict::cap_raise(host, root, &step, 1, &ruling).unwrap());

    let finding = "F1 | contract | introduced | src/lib.rs:40 | drops refusal details";
    let second = "F2 | contract | introduced | src/lib.rs:43 | skips validation";
    for (name, reviewer, head, findings) in [
        ("normal.md", "astra", "aaaaaaa1", finding.to_owned()),
        (
            "fresh.md",
            "fresh-opus",
            "bbbbbbb2",
            format!(
                "{finding}\n{second}\nconfirm:\nanswer: R1.F1 | src/lib.rs:40 | fixed at bbbbbbb2"
            ),
        ),
    ] {
        let report = root.join(name);
        fs::write(
            &report,
            format!("```cm-review\nhead: {head}\n{findings}\n```\n"),
        )
        .unwrap();
        let outcome = writes
            .wrote(verdict::record(host, root, &step, &report, Some(reviewer), None).unwrap());
        if reviewer == "fresh-opus" {
            assert_eq!(outcome.fields["blocked"], true);
        }
    }
    writes.cli(&["owner-queue", "read"]);
    writes.wrote(commands::unblock(host, root, &step, Some(&ruling)).unwrap());
    writes.wrote(cm::lint::lint_at(root, host.now).unwrap());
}

pub(super) fn dispatch(host: &Fake) {
    const STEP: &str = "01-a/u/S1";
    for compound in [false, true] {
        let c = campaign(host);
        let writes = Writes(&c);
        writes.check();
        let root = &c.root;
        writes.wrote(declare(host, &c, STEP, Lane::Codex, &[]));
        c.kickoff(STEP, "Lane: codex-cloud (gpt-6.2-sol xhigh)\n");
        let launched = writes.wrote(launch(host, &c, STEP, None));
        let claim = launched.fields["attempt"]["claim"].as_str().unwrap();
        let begun = writes.wrote(begin(host, root, claim, "thread"));
        let request = begun.fields["dispatch_request"].as_str().unwrap();
        let rejection = json!({
            "error": "RPC thread/start: bad request",
            "code": -32602,
            "outcome": "rejected",
            "receipt": {"stage": "before-thread-start", "client_message_id": request},
        });
        let rejected = writes.wrote(act(
            host,
            root,
            claim,
            Act::Reject {
                kind: "thread".into(),
                request: request.into(),
                receipt: rejection.to_string(),
            },
        ));
        let action = &rejected.fields["attempt"]["actions"][0];
        assert!(action.get("recorded").is_none());
        assert_eq!(
            action["began"],
            begun.fields["attempt"]["actions"][0]["began"]
        );

        let begun = writes.wrote(begin(host, root, claim, "thread"));
        let request = begun.fields["dispatch_request"].as_str().unwrap();
        let args = [
            "attempt",
            STEP,
            "record",
            "thread",
            "job-thread",
            "--claim",
            claim,
            "--request",
            request,
        ];
        let with_turn = [&args[..], &["--turn", "job-turn"]].concat();
        let mut previous_recorded = None;
        if !compound {
            let saved = writes.cli(&args);
            let actions = saved["attempt"]["actions"].as_array().unwrap();
            assert!(actions[2].get("recorded").is_none());
            previous_recorded = Some(actions[1]["recorded"].clone());
        }
        let saved = writes.cli(&with_turn);
        let actions = saved["attempt"]["actions"].as_array().unwrap();
        assert!(actions[0].get("recorded").is_none());
        assert_eq!(
            actions[1]["began"],
            begun.fields["attempt"]["actions"][1]["began"]
        );
        assert_eq!(actions[2]["began"], actions[1]["began"]);
        assert!(actions[1]["recorded"].is_string());
        assert!(actions[2]["recorded"].is_string());
        if let Some(previous) = previous_recorded {
            assert_eq!(actions[1]["recorded"], previous);
        } else {
            assert_eq!(actions[1]["recorded"], actions[2]["recorded"]);
        }
        let before = c.files();
        writes.cli(&with_turn);
        assert_eq!(c.files(), before, "a replay keeps both receipt times");

        writes.wrote(
            attempt::driver_add(
                host,
                root,
                "tooling",
                "session_driver",
                &["01-a/u".into()],
                "session_a",
            )
            .unwrap(),
        );
        writes.wrote(cm::lint::lint_at(root, host.now).unwrap());
    }
}
