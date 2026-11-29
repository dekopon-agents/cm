use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use cm::commands;
use cm::commands::{Declaration, Ships};
use cm::epoch::{self, Status};
use cm::forge::{CommitSha, Forge, ForgeError, Gh, Pull, PullState};
use cm::host::Host;
use cm::lint::lint;
use cm::outcome::Outcome;
use cm::plan;
use cm::state::{Evidence, Lane, Phase, Work};
use cm::store::{self, parse_target};
use jiff::Timestamp;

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

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=cm", "-c", "user.email=cm@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[path = "support/campaign.rs"]
mod campaign_fixture;
use campaign_fixture::{Campaign, campaign};

#[path = "support/forge.rs"]
mod forge_fixture;
use forge_fixture::FakeForge;

#[path = "support/readers.rs"]
mod readers;
use readers::both as sync;

impl readers::Twin for FakeForge {
    fn twin(&self, root: &Path) -> Self {
        FakeForge::twin(self, root)
    }
}

// For a `gh` script that keeps no state between calls.
impl readers::Twin for Gh {
    fn twin(&self, _: &Path) -> Self {
        Gh {
            program: self.program.clone(),
            timeout: self.timeout,
        }
    }
}

#[path = "support/watch.rs"]
mod watch_fixture;

#[path = "support/next.rs"]
mod next_fixture;

fn declare_work(
    host: &Fake,
    c: &Campaign,
    target: &str,
    lane: Lane,
    after: &[&str],
    work: Work,
) -> Outcome {
    let declaration = Declaration {
        lane: Some(lane),
        after: after.iter().map(|text| (*text).to_owned()).collect(),
        ships: Ships::default(),
        artifacts: Vec::new(),
        parts: Vec::new(),
        work,
        kickoff: None,
    };
    commands::declare(host, &c.root.join(target), &declaration).unwrap()
}

fn declare(host: &Fake, c: &Campaign, target: &str, lane: Lane, after: &[&str]) -> Outcome {
    declare_work(host, c, target, lane, after, Work::Code)
}

fn declare_release(host: &Fake, c: &Campaign, target: &str, github: &str, tag: &str) -> Outcome {
    let declaration = Declaration {
        lane: Some(Lane::Pi),
        ships: Ships {
            github: Some(github.parse().unwrap()),
            tag: Some(tag.to_owned()),
        },
        ..Declaration::default()
    };
    commands::declare(host, &c.root.join(target), &declaration).unwrap()
}

fn kickoff(c: &Campaign, target: &str) {
    let dir = c.root.join(target);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("kickoff.md"), "Go.\n").unwrap();
}

fn ready(c: &Campaign, lane: Option<Lane>) -> Vec<String> {
    let outcome = plan::next(&c.root, None, lane).unwrap();
    assert!(outcome.ok(), "{:?}", outcome.violations);
    outcome.fields["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["target"].as_str().unwrap().to_owned())
        .collect()
}

fn next_one(c: &Campaign, target: &str) -> Outcome {
    plan::next(&c.root, Some(&parse_target(target, true).unwrap()), None).unwrap()
}

#[test]
fn next_and_card_number_actions_with_the_same_commands() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    c.next_actions(&host);
    let output = |json: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cm"));
        command.arg("-C").arg(&c.root).arg("next");
        if json {
            command.arg("--json");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let json: serde_json::Value = serde_json::from_str(&output(true)).unwrap();
    let expected = [
        (
            "steps",
            0,
            "cm launch 01-a/u/LOCAL --worktree '<worktree-path>'",
        ),
        ("steps", 1, "cm launch 01-a/u/READY"),
        (
            "waiting",
            0,
            "cm amend 01-a/u/NO-KICKOFF --kickoff-file '<kickoff-file>'",
        ),
        ("waiting", 1, "cm next 01-a/u/WAIT"),
        ("tags", 0, "cm sync"),
        ("stalled", 0, "cm attempt 01-a/u/STALLED"),
        (
            "dirty",
            0,
            "cm attention --pr https://github.com/o/r/pull/1 --worker '<worker-session>' --coordinator '<coordinator-session>'",
        ),
        ("unblock_now", 0, "cm unblock 01-a/u/BLOCKED"),
        (
            "stale",
            0,
            "cm evidence 01-a/u/STALE --name '<fresh-evidence-name>' --body-file '<fresh-evidence-file>' --candidate 01-a/u/DIRTY --harness '01-a/u/READY@<harness-sha>'",
        ),
        (
            "watches",
            0,
            "cm watch 01-a/u/WATCH resolve 1 --evidence '<watch-evidence-file>'",
        ),
        ("printed", 0, "cm brief 01-a/u/DIRTY"),
        (
            "printed",
            1,
            "cm amend 01-a/u/NO-KICKOFF --kickoff-file '<kickoff-file>'",
        ),
    ];
    let text = output(false);
    let numbered: Vec<_> = text
        .lines()
        .filter(|line| {
            line.split_once(". ")
                .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
        })
        .collect();
    assert_eq!(numbered.len(), expected.len(), "{text}");
    // `cm next` prints each action it does not already list as a next, unblock or watch item.
    let actions = json["actionable"].as_array().unwrap();
    let kinds = |kind: &str| {
        actions
            .iter()
            .filter(|action| action["kind"] == kind)
            .map(|action| action["target"].as_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        kinds("launchable-not-launched"),
        ["01-a/u/READY", "01-a/u/LOCAL"]
    );
    assert_eq!(kinds("unblock-now"), ["01-a/u/BLOCKED"]);
    let printed: Vec<_> = actions
        .iter()
        .filter(|action| {
            !["launchable-not-launched", "unblock-now", "expired-watch"]
                .contains(&action["kind"].as_str().unwrap())
        })
        .collect();
    for (n, (field, index, command)) in expected.iter().enumerate() {
        let item = if *field == "printed" {
            printed[*index]
        } else {
            &json[*field][*index]
        };
        assert_eq!(item["command"], *command);
        assert!(numbered[n].starts_with(&format!("{}. ", n + 1)), "{text}");
        assert!(numbered[n].ends_with(&format!(" — `{command}`")), "{text}");
    }
    assert_eq!(json["steps"].as_array().unwrap().len(), 2);
    assert_eq!(json["waiting"].as_array().unwrap().len(), 2);
    assert!(numbered[7].contains("01-a/u/BLOCKED: epoch:WORKING holds"));
    assert!(numbered[9].contains("watch 01-a/u/WATCH#1 open: log:request completed"));
    let one = next_one(&c, "01-a/u/READY");
    assert_eq!(one.fields["steps"][0]["command"], expected[1].2);
    assert_eq!(
        one.lines,
        ["1. 01-a/u/READY (codex) is next — `cm launch 01-a/u/READY`"]
    );
    let refused = next_one(&c, "01-a/u/WAIT");
    assert_eq!(refused.fields["waiting"][0]["command"], expected[3].2);
    assert!(refused.lines[0].starts_with("1. waits 01-a/u/WAIT:"));

    let mut forge = FakeForge::default();
    let mut pull = open(&"a".repeat(40));
    pull.mergeable_state = Some(cm::forge::MergeableState::Dirty);
    forge
        .pulls
        .insert("https://github.com/o/r/pull/1".into(), pull);
    let synced = sync(&host, &forge, &c.root).unwrap();
    assert!(synced.ok(), "{:?}", synced.violations);
    let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
    for (title, lines) in [
        (
            "Next",
            vec![
                "1. `01-a/u/LOCAL` (pi) — `cm launch 01-a/u/LOCAL --worktree '<worktree-path>'`",
                "2. `01-a/u/READY` (codex) — `cm launch 01-a/u/READY`",
            ],
        ),
        (
            "Waiting",
            vec![
                "3. `01-a/u/NO-KICKOFF` waits on 01-a/u/NO-KICKOFF/kickoff.md (not written) — `cm amend 01-a/u/NO-KICKOFF --kickoff-file '<kickoff-file>'`",
                "4. `01-a/u/WAIT` waits on pr-open:01-a/u/READY (needs pr-open, is drafted) — `cm next 01-a/u/WAIT`",
            ],
        ),
        (
            "Blocked",
            vec![
                "5. `01-a/u/BLOCKED` blocked:until:epoch:WORKING since 2026-10-17T08:00:00Z; condition holds — `cm unblock 01-a/u/BLOCKED`",
            ],
        ),
    ] {
        let section = card
            .split_once(&format!("## {title}\n\n"))
            .unwrap()
            .1
            .split("\n## ")
            .next()
            .unwrap();
        assert_eq!(section.trim(), lines.join("\n"), "{card}");
    }
}

#[cfg(unix)]
#[test]
fn every_next_command_parses_with_the_cli() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    c.next_actions(&host);
    let next = plan::next_at(&c.root, None, None, at("2026-10-17T11:00:00Z").now).unwrap();
    let gh = support::FakeGh::new("exit 1\n");
    // Use an absent campaign so clap parses the command without applying it.
    for field in [
        "steps",
        "waiting",
        "tags",
        "stalled",
        "dirty",
        "unblock_now",
        "watches",
        "stale",
    ] {
        let items = next.fields[field].as_array().unwrap();
        assert!(!items.is_empty(), "{field}");
        for item in items {
            let command = item["command"].as_str().unwrap();
            let output = Command::new("sh")
                .args(["-c", &format!("set -- {command}; shift; exec \"$CM_TEST_BIN\" \"$@\" -C \"$CM_TEST_ROOT\" --json")])
                .env("CM_TEST_BIN", env!("CARGO_BIN_EXE_cm"))
                .env("CM_TEST_ROOT", c.root.parent().unwrap().join("absent"))
                .env("PATH", gh.path())
                .current_dir(&c.root)
                .output().unwrap();
            assert_eq!(output.status.code(), Some(1), "{command}: {output:?}");
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["ok"], false, "{command}");
        }
    }
}

#[test]
fn base_unblock_marker_prevents_a_repeat_notification() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    c.next_actions(&host);
    let dir = c.root.join("01-a/u");
    let mut unit = store::load_unit(&dir).unwrap();
    unit.steps.get_mut("BLOCKED").unwrap().track.since = cm::host::stamp(host.now);
    commands::write_unit(&dir, &unit).unwrap();
    let key = c.base_unblock_marker();
    let marker = c.root.join(".cm/unblock-notified.json");
    let before = fs::read(&marker).unwrap();
    let journal = fs::read(c.root.join("JOURNAL.md")).unwrap();
    let mut forge = FakeForge::default();
    forge.pulls.insert(
        "https://github.com/o/r/pull/1".into(),
        open(&"a".repeat(40)),
    );
    let out = sync(&host, &forge, &c.root).unwrap();
    assert!(out.ok(), "{:?}", out.violations);
    assert!(!out.fields.contains_key("journal"));
    assert_eq!(fs::read(c.root.join("JOURNAL.md")).unwrap(), journal);
    assert_eq!(fs::read(&marker).unwrap(), before);
    assert_eq!(
        plan::next_at(&c.root, None, None, host.now).unwrap().fields["unblock_now"][0]["command"],
        "cm unblock 01-a/u/BLOCKED"
    );
    fs::remove_file(&marker).unwrap();
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(
        store::read_json::<BTreeSet<String>>(&marker).unwrap(),
        BTreeSet::from([key])
    );
}

#[cfg(unix)]
#[test]
fn stale_commands_renew_with_named_revision_inputs() {
    let host = at("2026-10-17T08:00:00Z");
    for (candidate_open, harness_open, candidate_split, harness_split, revisions) in [
        (
            true,
            true,
            false,
            false,
            "--candidate 01-a/u/DIRTY --harness 01-a/u/READY",
        ),
        (
            false,
            true,
            false,
            false,
            "--candidate '01-a/u/DIRTY@<candidate-sha>' --harness 01-a/u/READY",
        ),
        (
            true,
            false,
            false,
            false,
            "--candidate 01-a/u/DIRTY --harness '01-a/u/READY@<harness-sha>'",
        ),
        (
            false,
            false,
            false,
            false,
            "--candidate '01-a/u/DIRTY@<candidate-sha>' --harness '01-a/u/READY@<harness-sha>'",
        ),
        (
            true,
            false,
            true,
            false,
            "--candidate '01-a/u/DIRTY#<candidate-part>@<candidate-sha>' --harness '01-a/u/READY@<harness-sha>'",
        ),
        (
            true,
            true,
            false,
            true,
            "--candidate 01-a/u/DIRTY --harness '01-a/u/READY#<harness-part>@<harness-sha>'",
        ),
        (
            true,
            true,
            true,
            true,
            "--candidate '01-a/u/DIRTY#<candidate-part>@<candidate-sha>' --harness '01-a/u/READY#<harness-part>@<harness-sha>'",
        ),
    ] {
        let c = campaign(&host);
        c.next_actions(&host);
        c.stale_revision_inputs(
            &host,
            candidate_open,
            harness_open,
            candidate_split,
            harness_split,
        );
        let next = plan::next_at(&c.root, None, None, host.now).unwrap();
        let command = next.fields["stale"][0]["command"].as_str().unwrap();
        assert_eq!(
            command,
            format!(
                "cm evidence 01-a/u/STALE --name '<fresh-evidence-name>' --body-file '<fresh-evidence-file>' {revisions}"
            )
        );
        let command = command
            .replace("<fresh-evidence-name>", "renewed")
            .replace("<fresh-evidence-file>", "01-a/u/STALE/kickoff.md")
            .replace("<candidate-sha>", &"a".repeat(40))
            .replace("<harness-sha>", &"c".repeat(40))
            .replace("<candidate-part>", "core")
            .replace("<harness-part>", "core");
        let renewed = c.run_next_command(&command);
        assert_eq!(renewed["ok"], true);
        assert_eq!(
            renewed["candidate"],
            format!(
                "01-a/u/DIRTY{}@{}",
                if candidate_split { "#core" } else { "" },
                "a".repeat(40)
            )
        );
        assert_eq!(
            renewed["harness"],
            format!(
                "01-a/u/READY{}@{}",
                if harness_split { "#core" } else { "" },
                "c".repeat(40)
            )
        );
        assert_eq!(
            plan::next_at(&c.root, None, None, host.now).unwrap().fields["stale"],
            serde_json::json!([])
        );
    }
}

#[test]
fn paused_or_wrong_lane_steps_without_wait_reasons_print_no_wait_item() {
    let host = at("2026-10-17T08:00:00Z");
    for (paused, targeted, lane) in [
        (true, false, None),
        (true, true, None),
        (false, true, Some(Lane::Codex)),
    ] {
        let c = campaign(&host);
        assert!(declare(&host, &c, "01-a/u/READY", Lane::Pi, &[]).ok());
        kickoff(&c, "01-a/u/READY");
        if paused {
            let path = c.root.join("LIMITS.toml");
            fs::write(
                &path,
                fs::read_to_string(&path)
                    .unwrap()
                    .replace("paused = false", "paused = true"),
            )
            .unwrap();
        }
        let target = targeted.then(|| parse_target("01-a/u/READY", true).unwrap());
        let next = plan::next_at(&c.root, target.as_ref(), lane, host.now).unwrap();
        assert!(
            next.lines.iter().all(|line| !line.contains("waits ")),
            "{:?}",
            next.lines
        );
        assert_eq!(next.fields["waiting"][0]["waits_on"], serde_json::json!([]));
    }
}

#[test]
fn card_rechecks_unmet_until_blocks_and_unblocks_satisfied_or_free_text_blocks() {
    let host = at("2026-10-17T08:00:00Z");
    for (reason, queue, command) in [
        (
            "until:owner-queue:1",
            "# Owner queue\n\n## 1. Decision\n",
            "cm next",
        ),
        (
            "until:owner-queue:1",
            "# Owner queue\n",
            "cm unblock 01-a/u/park",
        ),
        (
            "waiting-owner",
            "# Owner queue\n",
            "cm unblock 01-a/u/park --evidence '<unblock-evidence-file>'",
        ),
    ] {
        let c = campaign(&host);
        assert!(declare(&host, &c, "01-a/u/park", Lane::Codex, &[]).ok());
        // A block names an open item; the case's queue then shows it open or answered.
        fs::write(
            c.root.join("OWNER-QUEUE.md"),
            "# Owner queue\n\n## 1. Decision\n",
        )
        .unwrap();
        assert!(
            advance(
                &host,
                &c,
                "01-a/u/park",
                &format!("blocked:{reason}"),
                Evidence::default()
            )
            .ok()
        );
        fs::write(c.root.join("OWNER-QUEUE.md"), queue).unwrap();
        let units = plan::load_units(&c.root).unwrap();
        let card = cm::render::card(
            &c.root,
            host.now,
            "campaign",
            &units,
            &plan::summary(&c.root, &units),
        );
        let blocked = card
            .split_once("## Blocked\n\n")
            .unwrap()
            .1
            .split("\n## ")
            .next()
            .unwrap();
        assert!(
            blocked.trim().ends_with(&format!(" — `{command}`")),
            "{card}"
        );
        #[cfg(unix)]
        if command == "cm next" {
            let printed = blocked
                .trim()
                .rsplit_once(" — `")
                .unwrap()
                .1
                .strip_suffix('`')
                .unwrap();
            assert_eq!(
                c.run_next_command(printed)["unblock_now"],
                serde_json::json!([])
            );
            fs::write(c.root.join("OWNER-QUEUE.md"), "# Owner queue\n").unwrap();
            let next = c.run_next_command(printed);
            assert_eq!(next["unblock_now"][0]["target"], "01-a/u/park");
            assert_eq!(next["unblock_now"][0]["command"], "cm unblock 01-a/u/park");
        }
    }
}

#[cfg(unix)]
#[test]
fn ready_owner_commands_finish_with_named_evidence() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/owner", Lane::Owner, &[]).ok());
    kickoff(&c, "01-a/u/owner");
    let next = next_one(&c, "01-a/u/owner");
    let command = next.fields["steps"][0]["command"].as_str().unwrap();
    assert_eq!(
        command,
        "cm advance 01-a/u/owner done --evidence '<owner-evidence-file>'"
    );
    assert_eq!(
        next.lines,
        [format!("1. 01-a/u/owner (owner) is next — `{command}`")]
    );
    let units = plan::load_units(&c.root).unwrap();
    let card = cm::render::card(
        &c.root,
        host.now,
        "campaign",
        &units,
        &plan::summary(&c.root, &units),
    );
    assert!(
        card.contains(&format!("1. `01-a/u/owner` (owner) — `{command}`")),
        "{card}"
    );
    assert_eq!(
        c.run_next_command(&command.replace("<owner-evidence-file>", "01-a/u/owner/kickoff.md"))["ok"],
        true
    );
    assert_eq!(state(&c, "01-a/u/owner"), Phase::Done);
}

#[cfg(unix)]
fn advance(host: &Fake, c: &Campaign, target: &str, to: &str, evidence: Evidence) -> Outcome {
    commands::advance(
        host,
        &c.root,
        &parse_target(target, false).unwrap(),
        &to.parse().unwrap(),
        &evidence,
        None,
        None,
    )
    .unwrap()
}

fn state(c: &Campaign, target: &str) -> Phase {
    let (unit, step) = target.rsplit_once('/').unwrap();
    store::load_unit(&c.root.join(unit)).unwrap().steps[step]
        .track
        .state
        .clone()
}

fn open_pr(host: &Fake, c: &Campaign, target: &str, pr: &str) {
    let worktree = c.root.parent().unwrap().join("wt");
    if !worktree.exists() {
        fs::create_dir_all(&worktree).unwrap();
        git(&worktree, &["init", "-q"]);
    }
    let launched = commands::launch(
        host,
        &c.root,
        &parse_target(target, true).unwrap(),
        Some(&worktree),
    )
    .unwrap();
    assert!(launched.ok(), "{:?}", launched.violations);
    git(&worktree, &["commit", "-q", "--allow-empty", "-m", target]);
    let head = git(&worktree, &["rev-parse", "HEAD"]);
    let evidence = Evidence {
        pr: Some(pr.into()),
        sha: Some(head),
        ..Evidence::default()
    };
    let moved = advance(host, c, target, "pr-open", evidence);
    assert!(moved.ok(), "{:?}", moved.violations);
}

#[test]
fn ready_owner_rollouts_offer_launch_in_next_and_card() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/rollout";
    assert!(declare_work(&host, &c, step, Lane::Owner, &[], Work::Rollout).ok());
    kickoff(&c, step);
    let command = format!("cm launch {step}");
    let next = next_one(&c, step);
    assert_eq!(next.fields["steps"][0]["command"], command);
    assert_eq!(
        next.lines,
        [format!("1. {step} (owner) is next — `{command}`")]
    );
    let all = plan::next(&c.root, None, None).unwrap();
    assert_eq!(all.fields["steps"][0]["command"], command);
    assert_eq!(all.lines, [format!("1. next {step} (owner) — `{command}`")]);
    let units = plan::load_units(&c.root).unwrap();
    let card = cm::render::card(
        &c.root,
        host.now,
        "campaign",
        &units,
        &plan::summary(&c.root, &units),
    );
    assert!(
        card.contains(&format!("1. `{step}` (owner) — `{command}`")),
        "{card}"
    );
    assert_eq!(c.run_next_command(&command)["ok"], true);
    assert_eq!(state(&c, step), Phase::Launched);
}

#[test]
fn next_hands_out_only_steps_whose_after_is_met() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    let refused = declare(
        &host,
        &c,
        "01-a/u/S3",
        Lane::Codex,
        &["S2", "tag:dekopon@1.0.0"],
    );
    assert_eq!(rules(&refused), vec!["after-unknown", "after-unknown"]);
    assert!(declare(&host, &c, "01-a/u/S2", Lane::Codex, &["S1"]).ok());
    assert!(declare(&host, &c, "01-a/u/S2b", Lane::Pi, &["pr-open:S1"]).ok());
    let bad = declare(&host, &c, "01-a/u/S4", Lane::Pi, &["S1 S2"]);
    assert_eq!(rules(&bad), vec!["after-parse"]);
    for step in ["S1", "S2", "S2b"] {
        kickoff(&c, &format!("01-a/u/{step}"));
    }
    assert_eq!(ready(&c, None), vec!["01-a/u/S1"]);

    let out_of_order = next_one(&c, "01-a/u/S2");
    assert_eq!(rules(&out_of_order), vec!["after-unmet"]);
    assert!(
        out_of_order.violations[0]
            .message
            .contains("01-a/u/S1 (needs merged, is drafted)"),
        "{:?}",
        out_of_order.violations
    );
    let wt = c.root.parent().unwrap().join("wt");
    fs::create_dir_all(&wt).unwrap();
    git(&wt, &["init", "-q"]);
    let launch = commands::launch(
        &host,
        &c.root,
        &parse_target("01-a/u/S2", true).unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(rules(&launch), vec!["after-unmet"]);
    assert_eq!(state(&c, "01-a/u/S2"), Phase::Drafted);

    assert!(next_one(&c, "01-a/u/S1").ok());
    open_pr(&host, &c, "01-a/u/S1", "https://github.com/o/r/pull/1");
    assert_eq!(ready(&c, None), vec!["01-a/u/S2b"]);
    assert_eq!(ready(&c, Some(Lane::Codex)), Vec::<String>::new());
    assert_eq!(rules(&next_one(&c, "01-a/u/S1")), vec!["next-state"]);

    let sha = git(&wt, &["rev-parse", "HEAD"]);
    let merged = advance(
        &host,
        &c,
        "01-a/u/S1",
        "merged",
        Evidence {
            sha: Some(sha),
            ..Evidence::default()
        },
    );
    assert!(merged.ok(), "{:?}", merged.violations);
    assert_eq!(ready(&c, Some(Lane::Codex)), vec!["01-a/u/S2"]);
    let codex = commands::launch(
        &host,
        &c.root,
        &parse_target("01-a/u/S2", true).unwrap(),
        None,
    )
    .unwrap();
    assert!(codex.ok(), "{:?}", codex.violations);
    assert_eq!(codex.fields["lane"], "codex");
    assert!(codex.fields["launch"].is_null());
    let pi = commands::launch(
        &host,
        &c.root,
        &parse_target("01-a/u/S2b", true).unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(rules(&pi), vec!["worktree-missing"]);

    let state_md = fs::read_to_string(c.root.join("01-a/u/STATE.md")).unwrap();
    assert!(state_md.contains("## Order\n"), "{state_md}");
    assert!(
        state_md.contains("| S2b | pi | pr-open:01-a/u/S1 |"),
        "{state_md}"
    );
    let again = declare(&host, &c, "01-a/u/S2", Lane::Codex, &["S1"]);
    assert!(again.ok());
    let changed = declare(&host, &c, "01-a/u/S2", Lane::Pi, &["S1"]);
    assert_eq!(rules(&changed), vec!["step-declared"]);
    let lint = lint(&c.root).unwrap();
    assert!(lint.ok(), "{:#?}", lint.violations);
}

#[test]
fn pin_gate_follows_the_recorded_head_and_round_trips() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let source = "01-a/u/S1";
    let dependent = "01-a/u/S2";
    let head = "abcdef0123456789abcdef0123456789abcdef01";
    assert!(declare(&host, &c, source, Lane::Codex, &[]).ok());
    assert!(declare(&host, &c, dependent, Lane::Codex, &["pin:S1@ABCDEF0"]).ok());
    kickoff(&c, dependent);
    assert!(ready(&c, None).is_empty());

    let path = store::state_path(&c.root.join("01-a/u"));
    let stored: serde_json::Value = store::read_json(&path).unwrap();
    assert_eq!(stored["schema"], cm::state::SCHEMA);
    let not_recorded = next_one(&c, dependent);
    assert_eq!(
        not_recorded.fields["waiting"][0]["waits_on"],
        serde_json::json!(["pin:01-a/u/S1@abcdef0 (head not recorded)"])
    );
    assert_eq!(
        stored["steps"]["S2"]["after"],
        serde_json::json!(["pin:01-a/u/S1@abcdef0"])
    );
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["S2"].after,
        vec![cm::state::After::Pin(cm::state::Revision {
            step: source.into(),
            sha: "abcdef0".into(),
        })]
    );

    c.recorded_head(source, Phase::PrOpen, head);
    assert_eq!(ready(&c, None), [dependent]);
    let next = next_one(&c, dependent);
    assert_eq!(next.fields["steps"][0]["after"][0]["met"], true);

    let moved = "b".repeat(40);
    c.recorded_head(source, Phase::PrOpen, &moved);
    let next = next_one(&c, dependent);
    assert_eq!(rules(&next), ["after-unmet"]);
    assert_eq!(next.fields["steps"], serde_json::json!([]));
    assert_eq!(next.fields["waiting"][0]["target"], dependent);
    assert_eq!(next.fields["waiting"][0]["command"], "cm next 01-a/u/S2");
    let stale = format!("pin:01-a/u/S1@abcdef0 (stale pin; recorded head {moved})");
    assert_eq!(
        next.fields["waiting"][0]["waits_on"],
        serde_json::json!([stale])
    );
    assert_eq!(
        next.lines,
        [format!(
            "1. waits {dependent}: {stale} — `cm next {dependent}`"
        )]
    );
    let all = plan::next(&c.root, None, None).unwrap();
    assert_eq!(all.fields["steps"], serde_json::json!([]));
    assert_eq!(all.fields["waiting"][0]["target"], dependent);
    assert_eq!(
        rules(
            &commands::launch(
                &host,
                &c.root,
                &parse_target(dependent, true).unwrap(),
                None
            )
            .unwrap()
        ),
        ["after-unmet"]
    );
}

#[test]
fn pin_gate_uses_the_latest_synced_head() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let source = "01-a/u/S1";
    let dependent = "02-b/v/S2";
    let head = "a".repeat(40);
    assert!(declare(&host, &c, source, Lane::Codex, &[]).ok());
    c.recorded_head(source, Phase::PrOpen, &head);
    assert!(
        declare(
            &host,
            &c,
            dependent,
            Lane::Codex,
            &[&format!("pin:{source}@{head}")]
        )
        .ok()
    );
    kickoff(&c, dependent);
    assert_eq!(ready(&c, None), [dependent]);
    let moved = "b".repeat(40);
    c.observed_head(source, Some(&moved));
    let next = next_one(&c, dependent);
    assert_eq!(rules(&next), ["after-unmet"]);
    assert_eq!(
        next.fields["waiting"][0]["after"][0]["evidence"]["sha"],
        moved
    );
    assert_eq!(next.fields["waiting"][0]["command"], "cm next 02-b/v/S2");
    assert_eq!(
        store::load_unit(&c.root.join("01-a/u")).unwrap().steps["S1"]
            .track
            .evidence
            .sha
            .as_deref(),
        Some(head.as_str())
    );
    c.observed_head(source, None);
    let unknown = next_one(&c, dependent);
    assert_eq!(unknown.fields["steps"], serde_json::json!([]));
    assert_eq!(
        unknown.fields["waiting"][0]["after"][0]["evidence"]["sha"],
        serde_json::Value::Null
    );
    c.observed_head(source, Some(&head));
    assert_eq!(ready(&c, None), [dependent]);
}

#[test]
fn pin_gate_does_not_revive_a_discarded_or_superseded_head() {
    let host = at("2026-10-17T08:00:00Z");
    for phase in ["blocked:owner", "superseded"] {
        let c = campaign(&host);
        let source = "01-a/u/S1";
        let dependent = "01-a/u/S2";
        let opening = "a".repeat(40);
        let moved = "b".repeat(40);
        assert!(declare(&host, &c, source, Lane::Pi, &[]).ok());
        c.recorded_head(source, Phase::PrOpen, &opening);
        assert!(declare(&host, &c, dependent, Lane::Codex, &["pin:S1@aaaaaaa"]).ok());
        kickoff(&c, dependent);
        assert_eq!(ready(&c, None), [dependent]);
        c.observed_head(source, Some(&moved));
        kickoff(&c, source);
        let evidence = c.root.join(source).join("kickoff.md");
        let moved_state = commands::advance(
            &host,
            &c.root,
            &parse_target(source, true).unwrap(),
            &phase.parse().unwrap(),
            &Evidence::default(),
            (phase == "superseded").then_some(evidence.as_path()),
            None,
        )
        .unwrap();
        assert!(moved_state.ok(), "{:?}", moved_state.violations);
        assert!(sync(&host, &FakeForge::default(), &c.root).unwrap().ok());
        let observed: BTreeMap<String, plan::Observed> =
            store::read_json(&plan::pulls_path(&c.root)).unwrap();
        assert!(observed.is_empty());
        let next = next_one(&c, dependent);
        assert_eq!(rules(&next), ["after-unmet"], "{phase}");
        assert_eq!(next.fields["steps"], serde_json::json!([]));
        assert_eq!(next.fields["waiting"][0]["after"][0]["met"], false);
    }
}

#[test]
fn pin_gate_warns_after_launch_and_keeps_the_latest_head_without_its_cache() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let source = "01-a/u/S1";
    let dependent = "01-a/u/S2";
    let opening = "a".repeat(40);
    let moved = "b".repeat(40);
    assert!(declare(&host, &c, source, Lane::Pi, &[]).ok());
    c.recorded_head(source, Phase::PrOpen, &opening);
    assert!(declare(&host, &c, dependent, Lane::Codex, &["pin:S1@aaaaaaa"]).ok());
    kickoff(&c, dependent);
    assert!(
        commands::launch(
            &host,
            &c.root,
            &parse_target(dependent, true).unwrap(),
            None
        )
        .unwrap()
        .ok()
    );
    let mut forge = FakeForge::default();
    forge
        .pulls
        .insert("https://github.com/o/r/pull/1".into(), open(&moved));
    let synced = sync(&host, &forge, &c.root).unwrap();
    assert!(synced.ok());
    assert_eq!(synced.fields["moves"], serde_json::json!([]));
    assert!(synced.fields["journal"].is_string());
    let stale = format!("pin:01-a/u/S1@aaaaaaa (stale pin; recorded head {moved})");
    let next = next_one(&c, dependent);
    assert_eq!(rules(&next), ["after-unmet"]);
    assert_eq!(next.fields["steps"], serde_json::json!([]));
    assert_eq!(
        next.fields["waiting"][0]["waits_on"],
        serde_json::json!([stale])
    );
    assert_eq!(next.fields["waiting"][0]["command"], "cm next 01-a/u/S2");
    let all = plan::next(&c.root, None, None).unwrap();
    assert_eq!(all.fields["waiting"][0]["target"], dependent);
    let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
    assert!(
        card.lines().any(
            |line| line == format!("1. `{dependent}` waits on {stale} — `cm next {dependent}`")
        ),
        "{card}"
    );
    let linted = lint(&c.root).unwrap();
    assert!(linted.ok(), "{:?}", linted.violations);
    assert!(
        linted.fields["warnings"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(format!(
                "pin-unmet: {dependent}: {stale}; recheck with `cm next {dependent}`"
            )))
    );
    fs::remove_file(plan::pulls_path(&c.root)).unwrap();
    let next = next_one(&c, dependent);
    assert_eq!(
        next.fields["waiting"][0]["after"][0]["evidence"]["sha"],
        moved
    );
    assert_eq!(next.fields["waiting"][0]["after"][0]["met"], false);
    forge
        .pulls
        .get_mut("https://github.com/o/r/pull/1")
        .unwrap()
        .head = None;
    let headless = sync(&host, &forge, &c.root).unwrap();
    assert!(headless.ok());
    assert!(headless.fields.get("journal").is_none());
    assert_eq!(
        store::load_unit(&c.root.join("01-a/u")).unwrap().steps["S1"]
            .track
            .evidence
            .sha
            .as_deref(),
        Some(moved.as_str())
    );
}

#[test]
fn pin_gate_warnings_stop_after_the_dependent_merges() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let source = "01-a/u/S1";
    let dependent = "01-a/u/S2";
    let opening = "a".repeat(40);
    let merge_sha = "b".repeat(40);
    assert!(declare(&host, &c, source, Lane::Pi, &[]).ok());
    c.recorded_head(source, Phase::PrOpen, &opening);
    assert!(declare(&host, &c, dependent, Lane::Pi, &["pin:S1@aaaaaaa"]).ok());
    kickoff(&c, dependent);
    open_pr(&host, &c, dependent, "https://github.com/o/r/pull/2");
    let dependent_head = store::load_unit(&c.root.join("01-a/u")).unwrap().steps["S2"]
        .track
        .evidence
        .sha
        .clone()
        .unwrap();
    let mut forge = FakeForge::default();
    forge.pulls.insert(
        "https://github.com/o/r/pull/1".into(),
        Pull {
            state: PullState::Merged,
            merge_commit: Some(CommitSha::new(&merge_sha)),
            ..open(&opening)
        },
    );
    forge.pulls.insert(
        "https://github.com/o/r/pull/2".into(),
        open(&dependent_head),
    );
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(state(&c, source), Phase::Merged);
    let next = next_one(&c, dependent);
    assert_eq!(next.fields["steps"], serde_json::json!([]));
    assert_eq!(
        next.fields["waiting"][0]["after"][0]["evidence"]["sha"],
        merge_sha
    );
    assert_eq!(next.fields["waiting"][0]["after"][0]["met"], false);
    let assert_quiet = |phase: Phase| {
        assert_eq!(state(&c, dependent), phase);
        let next = plan::next(&c.root, None, None).unwrap();
        assert_eq!(next.fields["waiting"], serde_json::json!([]), "{phase}");
        let named = next_one(&c, dependent);
        assert_eq!(rules(&named), ["next-state"], "{phase}");
        assert!(named.fields.get("waiting").is_none());
        let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
        assert!(!card.contains("stale pin"), "{phase}: {card}");
        assert_eq!(
            lint(&c.root).unwrap().fields["warnings"],
            serde_json::json!([]),
            "{phase}"
        );
    };
    assert!(
        advance(
            &host,
            &c,
            dependent,
            "merged",
            Evidence {
                sha: Some(dependent_head.clone()),
                ..Evidence::default()
            }
        )
        .ok()
    );
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_quiet(Phase::Merged);

    let release = "00-release/r/1.0.0";
    assert!(declare_release(&host, &c, release, "o/r", "v{version}").ok());
    kickoff(&c, release);
    let prep = "https://github.com/o/r/pull/3";
    open_pr(&host, &c, release, prep);
    forge.pulls.insert(prep.into(), merged("prep"));
    forge.tags.insert(
        ("o/r".into(), "v1.0.0".into()),
        ["prep".into(), dependent_head].into(),
    );
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_quiet(Phase::Released);
    assert!(
        advance(
            &host,
            &c,
            release,
            "deployed",
            Evidence {
                digest: Some(format!("sha256:{}", "d".repeat(64))),
                ..Evidence::default()
            }
        )
        .ok()
    );
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_quiet(Phase::Deployed);
}

#[test]
fn invalid_pin_shas_are_refused_before_init_or_amend_writes() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Codex, &[]).ok());
    assert!(declare(&host, &c, "01-a/u/S2", Lane::Codex, &[]).ok());
    for pin in [
        "pin:S1",
        "pin:S1@",
        "pin:S1@abcdef",
        "pin:S1@ghijklm",
        "pin:S1@abcdef0123456789abcdef0123456789abcdef01234",
    ] {
        let before = c.files();
        let init = declare(&host, &c, "01-a/u/S3", Lane::Codex, &[pin]);
        assert_eq!(rules(&init), ["after-parse"], "{pin}");
        let amend = commands::amend(
            &host,
            &c.root,
            &parse_target("01-a/u/S2", true).unwrap(),
            &commands::Amendment {
                after: vec![pin.into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rules(&amend), ["after-parse"], "{pin}");
        assert_eq!(c.files(), before);
    }
    for pin in ["pin:unknown@abcdef0", "pin:S3@abcdef0"] {
        assert_eq!(
            rules(&declare(&host, &c, "01-a/u/S3", Lane::Codex, &[pin])),
            ["after-unknown"]
        );
    }
    let target = parse_target("01-a/u/S2", true).unwrap();
    let amendment = |after, drop_after| {
        commands::amend(
            &host,
            &c.root,
            &target,
            &commands::Amendment {
                after,
                drop_after,
                ..Default::default()
            },
        )
        .unwrap()
    };
    assert!(amendment(vec!["pin:S1@abcdef0".into()], vec![]).ok());
    assert!(amendment(vec![], vec!["pin:S1@ABCDEF0".into()]).ok());
    assert!(
        store::load_unit(&c.root.join("01-a/u")).unwrap().steps["S2"]
            .after
            .is_empty()
    );
}

#[test]
fn a_kickoff_less_or_paused_step_is_not_next() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Owner, &[]).ok());
    assert_eq!(ready(&c, None), Vec::<String>::new());
    assert_eq!(rules(&next_one(&c, "01-a/u/S1")), vec!["packet-kickoff"]);
    kickoff(&c, "01-a/u/S1");
    assert_eq!(ready(&c, None), vec!["01-a/u/S1"]);
    let limits = fs::read_to_string(c.root.join("LIMITS.toml"))
        .unwrap()
        .replace("paused = false", "paused = true");
    fs::write(c.root.join("LIMITS.toml"), limits).unwrap();
    assert_eq!(ready(&c, None), Vec::<String>::new());
    assert_eq!(rules(&next_one(&c, "01-a/u/S1")), vec!["limits-paused"]);
}

#[test]
fn release_steps_name_increasing_versions_and_their_tags() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert_eq!(
        rules(&declare(
            &host,
            &c,
            "00-release/dekopon/v1.0.0",
            Lane::Pi,
            &[]
        )),
        vec!["release-version"]
    );
    assert!(declare(&host, &c, "00-release/dekopon/0.49.0", Lane::Pi, &[]).ok());
    assert_eq!(
        rules(&declare(
            &host,
            &c,
            "00-release/dekopon/0.48.9",
            Lane::Pi,
            &[]
        )),
        vec!["release-version"]
    );
    assert!(declare(&host, &c, "00-release/dekopon/0.50.0", Lane::Pi, &[]).ok());
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Codex, &["tag:dekopon@0.49.0"]).ok());
    assert!(
        declare(
            &host,
            &c,
            "01-a/u/S2",
            Lane::Codex,
            &["deployed:dekopon@0.49.0"]
        )
        .ok()
    );
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["S2"].after[0].target(),
        "00-release/dekopon/0.49.0"
    );
    let lint = lint(&c.root).unwrap();
    assert!(lint.ok(), "{:#?}", lint.violations);
}

fn merged(sha: &str) -> Pull {
    Pull {
        state: PullState::Merged,
        merge_commit: Some(CommitSha::new(sha)),
        merged_at: None,
        head: None,
        head_ref: None,
        head_repo: None,
        base: None,
        mergeable_state: None,
    }
}

#[test]
fn sync_moves_steps_from_github_state_and_renders_the_card() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let feature = "https://github.com/dekopon-agents/dekopon/pull/600";
    let prep = "https://github.com/dekopon-agents/dekopon/pull/601";
    let closed = "https://github.com/dekopon-agents/dekopon/pull/602";
    let flaky = "https://github.com/dekopon-agents/other/pull/1";
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    assert!(declare(&host, &c, "01-a/u/S9", Lane::Pi, &[]).ok());
    assert!(declare(&host, &c, "02-b/v/S1", Lane::Pi, &[]).ok());
    assert!(
        declare(
            &host,
            &c,
            "00-release/dekopon/0.49.0",
            Lane::Pi,
            &["01-a/u/S1"]
        )
        .ok()
    );
    assert!(
        declare(
            &host,
            &c,
            "03-c/w/S1",
            Lane::Codex,
            &["deployed:dekopon@0.49.0"]
        )
        .ok()
    );
    for target in [
        "01-a/u/S1",
        "01-a/u/S9",
        "02-b/v/S1",
        "00-release/dekopon/0.49.0",
        "03-c/w/S1",
    ] {
        kickoff(&c, target);
    }
    open_pr(&host, &c, "01-a/u/S1", feature);
    open_pr(&host, &c, "01-a/u/S9", closed);
    open_pr(&host, &c, "02-b/v/S1", flaky);

    let mut forge = FakeForge::default();
    forge.pulls.insert(feature.into(), merged("aaa1"));
    forge.pulls.insert(
        closed.into(),
        Pull {
            state: PullState::Closed,
            merge_commit: None,
            merged_at: None,
            head: None,
            head_ref: None,
            head_repo: None,
            base: None,
            mergeable_state: None,
        },
    );
    forge.broken.insert(flaky.into());
    let later = at("2026-10-17T09:05:00Z");
    let first = sync(&later, &forge, &c.root).unwrap();
    assert_eq!(rules(&first), vec!["pr-closed", "sync-unknown"]);
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Merged);
    assert_eq!(state(&c, "01-a/u/S9"), Phase::PrOpen);
    let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
    assert_eq!(card.lines().next(), Some("# campaign card"), "no run stamp");
    assert!(
        card.contains("1. `00-release/dekopon/0.49.0` (pi) — `cm launch 00-release/dekopon/0.49.0 --worktree '<worktree-path>'`"),
        "{card}"
    );
    assert!(!card.contains("Moved this run"), "{card}");
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(journal.contains("## 2026-10-17T09:05Z — cm sync: 1 move(s) from GitHub\n"));
    assert!(journal.contains("- 01-a/u/S1: pr-open → merged (sha aaa1)\n"));

    let next = plan::next(&c.root, None, None).unwrap();
    assert_eq!(
        next.fields["steps"][0]["target"],
        "00-release/dekopon/0.49.0"
    );
    open_pr(&host, &c, "00-release/dekopon/0.49.0", prep);
    forge.pulls.insert(prep.into(), merged("bbb2"));
    let quiet = sync(&later, &FakeForge::default(), &c.root).unwrap();
    assert_eq!(
        rules(&quiet),
        vec!["sync-unknown", "sync-unknown", "sync-unknown"]
    );
    let tagless = sync(&later, &forge, &c.root).unwrap();
    assert_eq!(rules(&tagless), vec!["pr-closed", "sync-unknown"]);
    assert_eq!(state(&c, "00-release/dekopon/0.49.0"), Phase::Merged);
    let next = plan::next(&c.root, None, None).unwrap();
    assert_eq!(next.fields["tags"][0]["version"], "0.49.0");
    assert_eq!(next.fields["tags"][0]["sha"], "bbb2");
    assert_eq!(next.fields["tags"][0]["repo"], "dekopon-agents/dekopon");

    forge.tags.insert(
        ("dekopon-agents/dekopon".into(), "v0.49.0".into()),
        ["aaa1".to_owned(), "bbb2".to_owned()].into(),
    );
    let tagged = sync(&later, &forge, &c.root).unwrap();
    assert_eq!(rules(&tagged), vec!["pr-closed", "sync-unknown"]);
    assert_eq!(state(&c, "00-release/dekopon/0.49.0"), Phase::Released);
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Released);
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["S1"].track.evidence.tag.as_deref(),
        Some("v0.49.0")
    );
    assert_eq!(rules(&next_one(&c, "03-c/w/S1")), vec!["after-unmet"]);

    let digest = format!("sha256:{}", "c".repeat(64));
    let deployed = advance(
        &host,
        &c,
        "00-release/dekopon/0.49.0",
        "deployed",
        Evidence {
            digest: Some(digest.clone()),
            ..Evidence::default()
        },
    );
    assert!(deployed.ok(), "{:?}", deployed.violations);
    let calls = *forge.calls.lock().unwrap();
    sync(&later, &forge, &c.root).unwrap();
    assert_eq!(
        *forge.calls.lock().unwrap(),
        calls + 2,
        "one read per open PR"
    );
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Deployed);
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["S1"].track.evidence.digest.as_deref(),
        Some(digest.as_str())
    );
    assert!(next_one(&c, "03-c/w/S1").ok());
    let lint = lint(&c.root).unwrap();
    assert!(lint.ok(), "{:#?}", lint.violations);
}

#[test]
fn a_release_tag_must_name_its_version() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(
        declare_release(
            &host,
            &c,
            "00-release/cm/0.3.0",
            "dekopon-agents/cm",
            "cm-{version}"
        )
        .ok()
    );
    kickoff(&c, "00-release/cm/0.3.0");
    open_pr(
        &host,
        &c,
        "00-release/cm/0.3.0",
        "https://github.com/dekopon-agents/cm/pull/19",
    );
    let wt = c.root.parent().unwrap().join("wt");
    let sha = git(&wt, &["rev-parse", "HEAD"]);
    assert!(
        advance(
            &host,
            &c,
            "00-release/cm/0.3.0",
            "merged",
            Evidence {
                sha: Some(sha),
                ..Evidence::default()
            }
        )
        .ok()
    );
    git(&wt, &["tag", "cm-0.2.9"]);
    git(&wt, &["tag", "cm-0.3.0"]);
    git(&wt, &["tag", "v0.3.0"]);
    for wrong in ["cm-0.2.9", "v0.3.0"] {
        let wrong = advance(
            &host,
            &c,
            "00-release/cm/0.3.0",
            "released",
            Evidence {
                tag: Some(wrong.into()),
                ..Evidence::default()
            },
        );
        assert_eq!(rules(&wrong), vec!["release-tag"]);
    }
    let right = advance(
        &host,
        &c,
        "00-release/cm/0.3.0",
        "released",
        Evidence {
            tag: Some("cm-0.3.0".into()),
            ..Evidence::default()
        },
    );
    assert!(right.ok(), "{:?}", right.violations);
}

const EPOCH_MD: &str = "---\nepoch: d\nstatus: OPEN\nplanning_started_at: null\nworking_started_at: null\nclosed_at: null\nskill_revision: a461b854\napproved_plan_revision: null\nideas: [IDEA-0001]\n---\n\n# D\n";

#[test]
fn epoch_moves_one_status_at_a_time_and_refuses_null_pins() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let path = c.root.join("EPOCH.md");
    assert_eq!(
        rules(&epoch::epoch(&host, &c.root, Status::Planning, None, None).unwrap()),
        vec!["epoch-missing"]
    );
    fs::write(
        &path,
        EPOCH_MD.replace("skill_revision: a461b854", "skill_revision: null"),
    )
    .unwrap();
    assert_eq!(
        rules(&epoch::epoch(&host, &c.root, Status::Planning, None, None).unwrap()),
        vec!["epoch-pin"]
    );
    assert_eq!(
        rules(&epoch::epoch(&host, &c.root, Status::Working, Some("abc"), Some("def")).unwrap()),
        vec!["epoch-status"]
    );
    assert_eq!(
        rules(&epoch::epoch(&host, &c.root, Status::Planning, Some("x: y"), None).unwrap()),
        vec!["epoch-pin"]
    );
    let planning = epoch::epoch(&host, &c.root, Status::Planning, Some("a461b854"), None).unwrap();
    assert!(planning.ok(), "{:?}", planning.violations);
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("status: PLANNING\nplanning_started_at: 2026-10-17\n"),
        "{text}"
    );
    assert!(text.contains("skill_revision: a461b854\n"), "{text}");
    assert!(text.ends_with("\n# D\n"));

    let refused = epoch::epoch(&host, &c.root, Status::Working, None, None).unwrap();
    assert_eq!(rules(&refused), vec!["epoch-pin"]);
    assert!(
        refused.violations[0]
            .message
            .contains("approved_plan_revision")
    );
    let working =
        epoch::epoch(&host, &c.root, Status::Working, None, Some("2175090728ea")).unwrap();
    assert!(working.ok(), "{:?}", working.violations);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("working_started_at: 2026-10-17\n"), "{text}");
    assert!(
        text.contains("approved_plan_revision: 2175090728ea\n"),
        "{text}"
    );

    assert_eq!(
        rules(&epoch::epoch(&host, &c.root, Status::Closed, None, None).unwrap()),
        vec!["epoch-open-campaign"]
    );
    assert!(commands::close(&host, &c.root).unwrap().ok());
    assert!(
        epoch::epoch(&host, &c.root, Status::Closed, None, None)
            .unwrap()
            .ok()
    );
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("status: CLOSED\n") && text.contains("closed_at: 2026-10-17\n"));
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.contains("## 2026-10-17T08:00Z — epoch working\n\n- status: PLANNING → WORKING\n")
    );
}

#[test]
fn the_journal_is_checked_against_git_and_runtime_files_stay_out_of_it() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(!c.root.join(".cm/JOURNAL.md").exists());
    assert_eq!(
        fs::read_to_string(c.root.join(".cm/.gitignore")).unwrap(),
        "lock\nJOURNAL.md\n"
    );
    git(&c.root, &["init", "-q"]);
    git(&c.root, &["add", "-A"]);
    git(&c.root, &["commit", "-q", "-m", "ledger"]);
    assert_eq!(
        git(&c.root, &["ls-files", ".cm"]),
        ".cm/.gitignore\n.cm/state.json"
    );
    assert!(
        commands::journal(&host, &c.root, "after the commit", None)
            .unwrap()
            .ok()
    );
    assert!(lint(&c.root).unwrap().ok());

    fs::write(c.root.join(".cm/JOURNAL.md"), "stale copy\n").unwrap();
    git(&c.root, &["add", "-f", ".cm/JOURNAL.md", ".cm/lock"]);
    let tracked = lint(&c.root).unwrap();
    assert_eq!(rules(&tracked), vec!["cm-tracked", "cm-tracked"]);
    assert!(
        tracked.violations[0]
            .message
            .contains("git rm --cached .cm/JOURNAL.md")
    );
    git(
        &c.root,
        &["rm", "-q", "--cached", ".cm/JOURNAL.md", ".cm/lock"],
    );
    assert!(lint(&c.root).unwrap().ok());

    let path = c.root.join("JOURNAL.md");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("\n## 2026-10-17T08:00Z — stamped by hand\n");
    fs::write(&path, &text).unwrap();
    assert!(
        lint(&c.root).unwrap().ok(),
        "an appended stamped entry is an append"
    );
    git(&c.root, &["commit", "-q", "-am", "entries"]);
    text.push_str("tacked on\n");
    fs::write(&path, &text).unwrap();
    let appended = lint(&c.root).unwrap();
    assert_eq!(rules(&appended), vec!["journal-hand-append"]);
    assert_eq!(appended.violations[0].line, Some(text.lines().count()));
}

fn merge(host: &Fake, c: &Campaign, target: &str, pr: &str) -> String {
    open_pr(host, c, target, pr);
    let sha = git(&c.root.parent().unwrap().join("wt"), &["rev-parse", "HEAD"]);
    let merged = advance(
        host,
        c,
        target,
        "merged",
        Evidence {
            sha: Some(sha.clone()),
            ..Evidence::default()
        },
    );
    assert!(merged.ok(), "{:?}", merged.violations);
    sha
}

#[test]
fn a_release_moves_only_on_its_declared_tag_in_its_declared_repo() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let guest = "00-release/guest/0.7.0";
    assert_eq!(
        rules(&declare_release(
            &host,
            &c,
            guest,
            "xrl/vm-runner",
            "guest-v0.7.0"
        )),
        vec!["release-tag"]
    );
    assert!(declare_release(&host, &c, guest, "xrl/vm-runner", "guest-v{version}").ok());
    let declaration = Declaration {
        lane: Some(Lane::Pi),
        ships: Ships {
            github: Some("xrl/vm-runner".parse().unwrap()),
            tag: None,
        },
        ..Declaration::default()
    };
    let feature = commands::declare(&host, &c.root.join("01-a/u/S1"), &declaration).unwrap();
    assert_eq!(rules(&feature), vec!["init-target"]);
    kickoff(&c, guest);
    let prep = "https://github.com/xrl/vm-runner/pull/5";
    open_pr(&host, &c, guest, prep);
    let mut forge = FakeForge::default();
    forge.pulls.insert(prep.into(), merged("m1"));
    forge.tags.insert(
        ("xrl/vm-runner".into(), "v0.7.0".into()),
        ["m1".to_owned()].into(),
    );
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(
        state(&c, guest),
        Phase::Merged,
        "the runner's v0.7.0 is not guest's tag"
    );
    let next = plan::next(&c.root, None, None).unwrap();
    assert_eq!(
        next.fields["tags"][0]["tags"],
        serde_json::json!(["guest-v0.7.0"])
    );
    forge.tags.insert(
        ("xrl/vm-runner".into(), "guest-v0.7.0".into()),
        ["m1".to_owned()].into(),
    );
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, guest), Phase::Released);

    let runner = "00-release/runner/0.4.0";
    assert!(declare(&host, &c, runner, Lane::Pi, &[]).ok());
    kickoff(&c, runner);
    let worktree = c.root.parent().unwrap().join("wt");
    assert!(
        commands::launch(
            &host,
            &c.root,
            &parse_target(runner, true).unwrap(),
            Some(&worktree)
        )
        .unwrap()
        .ok()
    );
    let elsewhere = advance(
        &host,
        &c,
        runner,
        "pr-open",
        Evidence {
            pr: Some("https://github.com/xrl/vm-runner/pull/6".into()),
            sha: Some(git(&worktree, &["rev-parse", "HEAD"])),
            ..Evidence::default()
        },
    );
    assert_eq!(rules(&elsewhere), vec!["release-repo"]);
}

#[test]
fn a_member_is_deployed_by_any_deployed_release_of_its_line_that_contains_it() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    for target in ["01-a/u/S1", "00-release/cm/0.3.0", "00-release/cm/0.3.1"] {
        assert!(declare(&host, &c, target, Lane::Pi, &[]).ok());
        kickoff(&c, target);
    }
    let prs = [
        ("01-a/u/S1", "https://github.com/o/cm/pull/1", "s1"),
        (
            "00-release/cm/0.3.0",
            "https://github.com/o/cm/pull/2",
            "p0",
        ),
        (
            "00-release/cm/0.3.1",
            "https://github.com/o/cm/pull/3",
            "p1",
        ),
    ];
    let mut forge = FakeForge::default();
    for (target, pr, sha) in prs {
        open_pr(&host, &c, target, pr);
        forge.pulls.insert(pr.into(), merged(sha));
    }
    forge.tags.insert(
        ("o/cm".into(), "v0.3.0".into()),
        ["s1".to_owned(), "p0".to_owned()].into(),
    );
    forge.tags.insert(
        ("o/cm".into(), "v0.3.1".into()),
        ["s1".to_owned(), "p0".to_owned(), "p1".to_owned()].into(),
    );
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Released);
    let digest = format!("sha256:{}", "d".repeat(64));
    let deployed = advance(
        &host,
        &c,
        "00-release/cm/0.3.1",
        "deployed",
        Evidence {
            digest: Some(digest.clone()),
            ..Evidence::default()
        },
    );
    assert!(deployed.ok(), "{:?}", deployed.violations);
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Deployed);
    assert!(advance(&host, &c, "01-a/u/S1", "done", Evidence::default()).ok());
}

#[test]
fn a_met_gate_stays_met_while_its_dependency_is_blocked() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    assert!(declare(&host, &c, "01-a/u/S2", Lane::Pi, &["pr-open:S1"]).ok());
    kickoff(&c, "01-a/u/S1");
    kickoff(&c, "01-a/u/S2");
    open_pr(&host, &c, "01-a/u/S1", "https://github.com/o/r/pull/1");
    assert!(advance(&host, &c, "01-a/u/S1", "blocked:ci", Evidence::default()).ok());
    let next = next_one(&c, "01-a/u/S2");
    assert!(next.ok(), "{:?}", next.violations);
}

#[test]
fn next_lists_tags_in_version_order() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    for (target, pr) in [
        ("00-release/cm/0.9.0", "https://github.com/o/cm/pull/1"),
        ("00-release/cm/0.10.0", "https://github.com/o/cm/pull/2"),
    ] {
        assert!(declare(&host, &c, target, Lane::Pi, &[]).ok());
        kickoff(&c, target);
        merge(&host, &c, target, pr);
    }
    let next = plan::next(&c.root, None, None).unwrap();
    let versions: Vec<&str> = next.fields["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tag| tag["version"].as_str().unwrap())
        .collect();
    assert_eq!(versions, ["0.9.0", "0.10.0"]);
}

#[test]
fn a_refused_step_is_listed_as_waiting_and_never_as_next() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    assert!(declare(&host, &c, "01-a/u/S2", Lane::Pi, &["S1"]).ok());
    kickoff(&c, "01-a/u/S2");
    let refused = next_one(&c, "01-a/u/S2");
    assert_eq!(rules(&refused), vec!["after-unmet"]);
    assert_eq!(refused.fields["steps"], serde_json::json!([]));
    assert_eq!(refused.fields["waiting"][0]["target"], "01-a/u/S2");
    assert!(
        refused.fields["waiting"][0]["waits_on"][0]
            .as_str()
            .unwrap()
            .contains("01-a/u/S1")
    );
    kickoff(&c, "01-a/u/S1");
    let ready = next_one(&c, "01-a/u/S1");
    assert!(ready.ok());
    assert_eq!(ready.fields["steps"][0]["target"], "01-a/u/S1");
}

#[test]
fn a_paused_campaign_lists_nothing_next_on_the_card() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    kickoff(&c, "01-a/u/S1");
    let limits = fs::read_to_string(c.root.join("LIMITS.toml"))
        .unwrap()
        .replace("paused = false", "paused = true");
    fs::write(c.root.join("LIMITS.toml"), limits).unwrap();
    sync(&host, &FakeForge::default(), &c.root).unwrap();
    let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
    assert!(
        card.contains("## Next\n\nNothing is launchable.\n"),
        "{card}"
    );
    assert!(card.contains("## Waiting\n\nNothing waits.\n"), "{card}");
}

#[cfg(unix)]
mod support;

#[test]
#[cfg(unix)]
fn sync_reads_github_without_holding_the_lock() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    kickoff(&c, "01-a/u/S1");
    let pr = "https://github.com/o/r/pull/1";
    open_pr(&host, &c, "01-a/u/S1", pr);
    let gh = support::FakeGh::new(
        r#"if [ "$2" = rate_limit ]; then exit 1; fi
touch "$FAKE_GH/started"
while [ ! -f "$FAKE_GH/release" ]; do sleep 0.05; done
echo '{"state":"closed","merged":true,"merge_commit_sha":"abc123"}'
"#,
    );
    let cm = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cm"));
        command
            .arg("-C")
            .arg(&c.root)
            .args(args)
            .env("PATH", gh.path())
            .stdout(Stdio::null());
        command
    };
    let mut syncing = cm(&["sync"]).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !gh.fixture().join("started").exists() {
        assert!(Instant::now() < deadline, "gh never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut journal = cm(&["journal", "while gh is out"]).spawn().unwrap();
    let journaled = loop {
        if let Some(status) = journal.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            journal.kill().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    fs::write(gh.fixture().join("release"), "").unwrap();
    assert!(syncing.wait().unwrap().success());
    assert!(
        journaled.is_some_and(|status| status.success()),
        "cm journal waited on sync's lock while gh ran"
    );
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Merged);
    let text = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(text.contains("while gh is out"));
    assert!(text.contains("cm sync: 1 move(s) from GitHub"));
}

#[test]
#[cfg(unix)]
fn sync_reuses_validated_pull_and_pending_check_pages_until_a_full_read_is_due() {
    use std::time::Duration;

    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let target = "01-a/u/S1";
    let pr = "https://github.com/o/r/pull/1";
    assert!(declare(&host, &c, target, Lane::Pi, &[]).ok());
    kickoff(&c, target);
    open_pr(&host, &c, target, pr);

    let gh = support::FakeGh::with_http(
        r#"if [ "$2" = rate_limit ]; then exit 1; fi
printf '%s\n' "$*" >>"$FAKE_GH/args"
[ "$1" = api ] && [ "$3" = --include ] || exit 90
mode=$(cat "$FAKE_GH/mode")
case "$2" in
repos/o/r/pulls/1)
    case "$mode" in
    first)
        [ "$#" = 3 ] || exit 91
        printf 'HTTP/2.0 200 OK\r\nETag: W/"old-pull"\r\n\r\n'
        echo '{"state":"open","merged":false,"head":{"sha":"head","ref":"work","repo":{"full_name":"o/r"}},"base":{"sha":"old"},"mergeable_state":"dirty"}' ;;
    same)
        [ "$#" = 5 ] && [ "$4" = -H ] && [ "$5" = 'If-None-Match: W/"old-pull"' ] || exit 92
        printf 'HTTP/2.0 304 Not Modified\r\n\r\n\377'
        exit 1 ;;
    aged)
        [ "$#" = 3 ] || exit 93
        printf 'HTTP/2.0 200 OK\r\nETag: "new-pull"\r\n\r\n'
        echo '{"state":"open","merged":false,"head":{"sha":"head"},"base":{"sha":"new"},"mergeable_state":"clean"}' ;;
    broken)
        [ "${5:-}" = 'If-None-Match: "new-pull"' ] || exit 94
        printf 'HTTP/2.0 503 Service Unavailable\r\n\r\n'
        exit 1 ;;
    slow)
        [ "${5:-}" = 'If-None-Match: "new-pull"' ] || exit 95
        exec sleep 30 ;;
    esac ;;
'repos/o/r/commits/head/check-runs?per_page=100&page=1')
    [ "$#" = 3 ] || exit 96
    printf 'HTTP/2.0 200 OK\r\nETag: "runs-one"\r\n\r\n'
    echo '{"total_count":2,"check_runs":[{"name":"lint","status":"completed","conclusion":"success"}]}' ;;
'repos/o/r/commits/head/check-runs?per_page=100&page=2')
    case "$mode" in
    first)
        [ "$#" = 3 ] || exit 97
        printf 'HTTP/2.0 200 OK\r\nETag: "runs-two"\r\n\r\n'
        echo '{"total_count":2,"check_runs":[{"name":"build","status":"in_progress"}]}' ;;
    same)
        [ "$#" = 5 ] && [ "$4" = -H ] && [ "$5" = 'If-None-Match: "runs-two"' ] || exit 98
        printf 'HTTP/2.0 304 Not Modified\r\n\r\n\377'
        exit 1 ;;
    aged)
        [ "${5:-}" = 'If-None-Match: "runs-two"' ] || exit 99
        printf 'HTTP/2.0 200 OK\r\nETag: "runs-three"\r\n\r\n'
        echo '{"total_count":2,"check_runs":[{"name":"build","status":"completed","conclusion":"success"}]}' ;;
    esac ;;
'repos/o/r/commits/head/status?per_page=100&page=1')
    [ "$#" = 3 ] || exit 100
    printf 'HTTP/2.0 200 OK\r\n\r\n'
    echo '{"total_count":0,"statuses":[]}' ;;
*) exit 101 ;;
esac
"#,
    );
    let forge = Gh {
        program: gh.program(),
        timeout: Duration::from_secs(1),
    };
    let pulls_path = plan::pulls_path(&c.root);
    let args_path = gh.fixture().join("args");
    let observe = |mode, now| {
        fs::write(gh.fixture().join("mode"), mode).unwrap();
        fs::write(&args_path, "").unwrap();
        let outcome = cm::sync::sync(&at(now), &forge, &c.root).unwrap();
        let pulls = store::read_json::<BTreeMap<String, plan::Observed>>(&pulls_path).unwrap();
        (
            outcome,
            pulls[pr].clone(),
            fs::read_to_string(&args_path).unwrap(),
        )
    };
    // The validators live beside the tracked observation, in the ignored read memo.
    let validators = || {
        let memo: serde_json::Value =
            store::read_json(&c.root.join(".cm").join(cm::sync::PULLS_READ)).unwrap();
        serde_json::from_value::<BTreeMap<String, String>>(memo[pr]["etags"].clone()).unwrap()
    };
    let pull = "repos/o/r/pulls/1";
    let runs = "repos/o/r/commits/head/check-runs?per_page=100&page=";
    let status = "repos/o/r/commits/head/status?per_page=100&page=1";

    let (outcome, first, args) = observe("first", "2026-10-17T08:00:00Z");
    assert!(outcome.ok(), "{:?}", outcome.violations);
    assert_eq!(first.head_ref.as_deref(), Some("work"));
    assert_eq!(first.head_repo, Some("o/r".parse().unwrap()));
    assert_eq!(
        validators(),
        BTreeMap::from([
            (pull.to_owned(), "W/\"old-pull\"".to_owned()),
            (format!("{runs}2"), "\"runs-two\"".to_owned()),
        ])
    );
    assert_eq!(
        args,
        format!(
            "api {pull} --include\napi {runs}1 --include\napi {runs}2 --include\napi {status} --include\n"
        )
    );

    let (outcome, same, args) = observe("same", "2026-10-17T08:29:00Z");
    assert!(outcome.ok(), "{:?}", outcome.violations);
    assert_eq!(same, first);
    assert_eq!(
        args,
        format!(
            "api {pull} --include -H If-None-Match: W/\"old-pull\"\napi {runs}1 --include\napi {runs}2 --include -H If-None-Match: \"runs-two\"\n"
        )
    );

    let (outcome, aged, args) = observe("aged", "2026-10-17T08:30:00Z");
    assert!(outcome.ok(), "{:?}", outcome.violations);
    assert_eq!(aged.at, "2026-10-17T08:30:00Z");
    assert_eq!(aged.ci_base.as_deref(), Some("new"));
    assert_eq!(aged.mergeable_state, Some("clean".to_owned().into()));
    assert_eq!(
        validators(),
        BTreeMap::from([(pull.to_owned(), "\"new-pull\"".to_owned())])
    );
    assert_eq!(
        args,
        format!(
            "api {pull} --include\napi {runs}1 --include\napi {runs}2 --include -H If-None-Match: \"runs-two\"\napi {status} --include\n"
        )
    );

    for mode in ["broken", "slow"] {
        let (outcome, observed, args) = observe(mode, "2026-10-17T08:31:00Z");
        assert_eq!(rules(&outcome), vec!["sync-unknown"]);
        // The unread PR keeps its observation; its CI is unknown now, never the last green.
        assert_eq!(
            observed,
            plan::Observed {
                ci_green: None,
                ..aged.clone()
            }
        );
        assert_eq!(
            args,
            format!("api {pull} --include -H If-None-Match: \"new-pull\"\n")
        );
    }
    assert_eq!(state(&c, target), Phase::PrOpen);
}

#[test]
#[cfg(unix)]
fn an_in_flight_304_preserves_a_newer_pr_state_or_branch_identity() {
    use serde_json::{Value, json};
    use std::time::{Duration, Instant};

    let host = at("2026-10-17T08:00:00Z");
    let target = "00-release/r/1.0.0";
    let pr = "https://github.com/o/r/pull/1";
    let pull = json!({
        "state": "open", "merged": false, "mergeable_state": "dirty",
        "head": {"sha": "a".repeat(40), "ref": "release/1.0.0", "repo": {"full_name": "o/r"}},
    });

    let mut renamed = pull.clone();
    renamed["head"]["ref"] = json!("release/1.0.1");
    let mut forked = pull.clone();
    forked["head"]["repo"]["full_name"] = json!("fork/r");
    for (name, replacement) in [
        ("closed", json!({"state": "closed", "merged": false})),
        ("renamed", renamed),
        ("forked", forked),
    ] {
        let c = campaign(&host);
        assert!(declare_release(&host, &c, target, "o/r", "v{version}").ok());
        kickoff(&c, target);
        open_pr(&host, &c, target, pr);

        let gh = support::FakeGh::with_http(
            r#"[ "$#" = 2 ] && [ "$2" = rate_limit ] && exit 1
[ "$1" = api ] && [ "$2" = repos/o/r/pulls/1 ] && [ "$3" = --include ] || exit 90
if [ "$#" = 3 ]; then
    printf 'HTTP/2.0 200 OK\r\nETag: "open"\r\n\r\n'
    cat "$FAKE_GH/initial.json"
elif [ "$#" = 5 ] && [ "$4" = -H ] && [ "$5" = 'If-None-Match: "open"' ]; then
    if [ -f "$FAKE_GH/probe" ]; then
        printf 'HTTP/2.0 304 Not Modified\r\n\r\n'
        exit 1
    elif [ -f "$FAKE_GH/started" ]; then
        printf 'HTTP/2.0 200 OK\r\n\r\n'
        cat "$FAKE_GH/replacement.json"
    else
        touch "$FAKE_GH/started"
        while [ ! -f "$FAKE_GH/release" ]; do sleep 0.02; done
        printf 'HTTP/2.0 304 Not Modified\r\n\r\n'
        exit 1
    fi
else
    exit 91
fi
"#,
        );
        store::write_json(&gh.fixture().join("initial.json"), &pull).unwrap();
        store::write_json(&gh.fixture().join("replacement.json"), &replacement).unwrap();
        let forge = Gh {
            program: gh.program(),
            timeout: Duration::from_secs(10),
        };
        let observe = || cm::sync::sync(&host, &forge, &c.root).unwrap();
        let pulls_path = plan::pulls_path(&c.root);
        let pulls = || store::read_json::<Value>(&pulls_path).unwrap();
        assert!(observe().ok());
        let original = pulls();
        assert_eq!(original[pr]["head_ref"], "release/1.0.0");
        assert_eq!(original[pr]["head_repo"], "o/r");

        if name == "closed" {
            let memo_path = c.root.join(".cm").join(cm::sync::PULLS_READ);
            let memo = store::read_json::<Value>(&memo_path).unwrap();
            let probe = gh.fixture().join("probe");
            fs::write(&probe, "").unwrap();
            for (field, value, legacy) in [
                ("head_ref", json!("release/1.0.1"), false),
                ("head_repo", json!("fork/r"), false),
                ("head_ref", Value::Null, true),
                ("head_repo", Value::Null, true),
            ] {
                let mut seen = original.clone();
                let mut last_read = memo.clone();
                seen[pr][field] = value.clone();
                if legacy {
                    last_read[pr][field] = value;
                }
                store::write_json(&pulls_path, &seen).unwrap();
                store::write_json(&memo_path, &last_read).unwrap();
                assert!(observe().ok(), "{field}, legacy={legacy}");
                assert_eq!(pulls(), original, "{field}, legacy={legacy}");
            }
            fs::remove_file(probe).unwrap();
        }
        std::thread::scope(|scope| {
            let waiting = scope.spawn(observe);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !gh.fixture().join("started").exists() {
                assert!(
                    Instant::now() < deadline,
                    "conditional request did not start for {name}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            let concurrent = observe();
            let updated = pulls();
            fs::write(gh.fixture().join("release"), "").unwrap();
            let resumed = waiting.join().unwrap();

            if name == "closed" {
                assert_eq!(rules(&concurrent), vec!["pr-closed"]);
                assert_eq!(updated, json!({}));
            } else {
                assert!(concurrent.ok(), "{:?}", concurrent.violations);
                assert_eq!(updated[pr]["head_ref"], replacement["head"]["ref"]);
                assert_eq!(
                    updated[pr]["head_repo"],
                    replacement["head"]["repo"]["full_name"]
                );
                assert_eq!(updated[pr]["at"], original[pr]["at"]);
            }
            assert!(resumed.ok(), "{:?}", resumed.violations);
            assert_eq!(pulls(), updated, "{name}");
        });
    }
}

#[test]
#[cfg(unix)]
fn quota_sampling_records_core_usage_and_leaves_events_successful_when_unavailable() {
    use std::time::{Duration, Instant};

    let host = at("2026-10-17T08:00:00Z");
    let step = "01-a/u/S1";
    let stamp = "GitHub REST core: 17/5000 used (reset 1792227600)";
    let gh = support::FakeGh::new(
        r#"printf '%s\n' "$*" >>"$FAKE_GH/args"
[ "$#" = 2 ] && [ "$1" = api ] && [ "$2" = rate_limit ] || exit 90
case "$(cat "$FAKE_GH/mode")" in
valid)
    echo '{"rate":{"used":99,"limit":60,"reset":0},"resources":{"core":{"used":17,"limit":5000,"reset":1792227600}}}' ;;
absent)
    exit 1 ;;
malformed)
    echo '{"resources":{"core":{"used":"seventeen","limit":5000,"reset":1792227600}}}' ;;
slow)
    sleep 9 &
    exit 0 ;;
esac
"#,
    );
    let args_path = gh.fixture().join("args");
    for mode in ["valid", "absent", "malformed", "slow"] {
        let c = campaign(&host);
        assert!(declare(&host, &c, step, Lane::ClaudeCloud, &[]).ok());
        kickoff(&c, step);
        fs::write(gh.fixture().join("mode"), mode).unwrap();
        fs::write(&args_path, "").unwrap();
        let cm = |args: &[&str]| {
            let start = Instant::now();
            let output = Command::new(env!("CARGO_BIN_EXE_cm"))
                .arg("-C")
                .arg(&c.root)
                .args(args)
                .env("PATH", gh.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?} ({mode}): {output:?}");
            if mode == "slow" {
                assert!(
                    (Duration::from_secs(4)..Duration::from_secs(8)).contains(&start.elapsed()),
                    "{args:?} spent {:?} waiting for the quota sample",
                    start.elapsed()
                );
            }
            String::from_utf8(output.stdout).unwrap()
        };
        let launch = cm(&["launch", step, "--coordinator", "session_quota_fixture"]);
        let launched = store::load_unit(&c.root.join("01-a/u")).unwrap();
        let claim = &launched.steps["S1"].attempt.as_ref().unwrap().claim;
        let end = cm(&["attempt", step, "--claim", claim, "end", "complete"]);
        let synced = cm(&["sync"]);

        let ended = store::load_unit(&c.root.join("01-a/u")).unwrap();
        let outcome = ended.steps["S1"]
            .attempt
            .as_ref()
            .unwrap()
            .ended
            .as_ref()
            .unwrap()
            .outcome;
        assert_eq!(outcome, cm::state::AttemptOutcome::Complete);

        let expected = usize::from(mode == "valid");
        for report in [&launch, &end, &synced] {
            assert_eq!(
                report.lines().filter(|line| *line == stamp).count(),
                expected
            );
        }
        let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
        let journal_stamp = format!("- {stamp}");
        assert_eq!(
            journal
                .lines()
                .filter(|line| *line == journal_stamp)
                .count(),
            2 * expected
        );
        let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
        assert!(!card.contains("GitHub REST core"), "{card}");
        assert_eq!(
            fs::read_to_string(&args_path).unwrap(),
            "api rate_limit\napi rate_limit\napi rate_limit\n"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn sync_omits_a_quota_sample_when_its_response_buffer_cannot_grow() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let gh = support::FakeGh::new(
        r#"[ "$#" = 2 ] && [ "$1" = api ] && [ "$2" = rate_limit ] || exit 90
printf '%s\n' "$*" >>"$FAKE_GH/requests"
if [ -f "$FAKE_GH/large" ]; then
    exec dd if=/dev/zero bs=65536 count=1024
fi
echo '{"resources":{"core":{"used":17,"limit":5000,"reset":1792227600}}}'
"#,
    );
    let sync = || {
        let output = Command::new("sh")
            .args([
                "-c",
                r#"ulimit -c 0 && ulimit -v 32768 && exec "$@""#,
                "sh",
                env!("CARGO_BIN_EXE_cm"),
                "-C",
            ])
            .arg(&c.root)
            .arg("sync")
            .env("PATH", gh.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let sampled = |output: &str| {
        output
            .lines()
            .filter(|line| line.starts_with("GitHub REST core: "))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    // The same memory limit must still allow a normal sample.
    assert_eq!(
        sampled(&sync()),
        ["GitHub REST core: 17/5000 used (reset 1792227600)"]
    );
    fs::write(gh.fixture().join("large"), "").unwrap();
    assert!(sampled(&sync()).is_empty());
    assert_eq!(
        fs::read_to_string(gh.fixture().join("requests")).unwrap(),
        "api rate_limit\napi rate_limit\n"
    );
}

#[test]
#[cfg(unix)]
fn a_timed_out_quota_sample_closes_stdout_held_open_by_a_descendant() {
    use std::time::{Duration, Instant};

    let gh = support::FakeGh::new(
        r#"[ "$#" = 2 ] && [ "$1" = api ] && [ "$2" = rate_limit ] || exit 90
(
    remaining=200
    while [ ! -f "$FAKE_GH/returned" ]; do
        [ "$remaining" -gt 0 ] || exit 91
        remaining=$((remaining - 1))
        sleep 0.02
    done
    if (printf x) 2>/dev/null; then
        echo open >"$FAKE_GH/probe.tmp"
    else
        echo closed >"$FAKE_GH/probe.tmp"
    fi
    mv "$FAKE_GH/probe.tmp" "$FAKE_GH/probe"
) &
exit 0
"#,
    );
    let timeout = Duration::from_millis(250);
    let forge = Gh {
        program: gh.program(),
        timeout,
    };
    let start = Instant::now();
    let sample = forge.rate_limit();
    let elapsed = start.elapsed();
    fs::write(gh.fixture().join("returned"), "").unwrap();
    assert_eq!(sample, None);
    assert!((timeout..Duration::from_secs(2)).contains(&elapsed));

    let probe = gh.fixture().join("probe");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !probe.exists() {
        assert!(Instant::now() < deadline, "stdout probe did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read_to_string(probe).unwrap(), "closed\n");
}

#[test]
#[cfg(unix)]
fn a_stalled_gh_is_killed_at_its_timeout() {
    use std::time::{Duration, Instant};

    let gh = support::FakeGh::new("exec sleep 30\n");
    let forge = Gh {
        program: gh.program(),
        timeout: Duration::from_millis(300),
    };
    let start = Instant::now();
    let read = forge.pull("https://github.com/o/r/pull/1");
    assert_eq!(read, Err(ForgeError::Timeout(Duration::from_millis(300))));
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_release_declared_before_its_tag_was_recorded_takes_it_once() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let chart = "00-release/dekopon-chart/1.2.0";
    assert!(declare(&host, &c, chart, Lane::Pi, &[]).ok());
    let path = c.root.join("00-release/dekopon-chart/.cm/state.json");
    let mut stored: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    stored["steps"]["1.2.0"]
        .as_object_mut()
        .unwrap()
        .remove("tag");
    fs::write(&path, serde_json::to_string_pretty(&stored).unwrap()).unwrap();
    let recorded = declare_release(
        &host,
        &c,
        chart,
        "dekopon-agents/dekopon",
        "dekopon-chart-{version}",
    );
    assert!(recorded.ok(), "{:?}", recorded.violations);
    assert_eq!(recorded.fields["tag"], "dekopon-chart-1.2.0");
    let again = declare_release(
        &host,
        &c,
        chart,
        "dekopon-agents/dekopon",
        "dekopon-chart-{version}",
    );
    assert!(again.ok() && again.lines[0].starts_with("nothing to do"));
    let changed = declare_release(&host, &c, chart, "dekopon-agents/dekopon", "v{version}");
    assert_eq!(rules(&changed), vec!["step-declared"]);
    assert!(lint(&c.root).unwrap().ok());
}

fn finish(c: &Campaign, target: &str, file: Option<&Path>) -> Outcome {
    commands::advance(
        &at("2026-10-18T09:00:00Z"),
        &c.root,
        &parse_target(target, false).unwrap(),
        &Phase::Done,
        &Evidence::default(),
        file,
        None,
    )
    .unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
#[cfg(unix)]
fn a_study_done_with_evidence_frees_its_consumer() {
    let host = at("2026-10-18T08:00:00Z");
    let c = campaign(&host);
    let study = declare_work(
        &host,
        &c,
        "01-a/u/LOOK",
        Lane::Coordinator,
        &[],
        Work::Study,
    );
    assert!(study.ok(), "{:?}", study.violations);
    assert_eq!(study.fields["study"], true);
    assert!(declare(&host, &c, "01-a/u/BUILD", Lane::Pi, &["LOOK"]).ok());
    kickoff(&c, "01-a/u/LOOK");
    kickoff(&c, "01-a/u/BUILD");
    assert_eq!(ready(&c, None), ["01-a/u/LOOK"]);
    let waiting = next_one(&c, "01-a/u/BUILD");
    assert_eq!(rules(&waiting), vec!["after-unmet"]);
    assert!(
        waiting.violations[0]
            .message
            .contains("01-a/u/LOOK (needs done, is drafted)"),
        "{:?}",
        waiting.violations
    );

    assert_eq!(
        rules(&finish(&c, "01-a/u/LOOK", None)),
        vec!["evidence-missing"]
    );
    let missing = c.root.join("01-a/u/LOOK/findings.md");
    assert_eq!(
        rules(&finish(&c, "01-a/u/LOOK", Some(&missing))),
        vec!["evidence-file"]
    );
    let outside = c.root.parent().unwrap().join("elsewhere.md");
    fs::write(&outside, "x").unwrap();
    assert_eq!(
        rules(&finish(&c, "01-a/u/LOOK", Some(&outside))),
        vec!["evidence-file"]
    );
    assert_eq!(state(&c, "01-a/u/LOOK"), Phase::Drafted);

    fs::write(&missing, "Findings.\n").unwrap();
    let gh = support::FakeGh::new("echo unexpected gh call >&2\nexit 1\n");
    let cm = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cm"))
            .arg("-C")
            .arg(&c.root)
            .args(args)
            .env("PATH", gh.path())
            .output()
            .unwrap()
    };
    let done = cm(&[
        "advance",
        "01-a/u/LOOK",
        "done",
        "--evidence",
        "01-a/u/LOOK/findings.md",
    ]);
    assert!(done.status.success(), "{done:?}");
    assert_eq!(state(&c, "01-a/u/LOOK"), Phase::Done);
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    let track = &unit.steps["LOOK"].track;
    assert_eq!(
        track.evidence.file.as_ref().map(|file| file.as_str()),
        Some("01-a/u/LOOK/findings.md")
    );
    let stored: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(c.root.join("01-a/u/.cm/state.json")).unwrap())
            .unwrap();
    assert_eq!(stored["schema"], cm::state::SCHEMA);
    let moved = unit.history.last().unwrap();
    assert_eq!((&moved.from, &moved.to), (&Phase::Drafted, &Phase::Done));
    assert_eq!(moved.at, track.since);
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.contains("- evidence: file 01-a/u/LOOK/findings.md\n"),
        "{journal}"
    );

    let rendered = fs::read_to_string(c.root.join("01-a/u/STATE.md")).unwrap();
    assert!(
        rendered.contains("| LOOK | coordinator, study | — |\n"),
        "{rendered}"
    );
    assert_eq!(ready(&c, None), ["01-a/u/BUILD"]);
    assert!(cm(&["sync"]).status.success());
    let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
    assert!(
        card.contains("## Next\n\n1. `01-a/u/BUILD` (pi) — `cm launch 01-a/u/BUILD --worktree '<worktree-path>'`\n"),
        "{card}"
    );
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn done_refuses_a_code_step_and_an_owner_step_short_of_evidence_or_gates() {
    let host = at("2026-10-18T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/CODE", Lane::Pi, &[]).ok());
    assert!(declare(&host, &c, "01-a/u/ASK", Lane::Owner, &["CODE"]).ok());
    let note = c.root.join("01-a/u/note.md");
    fs::write(&note, "Answered.\n").unwrap();
    kickoff(&c, "01-a/u/CODE");
    open_pr(&host, &c, "01-a/u/CODE", "https://github.com/o/r/pull/1");
    assert_eq!(
        rules(&finish(&c, "01-a/u/CODE", Some(&note))),
        vec!["done-code-step"]
    );
    assert_eq!(
        rules(&finish(&c, "01-a/u/CODE", None)),
        vec!["done-code-step"]
    );
    assert_eq!(state(&c, "01-a/u/CODE"), Phase::PrOpen);

    assert_eq!(
        rules(&finish(&c, "01-a/u/ASK", None)),
        vec!["after-unmet", "evidence-missing"]
    );
    assert_eq!(
        rules(&finish(&c, "01-a/u/ASK", Some(&note))),
        vec!["after-unmet"]
    );
    let sha = git(&c.root.parent().unwrap().join("wt"), &["rev-parse", "HEAD"]);
    let merged = advance(
        &host,
        &c,
        "01-a/u/CODE",
        "merged",
        Evidence {
            sha: Some(sha),
            ..Evidence::default()
        },
    );
    assert!(merged.ok(), "{:?}", merged.violations);
    let asked = finish(&c, "01-a/u/ASK", Some(&note));
    assert!(asked.ok(), "{:?}", asked.violations);
    assert_eq!(
        rules(&finish(&c, "01-a/u/ASK", Some(&note))),
        vec!["advance-refused"]
    );
}

#[test]
fn a_coordinator_lane_launch_prints_no_spawn_line() {
    let host = at("2026-10-18T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/PIN", Lane::Coordinator, &[]).ok());
    kickoff(&c, "01-a/u/PIN");
    assert_eq!(ready(&c, Some(Lane::Coordinator)), ["01-a/u/PIN"]);
    let launched = commands::launch(
        &host,
        &c.root,
        &parse_target("01-a/u/PIN", true).unwrap(),
        None,
    )
    .unwrap();
    assert!(launched.ok(), "{:?}", launched.violations);
    assert_eq!(launched.fields["launch"], serde_json::Value::Null);
    assert_eq!(launched.fields["lane"], "coordinator");
    assert_eq!(
        launched.lines.last().unwrap(),
        "launched 01-a/u/PIN in lane coordinator; its prompt is 01-a/u/PIN/kickoff.md"
    );
    assert!(
        launched
            .lines
            .iter()
            .all(|line| !line.contains("pi-turn.sh"))
    );
    assert_eq!(state(&c, "01-a/u/PIN"), Phase::Launched);
}

#[test]
fn a_campaign_from_cm_0_3_1_loads_unchanged_and_its_owner_step_finishes() {
    let host = at("2026-10-18T08:00:00Z");
    let temp = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/campaign-0.3.1");
    let root = temp.path().join("campaign");
    copy_tree(&fixture, &root);
    git(&root, &["init", "-q"]);
    let c = Campaign { _temp: temp, root };
    let clean = lint(&c.root).unwrap();
    assert!(clean.ok(), "{:#?}", clean.violations);
    for unit in ["01-a/u", "00-release/cm"] {
        let path = c.root.join(unit).join(".cm/state.json");
        let stored = fs::read_to_string(&path).unwrap();
        let loaded = store::load_unit(&c.root.join(unit)).unwrap();
        assert_eq!(
            serde_json::to_string_pretty(&loaded).unwrap().trim_end(),
            stored.trim_end(),
            "{unit}"
        );
    }
    assert_eq!(
        state(&c, "01-a/u/PLAN"),
        Phase::Blocked("waiting-owner".into())
    );
    let release = store::load_unit(&c.root.join("00-release/cm")).unwrap();
    assert_eq!(
        release.steps["0.3.1"].tag.as_ref().map(ToString::to_string),
        Some("cm-0.3.1".to_owned())
    );
    kickoff(&c, "01-a/u/BUILD");
    assert_eq!(rules(&next_one(&c, "01-a/u/BUILD")), vec!["after-unmet"]);

    let decision = c.root.join("01-a/u/PLAN/decision.md");
    fs::write(&decision, "The owner chose the first.\n").unwrap();
    let done = finish(&c, "01-a/u/PLAN", Some(&decision));
    assert!(done.ok(), "{:?}", done.violations);
    assert_eq!(done.fields["from"], "blocked:waiting-owner");
    assert_eq!(ready(&c, None), ["01-a/u/BUILD"]);
    assert!(declare(&host, &c, "01-a/u/LATER", Lane::Codex, &["SPIKE"]).ok());
    let after = lint(&c.root).unwrap();
    assert!(after.ok(), "{:#?}", after.violations);
}

#[test]
fn evidence_is_a_nonempty_regular_file_outside_cm_state() {
    let host = at("2026-10-18T08:00:00Z");
    let c = campaign(&host);
    assert!(
        declare_work(
            &host,
            &c,
            "01-a/u/LOOK",
            Lane::Coordinator,
            &[],
            Work::Study
        )
        .ok()
    );
    let notes = c.root.join("01-a/u/notes");
    fs::create_dir_all(&notes).unwrap();
    let empty = c.root.join("01-a/u/empty.md");
    fs::write(&empty, "").unwrap();
    for (file, reason) in [
        (notes.clone(), "is not a regular file"),
        (empty.clone(), "is empty"),
        (c.root.join(".cm/state.json"), "which holds cm's own state"),
        (
            c.root.join("01-a/u/.cm/state.json"),
            "which holds cm's own state",
        ),
    ] {
        let refused = finish(&c, "01-a/u/LOOK", Some(&file));
        assert_eq!(rules(&refused), vec!["evidence-file"], "{file:?}");
        assert!(
            refused.violations[0].message.contains(reason),
            "{file:?}: {:?}",
            refused.violations
        );
    }
    assert_eq!(state(&c, "01-a/u/LOOK"), Phase::Drafted);
}

#[test]
fn an_owner_step_walked_to_merged_still_finishes_with_evidence() {
    let host = at("2026-10-18T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/ASK", Lane::Owner, &[]).ok());
    assert!(declare(&host, &c, "01-a/u/BUILD", Lane::Pi, &["ASK"]).ok());
    kickoff(&c, "01-a/u/ASK");
    kickoff(&c, "01-a/u/BUILD");
    open_pr(&host, &c, "01-a/u/ASK", "https://github.com/o/r/pull/1");
    let sha = git(&c.root.parent().unwrap().join("wt"), &["rev-parse", "HEAD"]);
    let merged = advance(
        &host,
        &c,
        "01-a/u/ASK",
        "merged",
        Evidence {
            sha: Some(sha),
            ..Evidence::default()
        },
    );
    assert!(merged.ok(), "{:?}", merged.violations);
    let waiting = next_one(&c, "01-a/u/BUILD");
    assert!(
        waiting.violations[0]
            .message
            .contains("01-a/u/ASK (needs done, is merged)"),
        "{:?}",
        waiting.violations
    );
    let answer = c.root.join("01-a/u/ASK/answer.md");
    fs::write(&answer, "Go.\n").unwrap();
    let done = finish(&c, "01-a/u/ASK", Some(&answer));
    assert!(done.ok(), "{:?}", done.violations);
    assert_eq!(done.fields["from"], "merged");
    assert_eq!(ready(&c, None), ["01-a/u/BUILD"]);
}

#[test]
fn lint_rechecks_recorded_evidence() {
    let host = at("2026-10-18T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/ASK", Lane::Owner, &[]).ok());
    let answer = c.root.join("01-a/u/ASK/answer.md");
    fs::write(&answer, "Go.\n").unwrap();
    assert!(finish(&c, "01-a/u/ASK", Some(&answer)).ok());
    assert!(lint(&c.root).unwrap().ok());
    fs::write(&answer, "").unwrap();
    let emptied = lint(&c.root).unwrap();
    assert_eq!(rules(&emptied), vec!["evidence-file"]);
    assert!(emptied.violations[0].message.contains("is empty"));
    fs::remove_file(&answer).unwrap();
    let removed = lint(&c.root).unwrap();
    assert_eq!(rules(&removed), vec!["evidence-file"]);
    assert_eq!(removed.violations[0].path, "01-a/u/ASK");
    assert!(removed.violations[0].message.contains("does not exist"));
}

#[test]
fn a_unit_from_a_newer_schema_is_refused() {
    let host = at("2026-10-18T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    let path = c.root.join("01-a/u/.cm/state.json");
    let mut stored: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(stored["schema"], cm::state::SCHEMA);
    stored["schema"] = (cm::state::SCHEMA + 1).into();
    fs::write(&path, serde_json::to_string_pretty(&stored).unwrap()).unwrap();
    let error = store::load_unit(&c.root.join("01-a/u")).unwrap_err();
    let newer = error.downcast_ref::<store::NewerSchema>().unwrap();
    assert_eq!(newer.found, cm::state::SCHEMA + 1);
    let linted = lint(&c.root).unwrap();
    assert_eq!(rules(&linted), vec!["state-parse"]);
    assert!(linted.violations[0].message.contains(&format!(
        "has schema {}, newer than the schema {}",
        cm::state::SCHEMA + 1,
        cm::state::SCHEMA
    )));
}

fn shared_release_lines(host: &Fake) -> (Campaign, FakeForge) {
    let c = campaign(host);
    let mut forge = FakeForge::default();
    for (target, pattern, tag, pr, sha) in [
        (
            "00-release/dekopon/0.55.0",
            "v{version}",
            "v0.55.0",
            "https://github.com/o/dekopon/pull/2",
            "core",
        ),
        (
            "00-release/dekopon-chart/0.42.0",
            "dekopon-chart-{version}",
            "dekopon-chart-0.42.0",
            "https://github.com/o/dekopon/pull/3",
            "chart",
        ),
    ] {
        assert!(declare_release(host, &c, target, "o/dekopon", pattern).ok());
        kickoff(&c, target);
        open_pr(host, &c, target, pr);
        forge.pulls.insert(pr.into(), merged(sha));
        forge.tags.insert(
            ("o/dekopon".into(), tag.into()),
            [sha.to_owned(), "s1".to_owned()].into(),
        );
    }
    assert!(declare(host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    kickoff(&c, "01-a/u/S1");
    let pr = "https://github.com/o/dekopon/pull/1";
    open_pr(host, &c, "01-a/u/S1", pr);
    forge.pulls.insert(pr.into(), merged("s1"));
    (c, forge)
}

#[test]
fn a_member_in_two_release_lines_records_the_repositorys_own_tag() {
    let host = at("2026-10-17T08:00:00Z");
    let (c, forge) = shared_release_lines(&host);
    sync(&host, &forge, &c.root).unwrap();
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["S1"].track.evidence.tag.as_deref(),
        Some("v0.55.0")
    );
}

#[test]
fn a_member_contained_only_by_the_chart_records_the_chart_tag() {
    let host = at("2026-10-17T08:00:00Z");
    let (c, mut forge) = shared_release_lines(&host);
    forge
        .tags
        .get_mut(&("o/dekopon".into(), "v0.55.0".into()))
        .unwrap()
        .remove("s1");
    sync(&host, &forge, &c.root).unwrap();
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["S1"].track.evidence.tag.as_deref(),
        Some("dekopon-chart-0.42.0")
    );
}

#[test]
fn a_member_in_two_release_lines_follows_the_core_deploy_receipt() {
    let host = at("2026-10-17T08:00:00Z");
    let (c, forge) = shared_release_lines(&host);
    sync(&host, &forge, &c.root).unwrap();
    let digest = format!("sha256:{}", "d".repeat(64));
    assert!(
        advance(
            &host,
            &c,
            "00-release/dekopon/0.55.0",
            "deployed",
            Evidence {
                digest: Some(digest.clone()),
                ..Evidence::default()
            }
        )
        .ok()
    );
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Deployed);
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["S1"].track.evidence.digest.as_deref(),
        Some(digest.as_str())
    );
}

#[test]
fn a_member_without_a_repository_named_line_uses_line_name_then_earliest_version() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let mut forge = FakeForge::default();
    for (index, (target, pattern, tag)) in [
        ("00-release/alpha/0.9.0", "alpha-{version}", "alpha-0.9.0"),
        ("00-release/alpha/0.10.0", "alpha-{version}", "alpha-0.10.0"),
        ("00-release/zeta/0.1.0", "zeta-{version}", "zeta-0.1.0"),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(declare_release(&host, &c, target, "o/cm", pattern).ok());
        kickoff(&c, target);
        let pr = format!("https://github.com/o/cm/pull/{}", index + 2);
        open_pr(&host, &c, target, &pr);
        forge.pulls.insert(pr, merged("cut"));
        forge.tags.insert(
            ("o/cm".into(), tag.into()),
            ["cut".to_owned(), "s1".to_owned()].into(),
        );
    }
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    kickoff(&c, "01-a/u/S1");
    let pr = "https://github.com/o/cm/pull/1";
    open_pr(&host, &c, "01-a/u/S1", pr);
    forge.pulls.insert(pr.into(), merged("s1"));
    sync(&host, &forge, &c.root).unwrap();
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["S1"].track.evidence.tag.as_deref(),
        Some("alpha-0.9.0")
    );
}

#[test]
fn a_failed_tag_read_keeps_a_member_unknown_even_after_a_containing_tag() {
    let host = at("2026-10-17T08:00:00Z");
    let (c, mut forge) = shared_release_lines(&host);
    sync(&host, &forge, &c.root).unwrap();
    assert!(declare(&host, &c, "01-a/u/S2", Lane::Pi, &[]).ok());
    kickoff(&c, "01-a/u/S2");
    let pr = "https://github.com/o/dekopon/pull/4";
    open_pr(&host, &c, "01-a/u/S2", pr);
    forge.pulls.insert(pr.into(), merged("s1"));
    forge.broken.insert("v0.55.0".into());
    let outcome = sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, "01-a/u/S2"), Phase::Merged);
    assert!(
        outcome
            .violations
            .iter()
            .any(|v| v.path == "01-a/u/S2" && v.rule == "sync-unknown")
    );
}

#[test]
fn a_tag_only_release_releases_a_merged_member_it_contains() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let repo = c.root.parent().unwrap().join("cm-repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "release"]);
    git(&repo, &["tag", "v0.7.0"]);
    assert!(declare_release(&host, &c, "00-release/cm/0.7.0", "o/cm", "v{version}").ok());
    let released = commands::advance(
        &host,
        &c.root,
        &parse_target("00-release/cm/0.7.0", false).unwrap(),
        &Phase::Released,
        &Evidence {
            sha: Some(git(&repo, &["rev-parse", "HEAD"])),
            tag: Some("v0.7.0".into()),
            ..Evidence::default()
        },
        None,
        Some(&repo),
    )
    .unwrap();
    assert!(released.ok(), "{:?}", released.violations);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    kickoff(&c, "01-a/u/S1");
    let pr = "https://github.com/o/cm/pull/1";
    open_pr(&host, &c, "01-a/u/S1", pr);
    let mut forge = FakeForge::default();
    forge.pulls.insert(pr.into(), merged("s1"));
    forge
        .tags
        .insert(("o/cm".into(), "v0.7.0".into()), ["s1".to_owned()].into());
    sync(&host, &forge, &c.root).unwrap();
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Released);
}

fn tag_only_member(host: &Fake, github: Option<&str>) -> (Campaign, FakeForge) {
    let c = campaign(host);
    let repo = c.root.parent().unwrap().join("cm-repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "release"]);
    git(&repo, &["tag", "v0.7.0"]);
    let declared = match github {
        Some(github) => declare_release(host, &c, "00-release/cm/0.7.0", github, "v{version}"),
        None => declare(host, &c, "00-release/cm/0.7.0", Lane::Pi, &[]),
    };
    assert!(declared.ok());
    let released = commands::advance(
        host,
        &c.root,
        &parse_target("00-release/cm/0.7.0", false).unwrap(),
        &Phase::Released,
        &Evidence {
            sha: Some(git(&repo, &["rev-parse", "HEAD"])),
            tag: Some("v0.7.0".into()),
            ..Evidence::default()
        },
        None,
        Some(&repo),
    )
    .unwrap();
    assert!(released.ok(), "{:?}", released.violations);
    assert!(declare(host, &c, "01-a/u/S1", Lane::Pi, &[]).ok());
    kickoff(&c, "01-a/u/S1");
    let pr = "https://github.com/o/cm/pull/1";
    open_pr(host, &c, "01-a/u/S1", pr);
    let mut forge = FakeForge::default();
    forge.pulls.insert(pr.into(), merged("s1"));
    (c, forge)
}

#[test]
fn a_tag_only_release_does_not_release_a_member_it_does_not_contain() {
    let host = at("2026-10-17T08:00:00Z");
    let (c, mut forge) = tag_only_member(&host, Some("o/cm"));
    forge.tags.insert(
        ("o/cm".into(), "v0.7.0".into()),
        ["other".to_owned()].into(),
    );
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Merged);
    assert_eq!(
        *forge.containment_queries.lock().unwrap(),
        vec![("o/cm".into(), "v0.7.0".into(), "s1".into())]
    );
}

#[test]
fn a_tag_only_release_without_a_declared_repository_is_skipped() {
    let host = at("2026-10-17T08:00:00Z");
    let (c, mut forge) = tag_only_member(&host, None);
    forge
        .tags
        .insert(("o/cm".into(), "v0.7.0".into()), ["s1".to_owned()].into());
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Merged);
    assert!(forge.containment_queries.lock().unwrap().is_empty());
}

#[test]
fn a_deployed_tag_only_release_deploys_a_member_it_contains() {
    let host = at("2026-10-17T08:00:00Z");
    let (c, mut forge) = tag_only_member(&host, Some("o/cm"));
    let digest = format!("sha256:{}", "c".repeat(64));
    assert!(
        advance(
            &host,
            &c,
            "00-release/cm/0.7.0",
            "deployed",
            Evidence {
                digest: Some(digest.clone()),
                ..Evidence::default()
            }
        )
        .ok()
    );
    forge
        .tags
        .insert(("o/cm".into(), "v0.7.0".into()), ["s1".to_owned()].into());
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Deployed);
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["S1"].track.evidence.digest.as_deref(),
        Some(digest.as_str())
    );
    assert!(lint(&c.root).unwrap().ok());
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(journal.contains("01-a/u/S1: merged → released"));
    assert!(journal.contains("01-a/u/S1: released → deployed"));
}

#[test]
fn a_pr_backed_release_still_uses_its_prep_repository() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    for target in ["00-release/cm/0.7.0", "01-a/u/S1"] {
        assert!(declare(&host, &c, target, Lane::Pi, &[]).ok());
        kickoff(&c, target);
    }
    let prep = "https://github.com/o/cm/pull/1";
    let member = "https://github.com/o/cm/pull/2";
    open_pr(&host, &c, "00-release/cm/0.7.0", prep);
    open_pr(&host, &c, "01-a/u/S1", member);
    let mut forge = FakeForge::default();
    forge.pulls.insert(prep.into(), merged("prep"));
    forge.pulls.insert(member.into(), merged("s1"));
    forge.tags.insert(
        ("o/cm".into(), "v0.7.0".into()),
        ["prep".to_owned(), "s1".to_owned()].into(),
    );
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, "00-release/cm/0.7.0"), Phase::Released);
    assert_eq!(state(&c, "01-a/u/S1"), Phase::Released);
    assert!(lint(&c.root).unwrap().ok());
}

fn advance_part(
    host: &Fake,
    c: &Campaign,
    target: &str,
    part: &str,
    to: &str,
    evidence: Evidence,
) -> Outcome {
    commands::advance_gated(
        host,
        &c.root,
        &parse_target(target, true).unwrap(),
        commands::Advance {
            to: &to.parse().unwrap(),
            given: &evidence,
            file: None,
            repo: None,
            part: Some(part),
            by: &[],
        },
        &commands::MergeGate::default(),
    )
    .unwrap()
}

fn open(head: &str) -> Pull {
    Pull {
        state: PullState::Open,
        merge_commit: None,
        merged_at: None,
        head: Some(CommitSha::new(head)),
        head_ref: None,
        head_repo: None,
        base: None,
        mergeable_state: None,
    }
}

fn part_state(c: &Campaign, target: &str, part: &str) -> Phase {
    let (unit, step) = target.rsplit_once('/').unwrap();
    store::load_unit(&c.root.join(unit)).unwrap().steps[step].parts[part]
        .state
        .clone()
}

fn deployed_release(host: &Fake, c: &Campaign, forge: &mut FakeForge, shas: &[&str]) {
    let release = "00-release/dekopon/0.49.0";
    let prep = "https://github.com/dekopon-agents/dekopon/pull/799";
    assert!(declare(host, c, release, Lane::Pi, &[]).ok());
    kickoff(c, release);
    open_pr(host, c, release, prep);
    forge.pulls.insert(prep.into(), merged("rrr1"));
    let mut tagged: BTreeSet<String> = shas.iter().map(|sha| (*sha).to_owned()).collect();
    tagged.insert("rrr1".into());
    forge
        .tags
        .insert(("dekopon-agents/dekopon".into(), "v0.49.0".into()), tagged);
    sync(host, forge, &c.root).unwrap();
    assert_eq!(state(c, release), Phase::Released);
    let deployed = advance(
        host,
        c,
        release,
        "deployed",
        Evidence {
            digest: Some(format!("sha256:{}", "d".repeat(64))),
            ..Evidence::default()
        },
    );
    assert!(deployed.ok(), "{:?}", deployed.violations);
}

#[test]
fn a_multipart_step_reaches_merged_and_deployed_only_when_every_part_has() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/events";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    assert!(declare(&host, &c, "02-b/v/consumer", Lane::Pi, &[step]).ok());
    kickoff(&c, step);
    kickoff(&c, "02-b/v/consumer");
    let worktree = c.root.parent().unwrap().join("wt");
    fs::create_dir_all(&worktree).unwrap();
    git(&worktree, &["init", "-q"]);
    git(&worktree, &["commit", "-q", "--allow-empty", "-m", "head"]);
    let launched = commands::launch(
        &host,
        &c.root,
        &parse_target(step, true).unwrap(),
        Some(&worktree),
    )
    .unwrap();
    assert!(launched.ok(), "{:?}", launched.violations);
    let amended = commands::amend(
        &host,
        &c.root,
        &parse_target(step, true).unwrap(),
        &commands::Amendment {
            parts: vec!["pr1".into(), "pr2".into(), "pr3".into()],
            ..commands::Amendment::default()
        },
    )
    .unwrap();
    assert!(amended.ok(), "{:?}", amended.violations);
    let head = git(&worktree, &["rev-parse", "HEAD"]);
    let prs: Vec<String> = (700..703)
        .map(|n| format!("https://github.com/dekopon-agents/dekopon/pull/{n}"))
        .collect();
    for (part, pr) in ["pr1", "pr2", "pr3"].iter().zip(&prs) {
        assert_eq!(state(&c, step), Phase::Launched);
        let opened = advance_part(
            &host,
            &c,
            step,
            part,
            "pr-open",
            Evidence {
                pr: Some(pr.clone()),
                sha: Some(head.clone()),
                ..Evidence::default()
            },
        );
        assert!(opened.ok(), "{:?}", opened.violations);
    }
    assert_eq!(state(&c, step), Phase::PrOpen);
    let early = advance(
        &host,
        &c,
        step,
        "merged",
        Evidence {
            sha: Some(head.clone()),
            ..Evidence::default()
        },
    );
    assert_eq!(rules(&early), vec!["part-short"]);

    let mut forge = FakeForge::default();
    forge.pulls.insert(prs[0].clone(), merged("aaa1"));
    forge.pulls.insert(prs[1].clone(), open(&head));
    forge.pulls.insert(prs[2].clone(), open(&head));
    deployed_release(&host, &c, &mut forge, &["aaa1"]);
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(part_state(&c, step, "pr1"), Phase::Deployed);
    assert_eq!(
        state(&c, step),
        Phase::PrOpen,
        "one shipped part leaves the step short"
    );
    assert_eq!(rules(&next_one(&c, "02-b/v/consumer")), vec!["after-unmet"]);
    assert_eq!(
        rules(&advance(
            &host,
            &c,
            step,
            "deployed",
            Evidence {
                digest: Some(format!("sha256:{}", "d".repeat(64))),
                ..Evidence::default()
            }
        )),
        vec!["advance-refused", "part-short"]
    );

    forge.pulls.insert(prs[1].clone(), merged("bbb2"));
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, step), Phase::PrOpen);
    forge.pulls.insert(prs[2].clone(), merged("ccc3"));
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, step), Phase::Merged);
    assert!(next_one(&c, "02-b/v/consumer").ok());
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.contains("- 01-a/u/events: pr-open → merged (sha ccc3)"),
        "{journal}"
    );
    let lint = lint(&c.root).unwrap();
    assert!(lint.ok(), "{:#?}", lint.violations);
}

#[test]
fn evidence_pinned_to_a_candidate_or_harness_head_goes_stale_when_that_head_moves() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let (candidate, harness, study) = ("01-a/u/feature", "01-a/u/harness", "01-a/u/run");
    assert!(declare(&host, &c, candidate, Lane::Pi, &[]).ok());
    assert!(declare(&host, &c, harness, Lane::Pi, &[]).ok());
    assert!(declare_work(&host, &c, study, Lane::Coordinator, &[], Work::Study).ok());
    assert!(declare(&host, &c, "02-b/v/consumer", Lane::Pi, &[study]).ok());
    for target in [candidate, harness, study, "02-b/v/consumer"] {
        kickoff(&c, target);
    }
    let (feature_pr, harness_pr) = (
        "https://github.com/dekopon-agents/dekopon/pull/759",
        "https://github.com/dekopon-agents/dekopon/pull/705",
    );
    open_pr(&host, &c, candidate, feature_pr);
    open_pr(&host, &c, harness, harness_pr);
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    let head = |name: &str| unit.steps[name].track.evidence.sha.clone().unwrap();
    let (candidate_head, harness_head) = (head("feature"), head("harness"));
    let pin = |name: &str, candidate: &str| {
        cm::ledger::evidence_pinned(
            &host,
            &c.root,
            &parse_target(study, true).unwrap(),
            name,
            "Lab run: 6 of 7 scenarios pass.\n",
            &cm::ledger::PinArgs {
                candidate: Some(candidate),
                harness: Some("harness"),
            },
        )
        .unwrap()
    };
    let first = pin("run-1", "feature");
    assert!(first.ok(), "{:?}", first.violations);
    assert_eq!(
        first.fields["candidate"],
        format!("{candidate}@{candidate_head}")
    );
    assert_eq!(first.fields["harness"], format!("{harness}@{harness_head}"));
    let evidence = c.root.join(study).join("evidence/run-1.md");
    assert!(finish(&c, study, Some(&evidence)).ok());
    assert!(
        declare_work(
            &host,
            &c,
            "01-a/u/borrower",
            Lane::Coordinator,
            &[],
            Work::Study
        )
        .ok()
    );
    assert!(
        declare(
            &host,
            &c,
            "02-b/v/downstream",
            Lane::Pi,
            &["01-a/u/borrower"]
        )
        .ok()
    );
    kickoff(&c, "01-a/u/borrower");
    kickoff(&c, "02-b/v/downstream");
    assert!(finish(&c, "01-a/u/borrower", Some(&evidence)).ok());
    assert!(next_one(&c, "02-b/v/downstream").ok());
    assert!(next_one(&c, "02-b/v/consumer").ok());

    let moved = "1".repeat(40);
    let mut forge = FakeForge::default();
    forge.pulls.insert(feature_pr.into(), open(&moved));
    forge.pulls.insert(harness_pr.into(), open(&harness_head));
    let synced = sync(&host, &forge, &c.root).unwrap();
    assert!(
        synced
            .lines
            .iter()
            .any(|line| line.contains("run-1.md of 01-a/u/run is stale")),
        "{:?}",
        synced.lines
    );
    assert_eq!(
        rules(&lint(&c.root).unwrap()),
        vec!["evidence-stale", "evidence-stale"],
        "the holder and the step that borrowed its file"
    );
    assert_eq!(rules(&next_one(&c, "02-b/v/consumer")), vec!["after-unmet"]);
    let next = plan::next(&c.root, None, None).unwrap();
    assert_eq!(
        next.fields["stale"][0]["file"],
        "01-a/u/run/evidence/run-1.md"
    );
    assert!(
        declare_work(
            &host,
            &c,
            "01-a/u/other",
            Lane::Coordinator,
            &[],
            Work::Study
        )
        .ok()
    );
    kickoff(&c, "01-a/u/other");
    assert_eq!(
        rules(&finish(&c, "01-a/u/other", Some(&evidence))),
        vec!["evidence-stale"],
        "another study cannot finish on a stale pinned file"
    );
    let old = pin("run-x", &format!("feature@{candidate_head}"));
    assert_eq!(rules(&old), vec!["pin-revision"]);

    assert!(pin("run-2", "feature").ok());
    assert!(next_one(&c, "02-b/v/consumer").ok());
    assert_eq!(
        rules(&next_one(&c, "02-b/v/downstream")),
        vec!["after-unmet"],
        "a step that finished on another step's stale file stays a closed gate"
    );
    let borrowed = lint(&c.root).unwrap();
    assert_eq!(rules(&borrowed), vec!["evidence-stale"]);
    assert_eq!(borrowed.violations[0].path, "01-a/u/borrower");
    let next = plan::next(&c.root, None, None).unwrap();
    assert_eq!(next.fields["stale"][0]["target"], "01-a/u/borrower");
    let renewed = cm::ledger::evidence_pinned(
        &host,
        &c.root,
        &parse_target("01-a/u/borrower", true).unwrap(),
        "b-1",
        "Borrower re-read the fresh run.\n",
        &cm::ledger::PinArgs {
            candidate: Some("feature"),
            harness: Some("harness"),
        },
    )
    .unwrap();
    assert!(renewed.ok(), "{:?}", renewed.violations);
    assert!(lint(&c.root).unwrap().ok());
    assert!(next_one(&c, "02-b/v/downstream").ok());

    forge.pulls.insert(harness_pr.into(), open(&"2".repeat(40)));
    sync(&host, &forge, &c.root).unwrap();
    let stale = lint(&c.root).unwrap();
    assert!(
        stale.violations.iter().all(|v| v.rule == "evidence-stale"),
        "{:?}",
        stale.violations
    );
    assert!(
        stale
            .violations
            .iter()
            .any(|v| v.path == "01-a/u/run" && v.message.contains("run-2.md")),
        "{:?}",
        stale.violations
    );
    assert_eq!(rules(&next_one(&c, "02-b/v/consumer")), vec!["after-unmet"]);
}

#[test]
fn a_watch_past_its_deadline_without_evidence_stays_unresolved_and_holds_the_step_below_deployed() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/mapping";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    kickoff(&c, step);
    let pr = "https://github.com/dekopon-agents/dekopon/pull/315";
    open_pr(&host, &c, step, pr);
    let target = parse_target(step, true).unwrap();
    let watch = |signal: &str, deadline: &str| {
        cm::holds::watch_add(&host, &c.root, &target, signal, deadline).unwrap()
    };
    assert_eq!(
        rules(&watch("broker.decision", "2026-10-27T06:00Z")),
        vec!["watch-signal"]
    );
    assert_eq!(
        rules(&watch("log:broker.decision", "2026-10-26T07:00Z")),
        vec!["watch-deadline"]
    );
    assert_eq!(
        rules(&watch("log:broker.decision", "tomorrow")),
        vec!["watch-deadline"]
    );
    let added = watch(
        "log:broker.decision conversation=1548494886146150451",
        "2026-10-27T06:00Z",
    );
    assert!(added.ok(), "{:?}", added.violations);

    let mut forge = FakeForge::default();
    forge.pulls.insert(pr.into(), merged("aaa1"));
    deployed_release(&host, &c, &mut forge, &["aaa1"]);
    let held = sync(&at("2026-10-26T09:00:00Z"), &forge, &c.root).unwrap();
    assert!(
        rules(&held).contains(&"watch-open"),
        "{:?}",
        held.violations
    );
    assert_eq!(state(&c, step), Phase::Released);

    let late = at("2026-10-27T07:00:00Z");
    sync(&late, &forge, &c.root).unwrap();
    sync(&at("2026-10-27T08:00:00Z"), &forge, &c.root).unwrap();
    assert_eq!(state(&c, step), Phase::Released);
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert_eq!(
        journal.matches("expired: unresolved").count(),
        1,
        "{journal}"
    );
    let next = plan::next_at(&c.root, None, None, late.now).unwrap();
    assert_eq!(next.fields["watches"][0]["status"], "expired: unresolved");
    let linted = cm::lint::lint_at(&c.root, late.now).unwrap();
    assert!(linted.ok(), "{:?}", linted.violations);
    assert_eq!(linted.fields["warnings"].as_array().unwrap().len(), 1);
    let digest = format!("sha256:{}", "d".repeat(64));
    let refused = advance(
        &late,
        &c,
        step,
        "deployed",
        Evidence {
            digest: Some(digest.clone()),
            ..Evidence::default()
        },
    );
    assert_eq!(rules(&refused), vec!["watch-open"]);

    let read = c.root.join(step).join("evidence/decision.md");
    fs::create_dir_all(read.parent().unwrap()).unwrap();
    fs::write(&read, "1 broker.decision record at 2026-10-27T06:40Z.\n").unwrap();
    let resolved = cm::holds::watch_resolve(&late, &c.root, &target, 1, &read).unwrap();
    assert!(resolved.ok(), "{:?}", resolved.violations);
    fs::remove_file(&read).unwrap();
    sync(&late, &forge, &c.root).unwrap();
    assert_eq!(
        state(&c, step),
        Phase::Released,
        "deleted evidence resolves nothing"
    );
    assert_eq!(rules(&lint(&c.root).unwrap()), vec!["evidence-file"]);
    fs::write(&read, "1 broker.decision record at 2026-10-27T06:40Z.\n").unwrap();
    sync(&late, &forge, &c.root).unwrap();
    assert_eq!(state(&c, step), Phase::Deployed);
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn withdrawing_a_watch_releases_advance_and_omits_it_from_next_json() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/check";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    kickoff(&c, step);
    let pr = "https://github.com/dekopon-agents/dekopon/pull/1";
    open_pr(&host, &c, step, pr);
    let target = parse_target(step, true).unwrap();
    assert!(
        cm::holds::watch_add(&host, &c.root, &target, "log:old", "2026-10-27T06:00Z")
            .unwrap()
            .ok()
    );
    let mut forge = FakeForge::default();
    forge.pulls.insert(pr.into(), merged("aaa1"));
    deployed_release(&host, &c, &mut forge, &["aaa1"]);
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, step), Phase::Released);

    let output = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(&c.root)
        .args([
            "--json",
            "watch",
            step,
            "withdraw",
            "1",
            "--reason",
            "wrong signal",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let outcome: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(outcome["reason"], "wrong signal");
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    let watch = &unit.steps["check"].watches[0];
    assert_eq!(
        watch.status(host.now, &c.root),
        cm::state::WatchStatus::Withdrawn
    );
    let at = watch.withdrawn.as_deref().unwrap();
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.ends_with(&cm::journal::entry(
            &cm::host::stamp(at.parse().unwrap()),
            &format!("watch {step}#1 withdrawn"),
            Some("- signal: \"log:old\"\n- reason: wrong signal\n"),
        )),
        "{journal}"
    );
    let output = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(&c.root)
        .args(["next", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let next: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(next["watches"], serde_json::json!([]));
    let deployed = advance(
        &host,
        &c,
        step,
        "deployed",
        Evidence {
            digest: Some(format!("sha256:{}", "d".repeat(64))),
            ..Evidence::default()
        },
    );
    assert!(deployed.ok(), "{:?}", deployed.violations);
    assert_eq!(state(&c, step), Phase::Deployed);
    assert!(advance(&host, &c, step, "done", Evidence::default()).ok());
    sync(&host, &forge, &c.root).unwrap();
    let rendered = fs::read_to_string(c.root.join("01-a/u/STATE.md")).unwrap();
    assert!(
        rendered.contains(&format!(
            "check#1: watch log:old by 2026-10-27T06:00:00Z, withdrawn {at}"
        )),
        "{rendered}"
    );
    let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
    assert!(!card.contains("check#1"), "{card}");
}

#[test]
fn amending_a_watch_validates_the_signal_and_keeps_its_deadline() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/check";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    let target = parse_target(step, true).unwrap();
    assert!(
        cm::holds::watch_add(&host, &c.root, &target, "log:old", "2026-10-27T06:00Z")
            .unwrap()
            .ok()
    );
    let before =
        store::load_unit(&c.root.join("01-a/u")).unwrap().steps["check"].watches[0].clone();
    for signal in ["stdout-only", "log:"] {
        let refused = cm::holds::watch_amend(&host, &c.root, &target, 1, signal).unwrap();
        assert_eq!(rules(&refused), vec!["watch-signal"]);
    }
    let journal_before = fs::read(c.root.join("JOURNAL.md")).unwrap();
    let state_before = fs::read(c.root.join("01-a/u/.cm/state.json")).unwrap();
    let unchanged = cm::holds::watch_amend(&host, &c.root, &target, 1, "log:old").unwrap();
    assert_eq!(rules(&unchanged), vec!["watch-amend-empty"]);
    assert_eq!(fs::read(c.root.join("JOURNAL.md")).unwrap(), journal_before);
    assert_eq!(
        fs::read(c.root.join("01-a/u/.cm/state.json")).unwrap(),
        state_before
    );
    let amended = cm::holds::watch_amend(&host, &c.root, &target, 1, "metric:requests").unwrap();
    assert!(amended.ok(), "{:?}", amended.violations);
    assert_eq!(amended.fields["old_signal"], "log:old");
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    let watch = &unit.steps["check"].watches[0];
    assert_eq!(watch.signal.to_string(), "metric:requests");
    assert_eq!(watch.deadline, before.deadline);
    assert_eq!(watch.added, before.added);
    assert_eq!(
        watch.status(host.now, &c.root),
        cm::state::WatchStatus::Open
    );
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(
        journal.ends_with(&cm::journal::entry(
            "2026-10-26T08:00Z",
            &format!("watch {step}#1 amended"),
            Some("- old signal: \"log:old\"\n- new signal: \"metric:requests\"\n"),
        )),
        "{journal}"
    );

    let late = at("2026-10-27T07:00:00Z");
    sync(&late, &FakeForge::default(), &c.root).unwrap();
    let expired = store::load_unit(&c.root.join("01-a/u")).unwrap().steps["check"].watches[0]
        .expired
        .clone();
    assert!(expired.is_some());
    let output = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(&c.root)
        .args([
            "--json",
            "watch",
            step,
            "amend",
            "1",
            "--signal",
            "span:request",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    let watch = &unit.steps["check"].watches[0];
    assert_eq!(watch.signal.to_string(), "span:request");
    assert_eq!(watch.deadline, before.deadline);
    assert_eq!(watch.expired, expired);
    assert_eq!(
        watch.status(late.now, &c.root),
        cm::state::WatchStatus::Expired
    );
    assert_eq!(
        plan::next_at(&c.root, None, None, late.now).unwrap().fields["watches"][0]["signal"],
        "span:request"
    );
}

#[test]
fn resolved_and_withdrawn_watches_refuse_further_edits() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/check";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    kickoff(&c, step);
    let target = parse_target(step, true).unwrap();
    let read = c.root.join(step).join("kickoff.md");
    for id in [1, 2] {
        assert!(
            cm::holds::watch_add(&host, &c.root, &target, "log:old", "2026-10-27T06:00Z")
                .unwrap()
                .ok()
        );
        if id == 1 {
            assert!(
                cm::holds::watch_resolve(&host, &c.root, &target, id, &read)
                    .unwrap()
                    .ok()
            );
        } else {
            assert!(
                cm::holds::watch_withdraw(&host, &c.root, &target, id, "wrong signal")
                    .unwrap()
                    .ok()
            );
        }
        let before = fs::read(c.root.join("01-a/u/.cm/state.json")).unwrap();
        let journal = fs::read(c.root.join("JOURNAL.md")).unwrap();
        let rule = if id == 1 {
            "watch-resolved"
        } else {
            "watch-withdrawn"
        };
        assert_eq!(
            rules(&cm::holds::watch_withdraw(&host, &c.root, &target, id, "again").unwrap()),
            vec![rule]
        );
        assert_eq!(
            rules(&cm::holds::watch_amend(&host, &c.root, &target, id, "log:new").unwrap()),
            vec![rule]
        );
        assert_eq!(
            rules(&cm::holds::watch_resolve(&host, &c.root, &target, id, &read).unwrap()),
            vec![rule]
        );
        assert_eq!(
            fs::read(c.root.join("01-a/u/.cm/state.json")).unwrap(),
            before
        );
        assert_eq!(fs::read(c.root.join("JOURNAL.md")).unwrap(), journal);
    }
}

#[test]
fn watch_edits_refuse_unknown_ids_and_empty_withdrawal_reasons() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/check";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    let target = parse_target(step, true).unwrap();
    assert_eq!(
        rules(&cm::holds::watch_withdraw(&host, &c.root, &target, 1, "unknown").unwrap()),
        vec!["watch-unknown"]
    );
    assert_eq!(
        rules(&cm::holds::watch_amend(&host, &c.root, &target, 1, "log:new").unwrap()),
        vec!["watch-unknown"]
    );
    assert!(
        cm::holds::watch_add(&host, &c.root, &target, "log:old", "2026-10-27T06:00Z")
            .unwrap()
            .ok()
    );
    for reason in [" ", "two\nlines"] {
        assert_eq!(
            rules(&cm::holds::watch_withdraw(&host, &c.root, &target, 1, reason).unwrap()),
            vec!["ledger-field"]
        );
    }
    assert!(
        store::load_unit(&c.root.join("01-a/u")).unwrap().steps["check"].watches[0]
            .withdrawn
            .is_none()
    );
}

#[test]
fn withdrawing_a_watch_releases_sync_and_multipart_rollup() {
    for multipart_step in [false, true] {
        let host = at("2026-10-26T08:00:00Z");
        let c = campaign(&host);
        let step = "01-a/u/check";
        let prs = if multipart_step {
            multipart(&host, &c, step, &["pr1", "pr2"]).1
        } else {
            assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
            kickoff(&c, step);
            let pr = "https://github.com/dekopon-agents/dekopon/pull/1";
            open_pr(&host, &c, step, pr);
            vec![pr.to_owned()]
        };
        let target = parse_target(step, true).unwrap();
        assert!(
            cm::holds::watch_add(&host, &c.root, &target, "log:old", "2026-10-27T06:00Z")
                .unwrap()
                .ok()
        );
        let mut forge = FakeForge::default();
        for pr in prs {
            forge.pulls.insert(pr, merged("aaa1"));
        }
        deployed_release(&host, &c, &mut forge, &["aaa1"]);
        sync(&host, &forge, &c.root).unwrap();
        assert_eq!(state(&c, step), Phase::Released);
        let withdrawn =
            cm::holds::watch_withdraw(&host, &c.root, &target, 1, "wrong signal").unwrap();
        assert!(withdrawn.ok(), "{:?}", withdrawn.violations);
        if multipart_step {
            assert_eq!(state(&c, step), Phase::Deployed);
        }
        let late = at("2026-10-27T07:00:00Z");
        let synced = sync(&late, &forge, &c.root).unwrap();
        assert!(synced.ok(), "{:?}", synced.violations);
        assert_eq!(state(&c, step), Phase::Deployed);
        assert_eq!(
            cm::lint::lint_at(&c.root, late.now).unwrap().fields["warnings"],
            serde_json::json!([])
        );
    }
}

#[test]
fn editing_a_reopened_watch_does_not_reuse_its_old_resolution() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/check";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    kickoff(&c, step);
    let target = parse_target(step, true).unwrap();
    let read = c.root.join(step).join("kickoff.md");
    assert!(
        cm::holds::watch_add(&host, &c.root, &target, "log:old", "2026-10-27T06:00Z")
            .unwrap()
            .ok()
    );
    assert!(
        cm::holds::watch_resolve(&host, &c.root, &target, 1, &read)
            .unwrap()
            .ok()
    );
    fs::remove_file(&read).unwrap();
    assert!(
        cm::holds::watch_amend(&host, &c.root, &target, 1, "metric:new")
            .unwrap()
            .ok()
    );
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    assert!(journal.ends_with(&cm::journal::entry(
        "2026-10-26T08:00Z", &format!("watch {step}#1 amended"),
        Some("- old signal: \"log:old\"\n- new signal: \"metric:new\"\n- cleared stale resolution: 2026-10-26T08:00:00Z by 01-a/u/check/kickoff.md\n"),
    )), "{journal}");
    c.kickoff(step, "Go.\n");
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert!(unit.steps["check"].watches[0].resolved.is_none());
    assert_eq!(unit.steps["check"].unresolved_watches(&c.root).count(), 1);
    assert!(
        cm::holds::watch_resolve(&host, &c.root, &target, 1, &read)
            .unwrap()
            .ok()
    );
    fs::remove_file(&read).unwrap();
    assert!(
        cm::holds::watch_withdraw(&host, &c.root, &target, 1, "wrong signal")
            .unwrap()
            .ok()
    );
    let linted = lint(&c.root).unwrap();
    assert!(
        !rules(&linted).contains(&"evidence-file"),
        "{:?}",
        linted.violations
    );
    c.kickoff(step, "Go.\n");
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(unit.steps["check"].unresolved_watches(&c.root).count(), 0);
}

#[test]
fn multiline_watch_signals_leave_the_journal_clean() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/check";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    kickoff(&c, step);
    let target = parse_target(step, true).unwrap();
    let old = "log:old\n## unstamped old heading";
    let new = "span:new\r\n## unstamped new heading";
    assert!(
        cm::holds::watch_add(&host, &c.root, &target, old, "2026-10-27T06:00Z")
            .unwrap()
            .ok()
    );
    assert!(
        cm::holds::watch_amend(&host, &c.root, &target, 1, new)
            .unwrap()
            .ok()
    );
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(unit.steps["check"].watches[0].signal.to_string(), new);
    let campaign_state = store::load_campaign(&c.root).unwrap();
    assert!(cm::journal::check(&c.root, &campaign_state).is_empty());
    let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
    for (prefix, expected) in [("- old signal: ", old), ("- new signal: ", new)] {
        let encoded = journal
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap();
        assert_eq!(serde_json::from_str::<String>(encoded).unwrap(), expected);
    }
    let read = c.root.join(step).join("kickoff.md");
    assert!(
        cm::holds::watch_resolve(&host, &c.root, &target, 1, &read)
            .unwrap()
            .ok()
    );
    assert!(
        cm::holds::watch_add(&host, &c.root, &target, new, "2026-10-27T06:00Z")
            .unwrap()
            .ok()
    );
    assert!(
        cm::holds::watch_withdraw(&host, &c.root, &target, 2, "wrong signal")
            .unwrap()
            .ok()
    );
    assert!(
        cm::holds::watch_add(&host, &c.root, &target, new, "2026-10-27T06:00Z")
            .unwrap()
            .ok()
    );
    sync(&at("2026-10-27T07:00:00Z"), &FakeForge::default(), &c.root).unwrap();
    assert!(cm::journal::check(&c.root, &campaign_state).is_empty());
    assert!(
        cm::holds::watch_withdraw(
            &at("2026-10-27T07:00:00Z"),
            &c.root,
            &target,
            3,
            "wrong signal"
        )
        .unwrap()
        .ok()
    );
}

#[test]
fn withdrawing_an_expired_watch_closes_its_hold() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/check";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    kickoff(&c, step);
    let target = parse_target(step, true).unwrap();
    assert!(
        cm::holds::watch_add(&host, &c.root, &target, "log:old", "2026-10-27T06:00Z")
            .unwrap()
            .ok()
    );
    let late = at("2026-10-27T07:00:00Z");
    sync(&late, &FakeForge::default(), &c.root).unwrap();
    let before = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        before.steps["check"].watches[0].status(late.now, &c.root),
        cm::state::WatchStatus::Expired
    );
    assert!(
        cm::holds::watch_withdraw(&late, &c.root, &target, 1, "wrong signal")
            .unwrap()
            .ok()
    );
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["check"].watches[0].status(late.now, &c.root),
        cm::state::WatchStatus::Withdrawn
    );
    assert_eq!(unit.steps["check"].unresolved_watches(&c.root).count(), 0);
    assert_eq!(
        plan::next_at(&c.root, None, None, late.now).unwrap().fields["watches"],
        serde_json::json!([])
    );
    assert_eq!(
        cm::lint::lint_at(&c.root, late.now).unwrap().fields["warnings"],
        serde_json::json!([])
    );
}

#[test]
fn state_watch_rows_preserve_the_base_wording_and_add_withdrawn() {
    let host = at("2026-10-28T07:00:00Z");
    let c = campaign(&host);
    let dir = c.schema_three_watches();
    let target = parse_target("01-a/u/check", true).unwrap();
    assert!(
        cm::holds::watch_add(
            &host,
            &c.root,
            &target,
            "log:withdrawn",
            "2026-10-29T06:00Z"
        )
        .unwrap()
        .ok()
    );
    assert!(
        cm::holds::watch_withdraw(&host, &c.root, &target, 4, "wrong signal")
            .unwrap()
            .ok()
    );
    let unit = store::load_unit(&dir).unwrap();
    let rendered = cm::render::unit(&unit);
    let rows: Vec<_> = rendered
        .lines()
        .filter(|line| line.starts_with("- check#"))
        .collect();
    assert_eq!(
        rows,
        [
            "- check#1: watch log:open by 2026-10-29T06:00Z, open",
            "- check#2: watch log:resolved by 2026-10-29T06:00Z, resolved 2026-10-26T09:00Z by 01-a/u/check/kickoff.md",
            "- check#3: watch log:expired by 2026-10-27T06:00Z, expired: unresolved since 2026-10-27T07:00Z",
            "- check#4: watch log:withdrawn by 2026-10-29T06:00:00Z, withdrawn 2026-10-28T07:00:00Z",
        ]
    );
}

#[test]
fn a_schema_three_watch_unit_lints_without_rewriting_its_state() {
    let host = at("2026-10-28T07:00:00Z");
    let c = campaign(&host);
    let dir = c.schema_three_watches();
    let json_before = fs::read(dir.join(".cm/state.json")).unwrap();
    let state_before = fs::read_to_string(dir.join("STATE.md")).unwrap();
    let unit = store::load_unit(&dir).unwrap();
    assert_eq!(unit.schema, 3);
    assert_eq!(cm::render::unit(&unit), state_before);
    let linted = cm::lint::lint_at(&c.root, host.now).unwrap();
    assert!(linted.ok(), "{:?}", linted.violations);
    assert_eq!(fs::read(dir.join(".cm/state.json")).unwrap(), json_before);
    assert_eq!(
        fs::read_to_string(dir.join("STATE.md")).unwrap(),
        state_before
    );
}

#[test]
fn card_watch_counts_and_rows_stay_bounded_and_prioritized() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/check";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    kickoff(&c, step);
    let target = parse_target(step, true).unwrap();
    for hour in [4, 1, 3, 2] {
        assert!(
            cm::holds::watch_add(
                &host,
                &c.root,
                &target,
                "log:open",
                &format!("2026-10-29T{hour:02}:00Z")
            )
            .unwrap()
            .ok()
        );
    }
    for hour in 0..18 {
        assert!(
            cm::holds::watch_add(
                &host,
                &c.root,
                &target,
                "log:expired",
                &format!("2026-10-27T{hour:02}:00Z")
            )
            .unwrap()
            .ok()
        );
    }
    for id in 23..=25 {
        assert!(
            cm::holds::watch_add(
                &host,
                &c.root,
                &target,
                "log:withdrawn",
                "2026-10-29T06:00Z"
            )
            .unwrap()
            .ok()
        );
        assert!(
            cm::holds::watch_withdraw(
                &at("2026-10-28T05:00:00Z"),
                &c.root,
                &target,
                id,
                "wrong signal"
            )
            .unwrap()
            .ok()
        );
    }
    let mut units = plan::load_units(&c.root).unwrap();
    units
        .get_mut("01-a/u")
        .unwrap()
        .steps
        .get_mut("check")
        .unwrap()
        .watches[4]
        .expired = Some("2026-10-28T06:00Z".to_owned());
    let next = plan::summary(&c.root, &units);
    let card = cm::render::card(
        &c.root,
        at("2026-10-28T07:00:00Z").now,
        "test",
        &units,
        &next,
    );
    let section = card
        .split_once("## Watches\n\n")
        .unwrap()
        .1
        .split("\n## ")
        .next()
        .unwrap();
    let lines: Vec<_> = section.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 12, "{section}");
    assert_eq!(
        lines[0],
        "- Counts: open 4; expired-unresolved 18; withdrawn-recent 3"
    );
    assert_eq!(lines[11], "- … and 15 more: see the unit STATE.md");
    let ids: Vec<u32> = lines[1..11]
        .iter()
        .map(|line| {
            line.split_once('#')
                .unwrap()
                .1
                .split_once(':')
                .unwrap()
                .0
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(ids, [2, 4, 3, 1, 5, 22, 21, 20, 19, 18]);
}

#[test]
fn card_watch_withdrawals_are_visible_for_twenty_four_hours() {
    let host = at("2026-10-26T04:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/check";
    assert!(declare(&host, &c, step, Lane::Pi, &[]).ok());
    kickoff(&c, step);
    let target = parse_target(step, true).unwrap();
    for id in [1, 2] {
        assert!(
            cm::holds::watch_add(
                &host,
                &c.root,
                &target,
                "log:withdrawn",
                "2026-10-29T06:00Z"
            )
            .unwrap()
            .ok()
        );
        let withdrawn = if id == 1 {
            "2026-10-26T07:00:00Z"
        } else {
            "2026-10-27T05:00:00Z"
        };
        assert!(
            cm::holds::watch_withdraw(&at(withdrawn), &c.root, &target, id, "wrong signal")
                .unwrap()
                .ok()
        );
    }
    let units = plan::load_units(&c.root).unwrap();
    let next = plan::summary(&c.root, &units);
    let boundary = cm::render::card(
        &c.root,
        at("2026-10-27T07:00:00Z").now,
        "test",
        &units,
        &next,
    );
    assert!(
        boundary
            .lines()
            .any(|line| line.starts_with("- 01-a/u/check#1: withdrawn,")),
        "{boundary}"
    );
    assert!(
        boundary
            .lines()
            .any(|line| line.starts_with("- 01-a/u/check#2: withdrawn,")),
        "{boundary}"
    );
    let card = cm::render::card(
        &c.root,
        at("2026-10-27T07:00:01Z").now,
        "test",
        &units,
        &next,
    );
    assert!(!card.contains("check#1"), "{card}");
    assert!(
        card.contains("- Counts: open 0; expired-unresolved 0; withdrawn-recent 1"),
        "{card}"
    );
    let state = fs::read_to_string(c.root.join("01-a/u/STATE.md")).unwrap();
    assert!(
        state.lines().any(|line| line
            == "- check#1: watch log:withdrawn by 2026-10-29T06:00:00Z, withdrawn 2026-10-26T07:00:00Z"),
        "{state}"
    );
}

#[test]
fn card_watch_rows_are_short_and_only_show_relevant_live_watches() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let live = "01-a/u/live";
    assert!(declare(&host, &c, live, Lane::Pi, &[]).ok());
    kickoff(&c, live);
    let target = parse_target(live, true).unwrap();
    let read = c.root.join(live).join("kickoff.md");
    let long = format!("log:{}\nsecond line", "界".repeat(200));
    for (signal, deadline) in [
        ("log:resolved", "2026-10-29T06:00Z"),
        ("log:withdrawn", "2026-10-29T06:00Z"),
        (long.as_str(), "2026-10-29T06:00Z"),
        ("log:expired", "2026-10-27T06:00Z"),
    ] {
        assert!(
            cm::holds::watch_add(&host, &c.root, &target, signal, deadline)
                .unwrap()
                .ok()
        );
    }
    assert!(
        cm::holds::watch_resolve(&host, &c.root, &target, 1, &read)
            .unwrap()
            .ok()
    );
    assert!(
        cm::holds::watch_withdraw(
            &at("2026-10-27T05:00:00Z"),
            &c.root,
            &target,
            2,
            "wrong signal"
        )
        .unwrap()
        .ok()
    );
    for (step, phase) in [
        ("01-a/u/finished", "done"),
        ("01-a/u/retired", "superseded"),
    ] {
        assert!(declare(&host, &c, step, Lane::Owner, &[]).ok());
        kickoff(&c, step);
        let target = parse_target(step, true).unwrap();
        assert!(
            cm::holds::watch_add(&host, &c.root, &target, "log:closed", "2026-10-29T06:00Z")
                .unwrap()
                .ok()
        );
        assert!(
            cm::holds::watch_withdraw(&host, &c.root, &target, 1, "wrong signal")
                .unwrap()
                .ok()
        );
        let closed = commands::advance(
            &host,
            &c.root,
            &target,
            &phase.parse().unwrap(),
            &Evidence::default(),
            Some(&c.root.join(step).join("kickoff.md")),
            None,
        )
        .unwrap();
        assert!(closed.ok(), "{:?}", closed.violations);
    }
    let units = plan::load_units(&c.root).unwrap();
    let next = plan::summary(&c.root, &units);
    let card = cm::render::card(
        &c.root,
        at("2026-10-27T07:00:00Z").now,
        "test",
        &units,
        &next,
    );
    assert!(!card.contains("live#1"), "{card}");
    assert!(!card.contains("finished#1"), "{card}");
    assert!(!card.contains("retired#1"), "{card}");
    let rows: Vec<_> = card
        .lines()
        .filter(|line| line.starts_with("- 01-a/u/live#"))
        .collect();
    assert_eq!(rows.len(), 3, "{card}");
    assert!(rows[0].starts_with("- 01-a/u/live#3: open, deadline 2026-10-29T06:00:00Z; "));
    assert!(rows[2].starts_with("- 01-a/u/live#2: withdrawn, deadline 2026-10-29T06:00:00Z; "));
    let preview = rows[0].split_once("; ").unwrap().1;
    assert_eq!(preview.chars().count(), 80);
    assert!(preview.ends_with('…'));
    assert!(
        rows[1]
            .starts_with("- 01-a/u/live#4: expired: unresolved, deadline 2026-10-27T06:00:00Z; ")
    );
    let state = fs::read_to_string(c.root.join("01-a/u/STATE.md")).unwrap();
    assert!(state.contains(&"界".repeat(200)), "{state}");
    assert!(
        state.contains("resolved 2026-10-26T08:00:00Z by 01-a/u/live/kickoff.md"),
        "{state}"
    );
    fs::remove_file(&read).unwrap();
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert!(cm::lint::unit_state_file(&c.root, &c.root.join("01-a/u"), &unit).is_empty());
    let reopened = cm::render::card(
        &c.root,
        at("2026-10-27T07:00:00Z").now,
        "test",
        &units,
        &next,
    );
    assert!(
        reopened
            .lines()
            .any(|line| line.starts_with("- 01-a/u/live#1: open, deadline 2026-10-29T06:00:00Z; ")),
        "{reopened}"
    );
}

#[test]
fn evidence_pinned_to_a_step_later_split_into_parts_goes_stale_until_a_part_is_pinned() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let candidate = "01-a/u/feature";
    assert!(declare(&host, &c, candidate, Lane::Pi, &[]).ok());
    assert!(declare_work(&host, &c, "01-a/u/run", Lane::Coordinator, &[], Work::Study).ok());
    kickoff(&c, candidate);
    kickoff(&c, "01-a/u/run");
    let pr = "https://github.com/dekopon-agents/dekopon/pull/759";
    open_pr(&host, &c, candidate, pr);
    let pinned = cm::ledger::evidence_pinned(
        &host,
        &c.root,
        &parse_target("01-a/u/run", true).unwrap(),
        "run-1",
        "Lab run.\n",
        &cm::ledger::PinArgs {
            candidate: Some("feature"),
            harness: None,
        },
    )
    .unwrap();
    assert!(pinned.ok(), "{:?}", pinned.violations);
    let evidence = c.root.join("01-a/u/run/evidence/run-1.md");
    assert!(finish(&c, "01-a/u/run", Some(&evidence)).ok());
    assert!(declare(&host, &c, "02-b/v/consumer", Lane::Pi, &["01-a/u/run"]).ok());
    kickoff(&c, "02-b/v/consumer");
    assert!(next_one(&c, "02-b/v/consumer").ok());
    let amendment = commands::Amendment {
        parts: vec!["p1".into(), "p2".into()],
        ..commands::Amendment::default()
    };
    let split = commands::amend(
        &host,
        &c.root,
        &parse_target(candidate, true).unwrap(),
        &amendment,
    )
    .unwrap();
    assert!(split.ok(), "{:?}", split.violations);
    assert_eq!(part_state(&c, candidate, "p1"), Phase::PrOpen);
    let head = store::load_unit(&c.root.join("01-a/u")).unwrap().steps["feature"].parts["p1"]
        .evidence
        .sha
        .clone()
        .unwrap();
    let mut forge = FakeForge::default();
    forge.pulls.insert(pr.into(), open(&head));
    sync(&host, &forge, &c.root).unwrap();
    let stale = lint(&c.root).unwrap();
    assert_eq!(rules(&stale), vec!["evidence-stale"]);
    assert!(
        stale.violations[0].message.contains("became multipart"),
        "{:?}",
        stale.violations
    );
    assert_eq!(rules(&next_one(&c, "02-b/v/consumer")), vec!["after-unmet"]);
    let renewed = cm::ledger::evidence_pinned(
        &host,
        &c.root,
        &parse_target("01-a/u/run", true).unwrap(),
        "run-2",
        "Lab run again.\n",
        &cm::ledger::PinArgs {
            candidate: Some("feature#p1"),
            harness: None,
        },
    )
    .unwrap();
    assert!(renewed.ok(), "{:?}", renewed.violations);
    assert!(lint(&c.root).unwrap().ok());
    assert!(next_one(&c, "02-b/v/consumer").ok());
}

fn multipart(host: &Fake, c: &Campaign, step: &str, parts: &[&str]) -> (String, Vec<String>) {
    assert!(declare(host, c, step, Lane::Pi, &[]).ok());
    kickoff(c, step);
    let worktree = c.root.parent().unwrap().join("wt");
    if !worktree.exists() {
        fs::create_dir_all(&worktree).unwrap();
        git(&worktree, &["init", "-q"]);
    }
    git(&worktree, &["commit", "-q", "--allow-empty", "-m", step]);
    let target = parse_target(step, true).unwrap();
    assert!(
        commands::launch(host, &c.root, &target, Some(&worktree))
            .unwrap()
            .ok()
    );
    let amendment = commands::Amendment {
        parts: parts.iter().map(|part| (*part).to_owned()).collect(),
        ..commands::Amendment::default()
    };
    assert!(
        commands::amend(host, &c.root, &target, &amendment)
            .unwrap()
            .ok()
    );
    let head = git(&worktree, &["rev-parse", "HEAD"]);
    let prs: Vec<String> = parts
        .iter()
        .enumerate()
        .map(|(n, _)| format!("https://github.com/dekopon-agents/dekopon/pull/{}", 800 + n))
        .collect();
    for (part, pr) in parts.iter().zip(&prs) {
        let opened = advance_part(
            host,
            c,
            step,
            part,
            "pr-open",
            Evidence {
                pr: Some(pr.clone()),
                sha: Some(head.clone()),
                ..Evidence::default()
            },
        );
        assert!(opened.ok(), "{:?}", opened.violations);
    }
    (head, prs)
}

#[test]
fn a_multipart_step_held_by_a_watch_deploys_once_the_watch_resolves() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/events";
    let (_, prs) = multipart(&host, &c, step, &["pr1", "pr2"]);
    let target = parse_target(step, true).unwrap();
    assert!(
        cm::holds::watch_add(
            &host,
            &c.root,
            &target,
            "log:github.event",
            "2026-10-27T06:00Z"
        )
        .unwrap()
        .ok()
    );
    let mut forge = FakeForge::default();
    forge.pulls.insert(prs[0].clone(), merged("aaa1"));
    forge.pulls.insert(prs[1].clone(), merged("bbb2"));
    deployed_release(&host, &c, &mut forge, &["aaa1", "bbb2"]);
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(part_state(&c, step, "pr1"), Phase::Deployed);
    assert_eq!(part_state(&c, step, "pr2"), Phase::Deployed);
    assert_eq!(state(&c, step), Phase::Released, "the watch holds the step");

    let read = c.root.join(step).join("evidence/event.md");
    fs::create_dir_all(read.parent().unwrap()).unwrap();
    fs::write(&read, "1 github.event record.\n").unwrap();
    let resolved = cm::holds::watch_resolve(&host, &c.root, &target, 1, &read).unwrap();
    assert!(resolved.ok(), "{:?}", resolved.violations);
    assert_eq!(state(&c, step), Phase::Deployed);
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(state(&c, step), Phase::Deployed);
    assert!(lint(&c.root).unwrap().ok());
}

#[test]
fn evidence_pinned_to_a_part_goes_stale_when_that_part_head_moves() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/events";
    let (head, prs) = multipart(&host, &c, step, &["pr1", "pr2"]);
    assert!(declare_work(&host, &c, "01-a/u/run", Lane::Coordinator, &[], Work::Study).ok());
    kickoff(&c, "01-a/u/run");
    let pin = |name: &str, candidate: &str| {
        cm::ledger::evidence_pinned(
            &host,
            &c.root,
            &parse_target("01-a/u/run", true).unwrap(),
            name,
            "Lab run.\n",
            &cm::ledger::PinArgs {
                candidate: Some(candidate),
                harness: None,
            },
        )
        .unwrap()
    };
    let other = "9".repeat(40);
    assert_eq!(
        rules(&pin("run-0", &format!("events@{other}"))),
        vec!["pin-revision"]
    );
    assert_eq!(rules(&pin("run-0", "events")), vec!["pin-revision"]);
    assert_eq!(
        rules(&pin("run-0", &format!("events#pr1@{other}"))),
        vec!["pin-revision"]
    );
    let pinned = pin("run-1", "events#pr1");
    assert!(pinned.ok(), "{:?}", pinned.violations);
    assert_eq!(pinned.fields["candidate"], format!("{step}#pr1@{head}"));
    let mut forge = FakeForge::default();
    forge.pulls.insert(prs[0].clone(), open(&"1".repeat(40)));
    forge.pulls.insert(prs[1].clone(), open(&head));
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(rules(&lint(&c.root).unwrap()), vec!["evidence-stale"]);
}

#[test]
fn a_fresh_pin_of_one_part_never_renews_a_stale_pin_of_its_sibling() {
    let host = at("2026-10-26T08:00:00Z");
    let c = campaign(&host);
    let step = "01-a/u/events";
    let (head, prs) = multipart(&host, &c, step, &["pr1", "pr2"]);
    assert!(declare_work(&host, &c, "01-a/u/run", Lane::Coordinator, &[], Work::Study).ok());
    assert!(declare(&host, &c, "02-b/v/consumer", Lane::Pi, &["01-a/u/run"]).ok());
    kickoff(&c, "01-a/u/run");
    kickoff(&c, "02-b/v/consumer");
    let pin = |name: &str, candidate: &str| {
        cm::ledger::evidence_pinned(
            &host,
            &c.root,
            &parse_target("01-a/u/run", true).unwrap(),
            name,
            "Lab run.\n",
            &cm::ledger::PinArgs {
                candidate: Some(candidate),
                harness: None,
            },
        )
        .unwrap()
    };
    assert!(pin("run-1", "events#pr1").ok());
    assert!(pin("run-2", "events#pr2").ok());
    let evidence = c.root.join("01-a/u/run/evidence/run-1.md");
    assert!(finish(&c, "01-a/u/run", Some(&evidence)).ok());
    assert!(next_one(&c, "02-b/v/consumer").ok());
    let mut forge = FakeForge::default();
    forge.pulls.insert(prs[0].clone(), open(&"1".repeat(40)));
    forge.pulls.insert(prs[1].clone(), open(&head));
    sync(&host, &forge, &c.root).unwrap();
    let stale = lint(&c.root).unwrap();
    assert_eq!(rules(&stale), vec!["evidence-stale"]);
    assert!(
        stale.violations[0].message.contains("run-1.md"),
        "{:?}",
        stale.violations
    );
    assert_eq!(rules(&next_one(&c, "02-b/v/consumer")), vec!["after-unmet"]);
}

#[test]
fn blocked_until_tag_is_listed_and_stays_blocked() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let release = "00-release/guest/0.7.0";
    let target = "01-a/u/S1";
    assert!(declare_release(&host, &c, release, "xrl/vm-runner", "guest-v{version}").ok());
    kickoff(&c, release);
    open_pr(
        &host,
        &c,
        release,
        "https://github.com/xrl/vm-runner/pull/5",
    );
    assert!(declare(&host, &c, target, Lane::Codex, &[]).ok());
    assert!(
        advance(
            &host,
            &c,
            target,
            "blocked:until:tag:guest@0.7.0",
            Evidence::default()
        )
        .ok()
    );
    let mut forge = FakeForge::default();
    forge.pulls.insert(
        "https://github.com/xrl/vm-runner/pull/5".into(),
        merged("m1"),
    );
    sync(&host, &forge, &c.root).unwrap();
    assert_eq!(
        plan::next(&c.root, None, None).unwrap().fields["unblock_now"],
        serde_json::json!([])
    );
    forge.tags.insert(
        ("xrl/vm-runner".into(), "guest-v0.7.0".into()),
        ["m1".to_owned()].into(),
    );
    sync(&host, &forge, &c.root).unwrap();
    let next = plan::next(&c.root, None, None).unwrap();
    assert_eq!(next.fields["unblock_now"][0]["target"], target);
    assert_eq!(
        next.fields["unblock_now"][0]["condition"],
        "tag:guest@0.7.0"
    );
    assert_eq!(
        state(&c, target),
        Phase::Blocked("until:tag:guest@0.7.0".into())
    );
}

#[test]
fn free_text_block_is_stale_after_25_hours_unless_later_title_names_step() {
    let host = at("2026-10-17T08:00:00Z");
    for (target, mention) in [
        ("01-a/u/S1", "01-a/u/S1"),
        ("01-a/u/S1", "01-a/u/S1."),
        ("01-a/u/S1", "01-a/u/S1..."),
        ("01-a/u/S1.", "`01-a/u/S1.`"),
        ("01-a/u/S1.", "`01-a/u/S1.`."),
        ("01-a/u/S1.", "01-a/u/S1.."),
        ("01-a/u/S1.", "01-a/u/S1...."),
    ] {
        let c = campaign(&host);
        assert!(declare(&host, &c, target, Lane::Codex, &[]).ok());
        assert!(advance(&host, &c, target, "blocked:plan-gate", Evidence::default()).ok());
        let later = at("2026-10-18T09:00:00Z");
        cm::journal::append(
            &c.root,
            &cm::journal::entry(
                "2026-10-18T07:00Z",
                &format!("checked {target}.other."),
                None,
            ),
        )
        .unwrap();
        let warnings = cm::lint::lint_at(&c.root, later.now).unwrap().fields["warnings"].clone();
        assert!(
            warnings
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap().starts_with("block-stale:"))
        );
        cm::journal::append(
            &c.root,
            &cm::journal::entry("2026-10-18T08:00Z", &format!("checked {mention}"), None),
        )
        .unwrap();
        let warnings = cm::lint::lint_at(&c.root, later.now).unwrap().fields["warnings"].clone();
        assert!(
            !warnings
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap().starts_with("block-stale:"))
        );
    }
}

#[test]
fn blocked_until_epoch_reads_crlf_and_requires_an_exact_closing_delimiter() {
    let host = at("2026-10-17T08:00:00Z");
    for (manifest, met) in [
        ("---\r\nstatus: WORKING\r\n---\r\n", true),
        ("---\nstatus: WORKING\n---invalid\n", false),
    ] {
        let c = campaign(&host);
        let target = "01-a/u/S1";
        assert!(declare(&host, &c, target, Lane::Codex, &[]).ok());
        assert!(
            advance(
                &host,
                &c,
                target,
                "blocked:until:epoch:WORKING",
                Evidence::default()
            )
            .ok()
        );
        fs::write(c.root.join("EPOCH.md"), manifest).unwrap();
        let next = plan::next(&c.root, None, None).unwrap();
        assert_eq!(
            next.fields["unblock_now"].as_array().unwrap().len(),
            usize::from(met)
        );
        let forge = FakeForge::default();
        let journal_before = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
        let first = sync(&host, &forge, &c.root).unwrap();
        assert!(first.ok(), "{:?}", first.violations);
        assert_eq!(first.fields["moves"], serde_json::json!([]));
        let journal_after = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
        let appended = journal_after.strip_prefix(&journal_before).unwrap();
        if met {
            let expected = cm::journal::entry(
                "2026-10-17T08:00Z",
                "cm sync: 0 move(s) from GitHub",
                Some("- unblock now 01-a/u/S1: epoch:WORKING holds; still blocked"),
            );
            assert_eq!(appended.trim_start_matches('\n'), expected);
        } else {
            assert_eq!(appended, "");
        }
        let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
        let blocked = card
            .split_once("## Blocked\n")
            .unwrap()
            .1
            .split("\n## ")
            .next()
            .unwrap();
        assert_eq!(
            blocked.trim(),
            format!(
                "1. `{target}` blocked:until:epoch:WORKING since 2026-10-17T08:00:00Z; condition {} — `{}`",
                if met { "holds" } else { "does not hold" },
                if met {
                    format!("cm unblock {target}")
                } else {
                    "cm next".to_owned()
                }
            )
        );
        let second = sync(&host, &forge, &c.root).unwrap();
        assert!(second.ok(), "{:?}", second.violations);
        assert_eq!(second.fields["moves"], serde_json::json!([]));
        assert!(!second.fields.contains_key("journal"));
        assert_eq!(
            fs::read_to_string(c.root.join("JOURNAL.md")).unwrap(),
            journal_after
        );
    }
}

#[test]
fn blocked_until_epoch_and_removed_owner_heading_use_current_files() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    fs::write(
        c.root.join("OWNER-QUEUE.md"),
        "# Owner queue\n\n## 2. Decision\n",
    )
    .unwrap();
    for (target, condition) in [
        ("01-a/u/epoch", "epoch:WORKING"),
        ("01-a/u/owner", "owner-queue:2"),
    ] {
        assert!(declare(&host, &c, target, Lane::Codex, &[]).ok());
        assert!(
            advance(
                &host,
                &c,
                target,
                &format!("blocked:until:{condition}"),
                Evidence::default()
            )
            .ok()
        );
    }
    fs::write(c.root.join("EPOCH.md"), "---\nstatus: PLANNING\n---\n").unwrap();
    fs::write(
        c.root.join("OWNER-QUEUE.md"),
        "# Owner queue\n\n## 2. Decision\n",
    )
    .unwrap();
    assert_eq!(
        plan::next(&c.root, None, None).unwrap().fields["unblock_now"],
        serde_json::json!([])
    );
    fs::write(c.root.join("EPOCH.md"), "---\nstatus: WORKING\n---\n").unwrap();
    fs::write(
        c.root.join("OWNER-QUEUE.md"),
        "# Owner queue\n\n## 20. Other decision\n",
    )
    .unwrap();
    let next = plan::next(&c.root, None, None).unwrap();
    assert_eq!(next.fields["unblock_now"].as_array().unwrap().len(), 2);
    assert_eq!(
        plan::next(&c.root, None, Some(Lane::Pi)).unwrap().fields["unblock_now"],
        serde_json::json!([])
    );
    fs::remove_file(c.root.join("OWNER-QUEUE.md")).unwrap();
    assert_eq!(
        plan::next(&c.root, None, None).unwrap().fields["unblock_now"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn mac_lane_fixture_only_unblocks_dated_done_items() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    fs::write(
        c.root.join("MAC-LANE.md"),
        include_str!("fixtures/mac-lane/MAC-LANE.md"),
    )
    .unwrap();
    for number in 1..=7 {
        let target = format!("01-a/u/item-{number}");
        assert!(declare(&host, &c, &target, Lane::Codex, &[]).ok());
        assert!(
            advance(
                &host,
                &c,
                &target,
                &format!("blocked:until:mac-lane:{number}"),
                Evidence::default(),
            )
            .ok()
        );
        let target = parse_target(&target, true).unwrap();
        let outcome = commands::unblock(&host, &c.root, &target, None).unwrap();
        assert_eq!(
            outcome.ok(),
            matches!(number, 1 | 3),
            "Mac lane item {number}"
        );
    }
}

#[test]
fn mac_lane_completion_releases_every_matching_wait_after_reload() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    let mac_lane = c.root.join("MAC-LANE.md");
    let same_item = ["01-a/u/first", "02-other/v/second"];
    let unrelated = "01-a/u/unrelated";
    let pending = "44. **PARTIAL 2026-10-17** (working). **Run Rust tests**\n45. **Other work**\n";
    fs::write(&mac_lane, pending).unwrap();
    for (target, number) in same_item
        .into_iter()
        .map(|target| (target, 44))
        .chain([(unrelated, 45)])
    {
        assert!(declare(&host, &c, target, Lane::Codex, &[]).ok());
        assert!(
            advance(
                &host,
                &c,
                target,
                &format!("blocked:until:mac-lane:{number}"),
                Evidence::default()
            )
            .ok()
        );
    }
    let offered = || {
        let result = plan::next(&c.root, None, None).unwrap();
        result.fields["unblock_now"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["target"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for ledger in [
        "",
        pending,
        "44. **HELD 2026-10-17** **Run Rust tests**\n",
        "44. **DONE yesterday** **Run Rust tests**\n",
        "44. **DONE 2026-02-30:** **Run Rust tests**\n",
        "44. **DONE 2026-10-17::** **Run Rust tests**\n",
        "44. **DONE 2026-10-17** **Run Rust tests**\n44. **Duplicate**\n",
    ] {
        fs::write(&mac_lane, ledger).unwrap();
        assert!(offered().is_empty(), "{ledger}");
    }
    fs::remove_file(&mac_lane).unwrap();
    assert!(offered().is_empty());
    fs::write(&mac_lane, pending).unwrap();
    assert!(
        cm::ledger::mac_lane_done(&host, &c.root, 44, "Compared head and base")
            .unwrap()
            .ok()
    );
    assert_eq!(offered(), same_item);
    for target in same_item {
        let parsed = parse_target(target, true).unwrap();
        assert!(
            cm::commands::unblock(&host, &c.root, &parsed, None)
                .unwrap()
                .ok()
        );
        assert_eq!(state(&c, target), Phase::Drafted);
        assert!(
            !cm::commands::unblock(&host, &c.root, &parsed, None)
                .unwrap()
                .ok()
        );
    }
    assert!(offered().is_empty());
    assert_eq!(
        state(&c, unrelated),
        Phase::Blocked("until:mac-lane:45".into())
    );
}

#[test]
fn blocked_until_short_step_resolves_against_its_unit() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/S1", Lane::Codex, &[]).ok());
    assert!(declare(&host, &c, "01-a/u/S2", Lane::Codex, &[]).ok());
    assert!(
        advance(
            &host,
            &c,
            "01-a/u/S2",
            "blocked:until:pr-open:S1",
            Evidence::default()
        )
        .ok()
    );
    assert_eq!(
        state(&c, "01-a/u/S2"),
        Phase::Blocked("until:pr-open:01-a/u/S1".into())
    );
    for invalid in [
        "blocked:until:",
        "blocked:until:epoch:OPEN",
        "blocked:until:pin:S1@abcdef0",
        "blocked:until:owner-queue:0",
        "blocked:until:owner-queue:+2",
        "blocked:until:mac-lane:0",
        "blocked:until:mac-lane:+44",
    ] {
        assert!(invalid.parse::<Phase>().is_err(), "{invalid}");
    }
}

#[test]
fn kickoff_parts_require_declaration_or_a_journaled_exception() {
    let host = at("2026-10-28T09:00:00Z");
    for label in ["Parts", "Slices"] {
        let c = campaign(&host);
        let target = "01-a/u/S1";
        assert!(declare(&host, &c, target, Lane::Codex, &[]).ok());
        kickoff(&c, target);
        fs::write(
            c.root.join(target).join("kickoff.md"),
            format!("{label}: b1, b2, b3\n"),
        )
        .unwrap();
        let parsed = parse_target(target, false).unwrap();
        let before = store::load_unit(&c.root.join("01-a/u")).unwrap();
        let refused = commands::launch(&host, &c.root, &parsed, None).unwrap();
        assert_eq!(rules(&refused), vec!["parts-undeclared"]);
        assert_eq!(store::load_unit(&c.root.join("01-a/u")).unwrap(), before);
        for reason in ["", "   ", "reason\nforged entry"] {
            let remote = commands::Remote {
                no_parts: Some(reason.into()),
                ..Default::default()
            };
            assert_eq!(
                rules(&commands::launch_remote(&host, &c.root, &parsed, None, &remote).unwrap()),
                vec!["parts-undeclared"]
            );
        }
        let remote = commands::Remote {
            no_parts: Some("kickoff lists alternatives".into()),
            ..Default::default()
        };
        let launched = commands::launch_remote(&host, &c.root, &parsed, None, &remote).unwrap();
        assert!(launched.ok(), "{:?}", launched.violations);
        let journal = fs::read_to_string(c.root.join("JOURNAL.md")).unwrap();
        assert!(
            journal
                .lines()
                .any(|line| line == "- no-parts: kickoff lists alternatives")
        );
    }
}

#[test]
fn init_parts_use_amend_semantics_and_allow_launch() {
    let host = at("2026-10-28T09:00:00Z");
    let c = campaign(&host);
    let target = "01-a/u/S1";
    let declaration = Declaration {
        lane: Some(Lane::Codex),
        parts: vec!["b1".into(), "b2".into(), "b3".into()],
        ..Default::default()
    };
    assert!(
        commands::declare(&host, &c.root.join(target), &declaration)
            .unwrap()
            .ok()
    );
    kickoff(&c, target);
    fs::write(
        c.root.join(target).join("kickoff.md"),
        "Parts: b1, b2, b3\n",
    )
    .unwrap();
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(unit.steps["S1"].parts.len(), 3);
    assert!(
        unit.steps["S1"]
            .parts
            .values()
            .all(|part| part.state == Phase::Launched)
    );
    assert!(
        commands::declare(&host, &c.root.join(target), &declaration)
            .unwrap()
            .ok()
    );
    assert!(
        commands::launch(&host, &c.root, &parse_target(target, false).unwrap(), None)
            .unwrap()
            .ok()
    );
}

#[test]
fn init_retries_reject_duplicate_parts_and_accept_reordered_parts() {
    let host = at("2026-10-28T09:00:00Z");
    let c = campaign(&host);
    let target = c.root.join("01-a/u/S1");
    let mut declaration = Declaration {
        lane: Some(Lane::Codex),
        parts: vec!["a".into(), "b".into()],
        ..Default::default()
    };
    assert!(
        commands::declare(&host, &target, &declaration)
            .unwrap()
            .ok()
    );
    declaration.parts = vec!["b".into(), "a".into()];
    assert!(
        commands::declare(&host, &target, &declaration)
            .unwrap()
            .ok()
    );
    declaration.parts = vec!["a".into(), "a".into()];
    let refused = commands::declare(&host, &target, &declaration).unwrap();
    assert_eq!(rules(&refused), vec!["part-name"]);
}

#[test]
fn init_rejects_invalid_parts_before_writing_state() {
    let host = at("2026-10-28T09:00:00Z");
    let c = campaign(&host);
    for (target, lane, work, parts, rule) in [
        (
            "01-a/u/S1",
            Lane::Codex,
            Work::Code,
            vec!["a", "a"],
            "part-name",
        ),
        (
            "01-a/u/S2",
            Lane::Codex,
            Work::Code,
            vec!["bad/name"],
            "part-name",
        ),
        (
            "01-a/u/S3",
            Lane::Owner,
            Work::Code,
            vec!["a"],
            "part-target",
        ),
        (
            "01-a/u/S4",
            Lane::Codex,
            Work::Study,
            vec!["a"],
            "part-target",
        ),
        (
            "00-release/cm/0.8.0",
            Lane::Codex,
            Work::Code,
            vec!["a"],
            "part-target",
        ),
    ] {
        let declaration = Declaration {
            lane: Some(lane),
            work,
            parts: parts.into_iter().map(str::to_owned).collect(),
            ..Default::default()
        };
        let outcome = commands::declare(&host, &c.root.join(target), &declaration).unwrap();
        assert_eq!(rules(&outcome), vec![rule]);
        assert!(!c.root.join(target).exists());
    }
}

#[test]
#[cfg(unix)]
fn sync_completes_and_writes_card_with_an_invalid_mac_lane() {
    for (lane, rule) in [
        (
            b"# Mac lane queue\n\n4294967296. Pending\n".as_slice(),
            "mac-lane-number",
        ),
        (
            b"# Mac lane queue\n\n2. **DONE 2000-01-01**\n".as_slice(),
            "mac-lane-number",
        ),
        (
            b"# Mac lane queue\n\n1. **DONE 2000-01-01**\n1. **DONE 2000-01-01**\n".as_slice(),
            "mac-lane-number",
        ),
        (
            b"# Mac lane queue\n\n1. **Pending** \xff\n".as_slice(),
            "mac-lane-unreadable",
        ),
    ] {
        let host = at("2000-01-02T00:00:00Z");
        let c = campaign(&host);
        let target = "01-a/u/S1";
        assert!(declare(&host, &c, target, Lane::Pi, &[]).ok());
        kickoff(&c, target);
        open_pr(&host, &c, target, "https://github.com/o/r/pull/1");
        fs::write(c.root.join("MAC-LANE.md"), lane).unwrap();
        fs::write(c.root.join("CARD.md"), "Stale card.\n").unwrap();
        let before = fs::read(c.root.join("JOURNAL.md")).unwrap();
        let gh = support::FakeGh::new(
            r#"if [ "$2" = rate_limit ]; then exit 1; fi
echo '{"state":"closed","merged":true,"merge_commit_sha":"abc123"}'
"#,
        );
        let output = Command::new(env!("CARGO_BIN_EXE_cm"))
            .arg("-C")
            .arg(&c.root)
            .args(["sync", "--json"])
            .env("PATH", gh.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["ok"], true);
        assert!(result["journal"].is_string());
        assert_eq!(state(&c, target), Phase::Merged);
        assert_ne!(fs::read(c.root.join("JOURNAL.md")).unwrap(), before);
        let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
        assert_eq!(
            card.lines()
                .filter(|line| *line == "Mac lane: invalid, see cm lint")
                .count(),
            1
        );
        let linted = lint(&c.root).unwrap();
        assert_eq!(rules(&linted), vec![rule], "{:?}", linted.violations);
    }
}

#[test]
fn reviewer_wait_timers_include_parts_filter_scope_and_only_warn_in_lint() {
    let host = at("2026-10-17T10:00Z");
    let c = campaign(&host);
    c.review_blocks(&host);
    let next = plan::next_at(&c.root, None, None, host.now()).unwrap();
    assert!(next.ok(), "{:?}", next.violations);
    let waits = next.fields["review_waits"].as_array().unwrap();
    assert_eq!(waits.len(), 4);
    assert_eq!(waits[0]["waited_seconds"], 0);
    assert_eq!(waits[1]["waited_seconds"], 7200);
    assert_eq!(waits[1]["part"], serde_json::Value::Null);
    assert_eq!(waits[1]["reason"], "EVIDENCE-BLOCKED");
    assert_eq!(waits[2]["part"], "core");
    assert!(waits[1]["pr"].is_null());
    assert!(waits[1]["head"].is_null());
    assert_eq!(waits[2]["head"], "a".repeat(40));
    assert_eq!(waits[3]["reason"], "EVIDENCE-BLOCKED");
    let filtered = plan::next_at(
        &c.root,
        Some(&parse_target("01-a/u/REVIEW", true).unwrap()),
        Some(Lane::Codex),
        host.now(),
    )
    .unwrap();
    assert_eq!(filtered.fields["review_waits"].as_array().unwrap().len(), 3);
    let linted = cm::lint::lint_at(&c.root, host.now()).unwrap();
    assert!(linted.ok(), "{:?}", linted.violations);
    assert_eq!(
        linted.fields["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|warning| warning.as_str().unwrap().starts_with("reviewer-blocked:"))
            .count(),
        4
    );
}

#[test]
fn adding_parts_to_a_blocked_step_preserves_the_review_wait_start() {
    let host = at("2026-10-17T08:00:00Z");
    let c = campaign(&host);
    c.next_actions(&host);
    let target = parse_target("01-a/u/DIRTY", true).unwrap();
    let blocked = commands::advance(
        &host,
        &c.root,
        &target,
        &Phase::Blocked("REVIEW_BLOCKED".into()),
        &Evidence::default(),
        None,
        None,
    )
    .unwrap();
    assert!(blocked.ok(), "{:?}", blocked.violations);
    let later = at("2026-10-17T08:01:12Z");
    let before = plan::next_at(&c.root, None, None, later.now()).unwrap();
    assert_eq!(before.fields["review_waits"][0]["waited_seconds"], 72);
    let amended = commands::amend(
        &at("2026-10-17T08:01:00Z"),
        &c.root,
        &target,
        &commands::Amendment {
            parts: vec!["one".into(), "two".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(amended.ok(), "{:?}", amended.violations);
    let after = plan::next_at(&c.root, None, None, later.now()).unwrap();
    assert_eq!(after.fields["review_waits"][0]["waited_seconds"], 72);
    assert_eq!(
        after.fields["review_waits"][0]["since"],
        before.fields["review_waits"][0]["since"]
    );
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    assert_eq!(
        unit.steps["DIRTY"].track.blocked_from,
        Some(Phase::Launched)
    );
}

fn launch_for(host: &Fake, c: &Campaign, step: &str, coordinator: &str) -> String {
    kickoff(c, step);
    let outcome = commands::launch_remote(
        host,
        &c.root,
        &parse_target(step, true).unwrap(),
        None,
        &commands::Remote {
            coordinator: Some(coordinator.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(outcome.ok(), "{:?}", outcome.violations);
    outcome.fields["attempt"]["claim"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn attempt_action(
    host: &Fake,
    c: &Campaign,
    step: &str,
    claim: Option<&str>,
    act: cm::attempt::Act,
) {
    let outcome = cm::attempt::attempt(
        host,
        &c.root,
        &parse_target(step, true).unwrap(),
        claim,
        &act,
    )
    .unwrap();
    assert!(outcome.ok(), "{:?}", outcome.violations);
}

#[cfg(unix)]
#[test]
fn sync_opens_only_launched_steps_with_an_open_pr_for_their_recorded_branch() {
    use cm::attempt::Act;

    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const OPEN: &str = "01-a/u/open";
    const MISSING: &str = "01-a/u/missing";
    const NO_BRANCH: &str = "01-a/u/legacy";
    const INVALID: &str = "01-a/u/invalid";
    const MULTIPART: &str = "01-a/u/multipart";
    const PR: &str = "https://github.com/o/r/pull/7";
    let host = at("2026-11-22T18:00:00Z");
    let c = campaign(&host);
    for (step, lane, branch) in [
        (OPEN, Lane::Codex, Some("work/open")),
        (MISSING, Lane::ClaudeCloud, Some("work/missing")),
        (NO_BRANCH, Lane::Codex, None),
        (INVALID, Lane::ClaudeCloud, Some("work/invalid")),
        (MULTIPART, Lane::Codex, Some("work/open")),
    ] {
        let parts = if step == MULTIPART {
            vec!["one".into(), "two".into()]
        } else {
            Vec::new()
        };
        let declared = commands::declare(
            &host,
            &c.root.join(step),
            &Declaration {
                lane: Some(lane),
                parts,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(declared.ok(), "{:?}", declared.violations);
        let claim = launch_for(&host, &c, step, "session_current");
        for (kind, id) in [("repo", Some("o/r")), ("branch", branch)] {
            if let Some(id) = id {
                attempt_action(
                    &host,
                    &c,
                    step,
                    Some(&claim),
                    Act::Begin { kind: kind.into() },
                );
                attempt_action(
                    &host,
                    &c,
                    step,
                    Some(&claim),
                    Act::Record {
                        kind: kind.into(),
                        id: id.into(),
                    },
                );
            }
        }
    }
    let gh = support::FakeGh::new(&format!(
        r#"
case "$*" in
    'api --method GET repos/o/r/pulls -f state=open -f head=o:work/open -f per_page=2')
        echo '[{{"html_url":"{PR}"}}]' ;;
    'api --method GET repos/o/r/pulls -f state=open -f head=o:work/missing -f per_page=2')
        echo '[]' ;;
    'api --method GET repos/o/r/pulls -f state=open -f head=o:work/invalid -f per_page=2')
        echo '[{{"html_url":"https://github.com/o/r/pull/8"}}]' ;;
    'api repos/o/r/pulls/7 --include')
        echo '{{"state":"open","merged":false,"merge_commit_sha":null,"head":{{"sha":"{HEAD}"}}}}' ;;
    'api repos/o/r/pulls/8 --include')
        echo '{{"state":"open","merged":false,"merge_commit_sha":null,"head":{{"sha":"abcdefg"}}}}' ;;
    *) echo "$*" >&2; exit 1 ;;
esac
"#
    ));
    let synced = sync(
        &host,
        &Gh {
            program: gh.program(),
            timeout: std::time::Duration::from_secs(5),
        },
        &c.root,
    )
    .unwrap();
    assert!(synced.ok(), "{:?}", synced.violations);
    assert_eq!(synced.fields["moves"].as_array().unwrap().len(), 1);
    assert_eq!(synced.fields["moves"][0]["to"], "pr-open");
    let unit = store::load_unit(&c.root.join("01-a/u")).unwrap();
    let opened = &unit.steps["open"].track;
    assert_eq!(opened.state, Phase::PrOpen);
    assert_eq!(opened.evidence.pr.as_deref(), Some(PR));
    assert_eq!(opened.evidence.sha.as_deref(), Some(HEAD));
    for step in [MISSING, NO_BRANCH, INVALID, MULTIPART] {
        assert_eq!(state(&c, step), Phase::Launched);
    }
    assert_eq!(
        synced.fields["pr_discovery_warnings"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

fn coordinator_cm(c: &Campaign, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cm"));
    command
        .arg("-C")
        .arg(&c.root)
        .args(args)
        .env("CLAUDE_CODE_REMOTE_SESSION_ID", "cse_current")
        .env_remove("CM_CODEX_WEEKLY_PCT");
    command
}

#[test]
#[cfg(unix)]
fn next_act_orders_coordinator_actions_and_matches_the_card_until_they_clear() {
    use cm::attempt::Act;

    const REVIEW: &str = "01-a/u/review";
    const PACKET: &str = "01-a/u/packet";
    const STALL: &str = "01-a/u/stalled";
    const EARLIER: &str = "01-a/u/earlier";
    const PR: &str = "https://github.com/o/r/pull/1";

    let host = Fake {
        now: Timestamp::now(),
    };
    let old = Fake {
        now: host.now - jiff::SignedDuration::from_hours(3),
    };
    let c = campaign(&old);
    // A model lane: the merge gate, and so review-owed, holds its PR.
    assert!(declare(&host, &c, REVIEW, Lane::Coordinator, &[]).ok());
    kickoff(&c, REVIEW);
    open_pr(&host, &c, REVIEW, PR);
    // The in-process launch claimed it with no session label; this session holds it.
    attempt_action(
        &host,
        &c,
        REVIEW,
        None,
        Act::Claim {
            coordinator: "session_current".into(),
            expect: 1,
        },
    );
    assert!(declare(&host, &c, PACKET, Lane::Codex, &["pr-open:review"]).ok());
    assert!(declare(&old, &c, STALL, Lane::ClaudeCloud, &[]).ok());
    let stall_claim = launch_for(&old, &c, STALL, "session_current");
    assert!(declare(&host, &c, EARLIER, Lane::Codex, &[]).ok());
    launch_for(&host, &c, EARLIER, "session_earlier");
    for (step, after) in [
        ("left", &["review"][..]),
        ("right", &["review"]),
        ("join", &["left", "right"]),
        ("packet-dependent", &["packet"]),
        ("packet-leaf", &["packet-dependent"]),
        ("stall-dependent", &["stalled"]),
    ] {
        let step = format!("01-a/u/{step}");
        assert!(declare(&host, &c, &step, Lane::Codex, after).ok());
        if !step.ends_with("/join") {
            kickoff(&c, &step);
        }
    }

    let regular = coordinator_cm(&c, &["next", "--json"]).output().unwrap();
    assert!(regular.status.success(), "{regular:?}");
    let regular: serde_json::Value = serde_json::from_slice(&regular.stdout).unwrap();
    let outcome = coordinator_cm(&c, &["next", "--act", "--json"])
        .output()
        .unwrap();
    assert_eq!(outcome.status.code(), Some(1), "{outcome:?}");
    let act: serde_json::Value = serde_json::from_slice(&outcome.stdout).unwrap();
    assert_eq!(regular["actionable"], act["actionable"]);
    let actions = act["actionable"].as_array().unwrap();
    let order: Vec<_> = actions
        .iter()
        .map(|action| {
            (
                action["kind"].as_str().unwrap(),
                action["waiting_count"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        order,
        [
            ("review-owed", 3),
            ("missing-kickoff", 2),
            ("stalled-attempt", 1),
            ("earlier-coordinator", 0),
        ]
    );

    let text = coordinator_cm(&c, &["next", "--act"]).output().unwrap();
    assert_eq!(text.status.code(), Some(1), "{text:?}");
    let lines = String::from_utf8(text.stdout).unwrap();
    assert_eq!(lines.lines().count(), actions.len());
    for (line, action) in lines.lines().zip(actions) {
        let kind = action["kind"].as_str().unwrap();
        let target = action["target"].as_str().unwrap();
        assert!(line.starts_with(&format!("{kind} {target}:")), "{line}");
        assert!(line.contains(action["since"].as_str().unwrap()), "{line}");
        assert!(
            line.ends_with(&format!("`{}`", action["command"].as_str().unwrap())),
            "{line}"
        );
    }

    let units = plan::load_units(&c.root).unwrap();
    let head = plan::track(&units, REVIEW)
        .unwrap()
        .evidence
        .sha
        .clone()
        .unwrap();
    let gh = support::FakeGh::new(&format!(
        r#"case "$*" in
    'api repos/o/r/pulls/1 --include')
        echo '{{"state":"open","merged":false,"merge_commit_sha":null,"head":{{"sha":"{head}"}}}}' ;;
    *) echo "$*" >&2; exit 1 ;;
esac"#
    ));
    let sync_card = || {
        let synced = coordinator_cm(&c, &["sync"])
            .env("PATH", gh.path())
            .output()
            .unwrap();
        assert!(synced.status.success(), "{synced:?}");
        fs::read_to_string(c.root.join("CARD.md")).unwrap()
    };
    let card = sync_card();
    // The card counts what any reader sees: another session's claim is this session's action.
    let shared = actions
        .iter()
        .filter(|action| action["kind"] != "earlier-coordinator")
        .count();
    assert_eq!(shared, lines.lines().count() - 1);
    assert_eq!(
        card.lines().find(|line| line.starts_with("Actionable: ")),
        Some(
            format!(
                "Actionable: {shared} (oldest: {})",
                cm::host::instant(old.now)
            )
            .as_str()
        )
    );

    let deadline = (Timestamp::now() + jiff::SignedDuration::from_secs(1)).to_string();
    let waited = coordinator_cm(
        &c,
        &[
            "review",
            "wait",
            REVIEW,
            "--head",
            &head,
            "--reviewer",
            "astra",
            "--deadline",
            &deadline,
        ],
    )
    .output()
    .unwrap();
    assert_eq!(waited.status.code(), Some(3), "{waited:?}");
    kickoff(&c, PACKET);
    attempt_action(
        &host,
        &c,
        STALL,
        Some(&stall_claim),
        Act::End {
            outcome: cm::state::AttemptOutcome::Unknown,
            file: None,
            at: None,
        },
    );
    attempt_action(
        &host,
        &c,
        EARLIER,
        None,
        Act::Claim {
            coordinator: "session_current".into(),
            expect: 1,
        },
    );
    // The written kickoff makes the packet launchable, and the ended attempt owes its restart.
    let owed = coordinator_cm(&c, &["next", "--act", "--json"])
        .output()
        .unwrap();
    assert_eq!(owed.status.code(), Some(1), "{owed:?}");
    let owed: serde_json::Value = serde_json::from_slice(&owed.stdout).unwrap();
    let owed: Vec<_> = owed["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| {
            (
                action["kind"].as_str().unwrap().to_owned(),
                action["command"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        owed,
        [
            (
                "launchable-not-launched".to_owned(),
                format!("cm launch {PACKET}")
            ),
            (
                "attempt-ended".to_owned(),
                format!("cm attempt {STALL} restart --lane claude-cloud")
            ),
        ]
    );
    launch_for(&host, &c, PACKET, "session_current");
    attempt_action(
        &host,
        &c,
        STALL,
        Some(&stall_claim),
        Act::Restart {
            lane: Lane::ClaudeCloud,
            file: None,
        },
    );
    let clear = coordinator_cm(&c, &["next", "--act"]).output().unwrap();
    assert!(clear.status.success(), "{clear:?}");
    assert!(clear.stdout.is_empty(), "{clear:?}");
    assert!(
        sync_card()
            .lines()
            .any(|line| line == "Actionable: 0 (oldest: —)")
    );
}

#[test]
fn attempt_stall_limits_default_to_two_hours_and_apply_to_the_configured_lane() {
    let host = at("2026-11-22T16:00:00Z");
    let late = at("2026-11-22T18:30:00Z");
    let c = campaign(&host);
    for (target, lane) in [
        ("01-a/u/cloud", Lane::ClaudeCloud),
        ("01-a/u/fable", Lane::Fable),
    ] {
        assert!(declare(&host, &c, target, lane, &[]).ok());
        launch_for(&host, &c, target, "session_current");
    }
    let limits = c.root.join("LIMITS.toml");
    let original = fs::read_to_string(&limits).unwrap();
    let default = plan::next_at(&c.root, None, None, late.now).unwrap();
    assert_eq!(default.fields["stalled"][0]["limit_hours"], 2.0);
    assert_eq!(default.fields["stalled"][1]["limit_hours"], 2.0);

    fs::write(
        &limits,
        format!("{original}\nclaude_cloud_stall_hours = 3\n"),
    )
    .unwrap();
    let configured = plan::next_at(&c.root, None, None, late.now).unwrap();
    assert_eq!(configured.fields["stalled"].as_array().unwrap().len(), 1);
    assert_eq!(configured.fields["stalled"][0]["target"], "01-a/u/fable");
}

#[cfg(unix)]
#[test]
fn the_attempt_stall_clock_is_the_steps_own_since_so_unblock_resets_it_and_a_reclaim_does_not() {
    use cm::attempt::Act;

    const STEP: &str = "01-a/u/cloud";
    let launched = at("2026-11-22T10:00:00Z");
    let unblocked = at("2026-11-22T15:00:00Z");
    let reclaimed = at("2026-11-22T16:30:00Z");
    let c = campaign(&launched);
    assert!(declare(&launched, &c, STEP, Lane::ClaudeCloud, &[]).ok());
    launch_for(&launched, &c, STEP, "session_first");
    let blocked = advance(
        &launched,
        &c,
        STEP,
        "blocked:waiting-on-a-person",
        Evidence::default(),
    );
    assert!(blocked.ok(), "{:?}", blocked.violations);
    let cleared = c.root.join("01-a/u/cloud/evidence/cleared.md");
    fs::create_dir_all(cleared.parent().unwrap()).unwrap();
    fs::write(&cleared, "the person answered\n").unwrap();
    let back = commands::unblock(
        &unblocked,
        &c.root,
        &parse_target(STEP, false).unwrap(),
        Some(&cleared),
    )
    .unwrap();
    assert!(back.ok(), "{:?}", back.violations);

    // An hour after the unblock the step is inside its two hours, though its claim is six hours old.
    let quiet = plan::next_at(&c.root, None, None, at("2026-11-22T16:00:00Z").now).unwrap();
    assert!(
        quiet.fields["stalled"].as_array().unwrap().is_empty(),
        "{:?}",
        quiet.fields["stalled"]
    );

    // A successor's re-claim does not restart the clock: it still runs from the unblock.
    attempt_action(
        &reclaimed,
        &c,
        STEP,
        None,
        Act::Claim {
            coordinator: "session_second".into(),
            expect: 1,
        },
    );
    let stalled = plan::next_at(&c.root, None, None, at("2026-11-22T17:30:00Z").now).unwrap();
    let stalled = stalled.fields["stalled"].as_array().unwrap();
    assert_eq!(stalled.len(), 1, "{stalled:?}");
    assert_eq!(stalled[0]["target"], STEP);
    assert_eq!(stalled[0]["since"], "2026-11-22T15:00:00Z");
}

#[cfg(unix)]
fn attempt_claim(
    host: &Fake,
    c: &Campaign,
    step: &str,
    claim: Option<&str>,
    act: cm::attempt::Act,
) -> String {
    let outcome = cm::attempt::attempt(
        host,
        &c.root,
        &parse_target(step, true).unwrap(),
        claim,
        &act,
    )
    .unwrap();
    assert!(outcome.ok(), "{:?}", outcome.violations);
    outcome.fields["attempt"]["claim"]
        .as_str()
        .or(outcome.fields["claim"].as_str())
        .unwrap_or_default()
        .to_owned()
}

#[cfg(unix)]
#[test]
fn a_step_waiting_on_an_open_watch_is_not_stalled_until_the_deadline_passes() {
    const PROBE: &str = "01-a/u/probe";
    const CODE: &str = "01-a/u/code";
    let launched = at("2026-11-22T10:00:00Z");
    let c = campaign(&launched);
    assert!(declare_work(&launched, &c, PROBE, Lane::Coordinator, &[], Work::Study).ok());
    assert!(declare(&launched, &c, CODE, Lane::ClaudeCloud, &[]).ok());
    for step in [PROBE, CODE] {
        launch_for(&launched, &c, step, "session_first");
        let added = cm::holds::watch_add(
            &launched,
            &c.root,
            &parse_target(step, true).unwrap(),
            "log:broker.decision",
            "2026-11-23T10:00Z",
        )
        .unwrap();
        assert!(added.ok(), "{:?}", added.violations);
    }
    let stalled_targets = |now: &str| {
        let next = plan::next_at(&c.root, None, None, at(now).now).unwrap();
        next.fields["stalled"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stall| stall["target"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    // The study's next move is the done its watch holds; the code step's worker still owes a PR.
    assert_eq!(stalled_targets("2026-11-22T20:00:00Z"), [CODE]);
    assert_eq!(stalled_targets("2026-11-23T10:30:00Z"), [CODE, PROBE]);
}

#[cfg(unix)]
#[test]
fn a_restart_after_a_takeover_resets_the_attempt_stall_clock() {
    use cm::attempt::Act;

    const STEP: &str = "01-a/u/cloud";
    let launched = at("2026-11-22T10:00:00Z");
    let c = campaign(&launched);
    assert!(declare(&launched, &c, STEP, Lane::ClaudeCloud, &[]).ok());
    launch_for(&launched, &c, STEP, "session_first");
    let claim = attempt_claim(
        &at("2026-11-22T16:00:00Z"),
        &c,
        STEP,
        None,
        Act::Claim {
            coordinator: "session_second".into(),
            expect: 1,
        },
    );
    attempt_action(
        &at("2026-11-22T16:05:00Z"),
        &c,
        STEP,
        Some(&claim),
        Act::End {
            outcome: cm::state::AttemptOutcome::Unknown,
            file: None,
            at: None,
        },
    );
    attempt_action(
        &at("2026-11-22T16:10:00Z"),
        &c,
        STEP,
        Some(&claim),
        Act::Restart {
            lane: Lane::Fable,
            file: None,
        },
    );
    let fresh = plan::next_at(&c.root, None, None, at("2026-11-22T16:11:00Z").now).unwrap();
    assert!(
        fresh.fields["stalled"].as_array().unwrap().is_empty(),
        "{:?}",
        fresh.fields["stalled"]
    );
    let later = plan::next_at(&c.root, None, None, at("2026-11-22T18:30:00Z").now).unwrap();
    assert_eq!(later.fields["stalled"][0]["since"], "2026-11-22T16:10:00Z");
}

#[cfg(unix)]
#[test]
fn on_a_reader_lane_an_unblock_after_the_last_turn_resets_the_attempt_stall_clock() {
    const STEP: &str = "01-a/u/cloud";
    let launched = at("2026-11-22T10:00:00Z");
    let c = campaign(&launched);
    let limits = c.root.join("LIMITS.toml");
    let original = fs::read_to_string(&limits).unwrap();
    fs::write(
        &limits,
        format!(
            "{original}\nclaude_cloud_turn_reader = [\"reader\", \"{{thread}}\", \"{{turn}}\"]\nclaude_cloud_turn_logs = [\"logs\", \"{{thread}}\", \"{{turn}}\"]\n"
        ),
    )
    .unwrap();
    assert!(declare(&launched, &c, STEP, Lane::ClaudeCloud, &[]).ok());
    let claim = launch_for(&launched, &c, STEP, "session_first");
    record_attempt_action(&launched, &c, STEP, &claim, "thread", "t1");
    record_attempt_action(
        &at("2026-11-22T10:05:00Z"),
        &c,
        STEP,
        &claim,
        "turn",
        "turn-1",
    );
    let blocked = advance(
        &at("2026-11-22T11:00:00Z"),
        &c,
        STEP,
        "blocked:waiting-on-a-person",
        Evidence::default(),
    );
    assert!(blocked.ok(), "{:?}", blocked.violations);
    let cleared = c.root.join("01-a/u/cloud/evidence/cleared.md");
    fs::create_dir_all(cleared.parent().unwrap()).unwrap();
    fs::write(&cleared, "the person answered\n").unwrap();
    let back = commands::unblock(
        &at("2026-11-23T15:00:00Z"),
        &c.root,
        &parse_target(STEP, false).unwrap(),
        Some(&cleared),
    )
    .unwrap();
    assert!(back.ok(), "{:?}", back.violations);
    let quiet = plan::next_at(&c.root, None, None, at("2026-11-23T16:00:00Z").now).unwrap();
    assert!(
        quiet.fields["stalled"].as_array().unwrap().is_empty(),
        "{:?}",
        quiet.fields["stalled"]
    );
    let later = plan::next_at(&c.root, None, None, at("2026-11-23T17:30:00Z").now).unwrap();
    assert_eq!(later.fields["stalled"][0]["since"], "2026-11-23T15:00:00Z");
}

#[cfg(unix)]
#[test]
fn pauses_explain_dispatch_holds_without_becoming_actions() {
    let host = at("2026-11-22T18:00:00Z");
    let c = campaign(&host);
    let codex = "01-a/u/codex";
    let cloud = "01-a/u/cloud";
    for (target, lane) in [(codex, Lane::Codex), (cloud, Lane::ClaudeCloud)] {
        assert!(declare(&host, &c, target, lane, &[]).ok());
        kickoff(&c, target);
    }
    let gh = support::FakeGh::new("exit 1");
    let quota = |args: &[&str]| {
        coordinator_cm(&c, args)
            .env("CM_CODEX_WEEKLY_PCT", "85")
            .env("PATH", gh.path())
            .output()
            .unwrap()
    };
    let held = quota(&["next", "--json"]);
    assert!(held.status.success(), "{held:?}");
    let held: serde_json::Value = serde_json::from_slice(&held.stdout).unwrap();
    assert_eq!(held["steps"].as_array().unwrap().len(), 1);
    assert_eq!(held["steps"][0]["target"], cloud);
    assert_eq!(held["waiting"][0]["target"], codex);
    assert_eq!(
        held["waiting"][0]["waits_on"][0],
        "Codex dispatch held: weekly usage 85% reached the 85% pause"
    );
    let named = quota(&["next", codex, "--json"]);
    assert_eq!(named.status.code(), Some(1), "{named:?}");
    let named: serde_json::Value = serde_json::from_slice(&named.stdout).unwrap();
    assert_eq!(named["violations"][0]["rule"], "codex-paused");
    assert_eq!(
        named["waiting"][0]["waits_on"],
        held["waiting"][0]["waits_on"]
    );

    let refused = quota(&["launch", codex, "--json"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let refused: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused["violations"][0], named["violations"][0]);
    assert_eq!(state(&c, codex), Phase::Drafted);
    // The held Codex step is no action; the cloud step the hold does not touch is launchable.
    let act = quota(&["next", "--act", "--json"]);
    assert_eq!(act.status.code(), Some(1), "{act:?}");
    let act: serde_json::Value = serde_json::from_slice(&act.stdout).unwrap();
    let act = act["actionable"].as_array().unwrap();
    assert_eq!(act.len(), 1, "{act:?}");
    assert_eq!(act[0]["kind"], "launchable-not-launched");
    assert_eq!(act[0]["target"], cloud);

    let launched = quota(&["launch", cloud]);
    assert!(launched.status.success(), "{launched:?}");
    assert_eq!(state(&c, cloud), Phase::Launched);

    let path = c.root.join("LIMITS.toml");
    let paused = fs::read_to_string(&path)
        .unwrap()
        .replace("paused = false", "paused = true");
    fs::write(path, paused).unwrap();
    let held = coordinator_cm(&c, &["next"]).output().unwrap();
    assert!(held.status.success(), "{held:?}");
    assert!(
        String::from_utf8(held.stdout)
            .unwrap()
            .contains("paused = true")
    );
    let act = coordinator_cm(&c, &["next", "--act"]).output().unwrap();
    assert!(act.status.success() && act.stdout.is_empty(), "{act:?}");
}

#[test]
fn a_review_ledger_row_names_no_head_so_it_never_silences_review_owed() {
    let host = at("2026-11-22T18:00:00Z");
    let c = campaign(&host);
    let reviewed = "01-a/u/reviewed";
    let other = "01-a/u/other";
    let pr = "https://github.com/owner/repo/pull/7";
    for (target, url) in [
        (reviewed, pr),
        (other, "https://github.com/other/repo/pull/7"),
    ] {
        assert!(declare(&host, &c, target, Lane::Coordinator, &[]).ok());
        kickoff(&c, target);
        open_pr(&host, &c, target, url);
    }
    let reviews = cm::review::Reviews {
        preamble: String::new(),
        postamble: String::new(),
        rows: vec![cm::review::Row::Imported {
            cells: vec!["1".into(), "repo#7".into(), reviewed.into()],
        }],
    };
    store::write_json(&c.root.join(".cm/reviews.json"), &reviews).unwrap();
    let outcome = coordinator_cm(&c, &["next", "--act", "--json"])
        .output()
        .unwrap();
    assert_eq!(outcome.status.code(), Some(1), "{outcome:?}");
    let outcome: serde_json::Value = serde_json::from_slice(&outcome.stdout).unwrap();
    // The merge gate counts only verdicts at the head, so a ledger row clears nothing here.
    let owed: Vec<&str> = outcome["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["kind"] == "review-owed")
        .map(|action| action["target"].as_str().unwrap())
        .collect();
    assert_eq!(owed, [other, reviewed]);
}

#[cfg(unix)]
fn record_attempt_action(
    host: &Fake,
    c: &Campaign,
    target: &str,
    claim: &str,
    kind: &str,
    id: &str,
) {
    use cm::attempt::Act;

    attempt_action(
        host,
        c,
        target,
        Some(claim),
        Act::Begin { kind: kind.into() },
    );
    attempt_action(
        host,
        c,
        target,
        Some(claim),
        Act::Record {
            kind: kind.into(),
            id: id.into(),
        },
    );
}

#[cfg(unix)]
#[test]
fn sync_observes_remote_turns_and_lists_ended_turns_before_other_actions() {
    use cm::attempt::Act;

    const WITH_PR: &str = "01-a/u/with-pr";
    const NO_PR: &str = "01-a/u/no-pr";
    const WRONG_BRANCH: &str = "01-a/u/wrong-branch";
    const FOREIGN_PR: &str = "01-a/u/wrong-repo";
    const RUNNING: &str = "01-a/u/running";
    const FAILING: &str = "01-a/u/failing";
    const UNCONFIGURED: &str = "01-a/u/unconfigured";
    const PR: &str = "https://github.com/o/r/pull/17";
    const UNRELATED_PR: &str = "https://github.com/o/r/pull/18";
    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";

    let claimed = at("2026-11-22T19:00:00Z");
    let began = at("2026-11-23T03:25:00Z");
    let now = at("2026-11-23T03:30:00Z");
    let c = campaign(&claimed);
    let mut claims = BTreeMap::new();
    for (target, thread, lane) in [
        (WITH_PR, "with-pr", Lane::Codex),
        (NO_PR, "no-pr", Lane::Codex),
        (WRONG_BRANCH, "wrong-branch", Lane::Codex),
        (FOREIGN_PR, "wrong-repo", Lane::Codex),
        (RUNNING, "running", Lane::Codex),
        (FAILING, "failing", Lane::Codex),
        (UNCONFIGURED, "unconfigured", Lane::ClaudeCloud),
    ] {
        assert!(declare(&claimed, &c, target, lane, &[]).ok());
        let claim = launch_for(&claimed, &c, target, "session_current");
        c.kickoff(target, "repo: o/r\n\n# Kickoff\n");
        record_attempt_action(&claimed, &c, target, &claim, "thread", thread);
        record_attempt_action(&claimed, &c, target, &claim, "turn", "old-turn");
        record_attempt_action(&began, &c, target, &claim, "turn", "latest-turn");
        if matches!(target, WITH_PR | WRONG_BRANCH) {
            record_attempt_action(
                &began,
                &c,
                target,
                &claim,
                "branch",
                &format!("work/{thread}"),
            );
        }
        claims.insert(target, claim);
    }
    assert!(declare(&now, &c, "01-a/u/packet", Lane::Owner, &[]).ok());
    for child in ["first", "second"] {
        let target = format!("01-a/u/{child}");
        assert!(declare(&now, &c, &target, Lane::Codex, &["packet"]).ok());
        kickoff(&c, &target);
    }

    let reader = c._temp.path().join("turn-reader");
    support::write_executable(
        &reader,
        &format!(
            r#"#!/bin/sh
[ "$#" = 2 ] || exit 2
if [ "$1" = running ] && [ -f "$0.fail-running" ]; then exit 18; fi
case "$1/$2" in
    with-pr/latest-turn)
        echo '{{"done":true,"successful":true,"turn_status":"completed","thread_id":"with-pr","turn_id":"latest-turn","pr_url":"{PR}"}}' ;;
    no-pr/latest-turn)
        echo '{{"done":true,"successful":false,"turn_status":"failed","completed_at":"2026-11-23T03:29:42Z"}}' ;;
    wrong-branch/latest-turn)
        echo '{{"done":true,"successful":true,"turn_status":"completed","pr_url":"{UNRELATED_PR}"}}' ;;
    wrong-repo/latest-turn)
        echo '{{"done":true,"successful":true,"turn_status":"completed","pr_url":"https://github.com/elsewhere/r/pull/17"}}' ;;
    running/latest-turn|no-pr/replacement-turn)
        echo '{{"done":false,"successful":false,"turn_status":"inProgress"}}' ;;
    failing/latest-turn) exit 17 ;;
    *) exit 2 ;;
esac
"#
        ),
    );
    let path = c.root.join("LIMITS.toml");
    let original = fs::read_to_string(&path).unwrap();
    let argv = serde_json::json!([reader, "{thread}", "{turn}"]);
    fs::write(
        &path,
        format!(
            r#"{original}
codex_turn_reader = {argv}
codex_turn_logs = ["turn-logs", "{{thread}}", "--turn-id", "{{turn}}"]
"#
        ),
    )
    .unwrap();
    let gh = support::FakeGh::new(&format!(
        r#"
case "$*" in
    'api --method GET repos/o/r/pulls -f state=open -f head=o:work/with-pr -f per_page=2'|'api --method GET repos/o/r/pulls -f state=open -f head=o:work/wrong-branch -f per_page=2')
        echo '[]' ;;
    'api repos/o/r/pulls/17 --include')
        echo '{{"state":"open","merged":false,"merge_commit_sha":null,"head":{{"sha":"{HEAD}","ref":"work/with-pr"}}}}' ;;
    'api repos/o/r/pulls/18 --include')
        echo '{{"state":"open","merged":false,"merge_commit_sha":null,"head":{{"sha":"{HEAD}","ref":"work/unrelated"}}}}' ;;
    *) exit 1 ;;
esac
"#
    ));
    let forge = Gh {
        program: gh.program(),
        timeout: std::time::Duration::from_secs(5),
    };

    let before_read = plan::next_at(&c.root, None, None, now.now).unwrap();
    assert_eq!(before_read.fields["stalled"].as_array().unwrap().len(), 1);
    assert_eq!(before_read.fields["stalled"][0]["target"], UNCONFIGURED);

    let synced = sync(&now, &forge, &c.root).unwrap();
    assert!(synced.ok(), "{:?}", synced.violations);
    assert_eq!(synced.fields["moves"].as_array().unwrap().len(), 1);
    let units = plan::load_units(&c.root).unwrap();
    let opened = plan::track(&units, WITH_PR).unwrap();
    assert_eq!(opened.state, Phase::PrOpen);
    assert_eq!(opened.evidence.pr.as_deref(), Some(PR));
    assert_eq!(opened.evidence.sha.as_deref(), Some(HEAD));
    for target in [
        NO_PR,
        WRONG_BRANCH,
        FOREIGN_PR,
        RUNNING,
        FAILING,
        UNCONFIGURED,
    ] {
        assert_eq!(plan::track(&units, target).unwrap().state, Phase::Launched);
    }
    assert_eq!(
        synced.fields["pr_discovery_warnings"][0],
        format!(
            "{WRONG_BRANCH}: {UNRELATED_PR} head branch work/unrelated does not match recorded branch work/wrong-branch"
        )
    );
    assert_eq!(
        synced.fields["turn_reader_warnings"],
        serde_json::json!(["01-a/u/failing: turn reader exited 17; check access with turn reader"])
    );
    assert_eq!(
        synced.fields["stalled"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stall| (
                stall["target"].as_str().unwrap(),
                stall["since"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [(UNCONFIGURED, "2026-11-22T19:00:00Z")]
    );

    let act = coordinator_cm(&c, &["next", "--act"]).output().unwrap();
    assert_eq!(act.status.code(), Some(1), "{act:?}");
    let lines = String::from_utf8(act.stdout).unwrap();
    let mut lines = lines.lines();
    assert_eq!(
        lines.next(),
        Some(
            "turn-ended 01-a/u/no-pr: thread no-pr completed 2026-11-23T03:29:42Z, no PR — `turn-logs no-pr --turn-id latest-turn`"
        )
    );
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("turn-ended 01-a/u/wrong-branch:")
    );
    assert_eq!(
        lines.next(),
        Some(
            "turn-ended 01-a/u/wrong-repo: thread wrong-repo completed 2026-11-23T03:30:00Z, no PR — `turn-logs wrong-repo --turn-id latest-turn`"
        )
    );
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("review-owed 01-a/u/with-pr:")
    );
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("missing-kickoff 01-a/u/packet:")
    );
    let act = coordinator_cm(&c, &["next", "--act", "--json"])
        .output()
        .unwrap();
    let act: serde_json::Value = serde_json::from_slice(&act.stdout).unwrap();
    assert_eq!(act["actionable"][0]["kind"], "turn-ended");
    assert_eq!(
        act["actionable"][0]["command"],
        "turn-logs no-pr --turn-id latest-turn"
    );
    assert_eq!(act["actionable"][3]["kind"], "review-owed");

    fs::write(reader.with_extension("fail-running"), "").unwrap();
    let failed_after_running = sync(&now, &forge, &c.root).unwrap();
    assert!(
        failed_after_running.ok(),
        "{:?}",
        failed_after_running.violations
    );
    assert_eq!(
        failed_after_running.fields["turn_reader_warnings"][1],
        "01-a/u/running: turn reader exited 18; check access with turn reader"
    );
    assert_eq!(
        failed_after_running.fields["stalled"],
        synced.fields["stalled"]
    );

    let later = at("2026-11-23T06:30:00Z");
    record_attempt_action(
        &later,
        &c,
        NO_PR,
        &claims[NO_PR],
        "turn",
        "replacement-turn",
    );
    assert!(sync(&later, &forge, &c.root).unwrap().ok());
    let next = plan::next_at(&c.root, None, None, later.now).unwrap();
    let stalled = next.fields["stalled"].as_array().unwrap();
    for target in [RUNNING, FAILING] {
        let stall = stalled
            .iter()
            .find(|stall| stall["target"] == target)
            .unwrap();
        assert_eq!(stall["since"], "2026-11-23T03:25:00Z");
    }
    let actions = next.fields["actionable"].as_array().unwrap();
    let ended: Vec<_> = actions
        .iter()
        .filter(|action| action["kind"] == "turn-ended")
        .collect();
    assert_eq!(ended.len(), 2);
    assert_eq!(ended[1]["target"], FOREIGN_PR);
    assert_eq!(ended[1]["since"], "2026-11-23T03:30:00Z");

    attempt_action(
        &later,
        &c,
        FOREIGN_PR,
        Some(&claims[FOREIGN_PR]),
        Act::End {
            outcome: cm::state::AttemptOutcome::Unknown,
            file: None,
            at: None,
        },
    );
    let next = plan::next_at(&c.root, None, None, later.now).unwrap();
    let stale = next.fields["stalled"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stall| stall["target"] == FOREIGN_PR)
        .expect("ended Codex attempt still has an age stall");
    assert_eq!(stale["since"], "2026-11-23T03:25:00Z");
    assert!(
        !next.fields["actionable"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["target"] == FOREIGN_PR && action["kind"] == "turn-ended")
    );
}

#[cfg(unix)]
#[test]
fn sync_requires_a_valid_remote_reader_and_logs_pair() {
    let claimed = at("2026-11-22T19:00:00Z");
    let now = at("2026-11-23T03:30:00Z");
    let c = campaign(&claimed);
    let target = "01-a/u/unpaired";
    assert!(declare(&claimed, &c, target, Lane::Codex, &[]).ok());
    let claim = launch_for(&claimed, &c, target, "session_current");
    record_attempt_action(&claimed, &c, target, &claim, "thread", "thread");
    record_attempt_action(&claimed, &c, target, &claim, "turn", "turn");

    let reader = c._temp.path().join("unpaired-reader");
    support::write_executable(
        &reader,
        r#"#!/bin/sh
: > "$0.ran"
echo '{"done":true,"successful":true,"turn_status":"completed"}'
"#,
    );
    let path = c.root.join("LIMITS.toml");
    let original = fs::read_to_string(&path).unwrap();
    let reader_argv = serde_json::json!([reader, "{thread}", "{turn}"]);
    for (settings, diagnostic) in [
        (
            format!("codex_turn_reader = {reader_argv}"),
            "missing `codex_turn_logs`",
        ),
        (
            format!("codex_turn_reader = {reader_argv}\ncodex_turn_logs = []"),
            "`codex_turn_logs` must",
        ),
        (
            r#"codex_turn_logs = ["turn-logs", "{thread}"]"#.to_owned(),
            "missing `codex_turn_reader`",
        ),
        (
            format!("codex_turn_reader = {reader_argv}\ncodex_turn_logs = ["),
            "cannot parse LIMITS.toml:",
        ),
    ] {
        fs::write(&path, format!("{original}\n{settings}\n")).unwrap();
        let synced = sync(&now, &FakeForge::default(), &c.root).unwrap();
        assert!(synced.ok(), "{:?}", synced.violations);
        let warnings = synced.fields["turn_reader_warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].as_str().unwrap().contains(diagnostic),
            "{warnings:?}"
        );
        assert!(
            !reader.with_extension("ran").exists(),
            "reader ran with an invalid pair"
        );

        assert_eq!(synced.fields["stalled"][0]["target"], target);
        let next = coordinator_cm(&c, &["next", "--act", "--json"])
            .output()
            .unwrap();
        let next: serde_json::Value = serde_json::from_slice(&next.stdout).unwrap();
        assert!(
            next["actionable"]
                .as_array()
                .unwrap()
                .iter()
                .all(|action| action["kind"] != "turn-ended")
        );
    }
}

fn actions_of(c: &Campaign, now: Timestamp, kind: &str) -> Vec<(String, String, String)> {
    plan::next_at(&c.root, None, None, now).unwrap().fields["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["kind"] == kind)
        .map(|action| {
            (
                action["target"].as_str().unwrap().to_owned(),
                action["since"].as_str().unwrap().to_owned(),
                action["command"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// Moves a step's track by hand, with its history line, for states no fixture forge produces.
fn set_track(host: &Fake, c: &Campaign, target: &str, to: Phase, evidence: Evidence) {
    let (unit, name) = target.rsplit_once('/').unwrap();
    let dir = c.root.join(unit);
    let mut state = store::load_unit(&dir).unwrap();
    let track = &mut state.steps.get_mut(name).unwrap().track;
    let from = std::mem::replace(&mut track.state, to.clone());
    track.since = cm::host::stamp(host.now);
    track.evidence = evidence;
    state.history.push(cm::state::Move {
        at: track.since.clone(),
        target: target.to_owned(),
        from,
        to,
        evidence: Evidence::default(),
    });
    commands::write_unit(&dir, &state).unwrap();
}

fn add_limit(c: &Campaign, line: &str) {
    let path = c.root.join("LIMITS.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("{text}\n{line}\n")).unwrap();
}

#[cfg(unix)]
#[test]
fn launchable_steps_are_actions_on_the_predicate_next_lists_them_by() {
    let old = at("2026-11-22T10:00:00Z");
    let later = at("2026-11-22T12:00:00Z");
    let now = at("2026-11-22T13:00:00Z").now;
    let c = campaign(&old);
    assert!(declare(&old, &c, "01-a/u/gate", Lane::Pi, &[]).ok());
    assert!(
        declare(
            &old,
            &c,
            "01-a/u/next",
            Lane::ClaudeCloud,
            &["pr-open:gate"]
        )
        .ok()
    );
    assert!(declare(&old, &c, "01-a/u/mac", Lane::Mac, &[]).ok());
    for step in ["01-a/u/gate", "01-a/u/next", "01-a/u/mac"] {
        kickoff(&c, step);
    }
    let listed = |c: &Campaign| {
        let next = plan::next_at(&c.root, None, None, now).unwrap();
        next.fields["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["target"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let launchable = actions_of(&c, now, "launchable-not-launched");
    assert_eq!(
        launchable,
        [(
            "01-a/u/gate".to_owned(),
            "2026-11-22T10:00:00Z".to_owned(),
            "cm launch 01-a/u/gate --worktree '<worktree-path>'".to_owned()
        )]
    );
    assert_eq!(listed(&c), ["01-a/u/gate"]);
    // The gate cleared two hours after the step was declared: it is launchable from then.
    open_pr(&later, &c, "01-a/u/gate", "https://github.com/o/r/pull/1");
    assert_eq!(
        actions_of(&c, now, "launchable-not-launched"),
        [(
            "01-a/u/next".to_owned(),
            "2026-11-22T12:00:00Z".to_owned(),
            "cm launch 01-a/u/next".to_owned()
        )]
    );
    assert_eq!(listed(&c), ["01-a/u/next"]);
    launch_for(&later, &c, "01-a/u/next", "session_current");
    assert!(actions_of(&c, now, "launchable-not-launched").is_empty());
}

#[cfg(unix)]
#[test]
fn an_ended_attempt_names_the_move_its_outcome_allows() {
    use cm::attempt::Act;
    use cm::state::AttemptOutcome;

    let old = at("2026-11-22T10:00:00Z");
    let now = at("2026-11-22T11:00:00Z").now;
    let c = campaign(&old);
    let mut claims = BTreeMap::new();
    for (step, work, outcome) in [
        ("01-a/u/lost", Work::Code, AttemptOutcome::Unknown),
        ("01-a/u/built", Work::Code, AttemptOutcome::Complete),
        ("01-a/u/opened", Work::Code, AttemptOutcome::Complete),
        ("01-a/u/study", Work::Study, AttemptOutcome::Complete),
    ] {
        assert!(declare_work(&old, &c, step, Lane::ClaudeCloud, &[], work).ok());
        let claim = launch_for(&old, &c, step, "session_current");
        attempt_action(
            &old,
            &c,
            step,
            Some(&claim),
            Act::End {
                outcome,
                file: None,
                at: None,
            },
        );
        claims.insert(step, claim);
    }
    // Past its deadline an unknown attempt cannot restart: inspect it instead.
    const LATE: &str = "01-a/u/late";
    assert!(declare(&old, &c, LATE, Lane::ClaudeCloud, &[]).ok());
    kickoff(&c, LATE);
    let launched = commands::launch_remote(
        &old,
        &c.root,
        &parse_target(LATE, true).unwrap(),
        None,
        &commands::Remote {
            coordinator: Some("session_current".to_owned()),
            cap_min: Some(30),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(launched.ok(), "{:?}", launched.violations);
    attempt_action(
        &old,
        &c,
        LATE,
        Some(launched.fields["attempt"]["claim"].as_str().unwrap()),
        Act::End {
            outcome: AttemptOutcome::Unknown,
            file: None,
            at: None,
        },
    );
    // An attempt that ended complete with its PR recorded owes nothing here.
    let dir = c.root.join("01-a/u");
    let mut unit = store::load_unit(&dir).unwrap();
    unit.steps.get_mut("opened").unwrap().track.evidence.pr =
        Some("https://github.com/o/r/pull/3".into());
    commands::write_unit(&dir, &unit).unwrap();
    let ended = |c: &Campaign| {
        actions_of(c, now, "attempt-ended")
            .into_iter()
            .map(|(target, _, command)| (target, command))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ended(&c),
        [
            (
                "01-a/u/built".to_owned(),
                "cm advance 01-a/u/built pr-open --pr '<pr-url>' --sha '<head-sha>'".to_owned()
            ),
            (
                "01-a/u/late".to_owned(),
                "cm attempt 01-a/u/late".to_owned()
            ),
            (
                "01-a/u/lost".to_owned(),
                "cm attempt 01-a/u/lost restart --lane claude-cloud".to_owned()
            ),
            (
                "01-a/u/study".to_owned(),
                "cm advance 01-a/u/study done --evidence '<evidence-file>'".to_owned()
            ),
        ]
    );
    for kind in ["turn-ended", "stalled-attempt"] {
        assert!(actions_of(&c, now, kind).is_empty(), "{kind}");
    }
    attempt_action(
        &old,
        &c,
        "01-a/u/lost",
        Some(&claims["01-a/u/lost"]),
        Act::Restart {
            lane: Lane::ClaudeCloud,
            file: None,
        },
    );
    assert_eq!(ended(&c).len(), 3);
    assert!(!ended(&c).iter().any(|(target, _)| target == "01-a/u/lost"));
}

#[test]
fn a_release_lines_old_merges_are_one_action_under_the_dial() {
    let old = at("2026-11-22T08:00:00Z");
    let now = at("2026-11-22T16:00:00Z").now;
    let c = campaign(&old);
    assert!(
        declare_release(
            &old,
            &c,
            "00-release/widget/1.0.0",
            "o/widget",
            "v{version}"
        )
        .ok()
    );
    set_track(
        &old,
        &c,
        "00-release/widget/1.0.0",
        Phase::Released,
        Evidence {
            tag: Some("v1.0.0".into()),
            ..Evidence::default()
        },
    );
    for (step, pr) in [
        ("01-a/u/one", "https://github.com/o/widget/pull/1"),
        ("01-a/u/two", "https://github.com/o/widget/pull/2"),
        (
            "01-a/u/homelab",
            "https://github.com/xrl/rpi-homelab/pull/3",
        ),
        ("01-a/u/trail", "https://github.com/o/campaign-trail/pull/4"),
    ] {
        assert!(declare(&old, &c, step, Lane::Codex, &[]).ok());
        set_track(
            &old,
            &c,
            step,
            Phase::Merged,
            Evidence {
                pr: Some(pr.into()),
                sha: Some("a".repeat(40)),
                merged_at: Some("2026-11-22T09:00:00Z".into()),
                ..Evidence::default()
            },
        );
    }
    let held = |c: &Campaign| actions_of(c, now, "merged-unreleased");
    assert!(held(&c).is_empty(), "the dial is absent");
    add_limit(&c, "release_after_hours = 10");
    assert!(held(&c).is_empty(), "the merges are 7 h old");
    let limits = fs::read_to_string(c.root.join("LIMITS.toml")).unwrap();
    fs::write(
        c.root.join("LIMITS.toml"),
        limits.replace("release_after_hours = 10", "release_after_hours = 4"),
    )
    .unwrap();
    let next = plan::next_at(&c.root, None, None, now).unwrap();
    let actions: Vec<_> = next.fields["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["kind"] == "merged-unreleased")
        .collect();
    assert_eq!(
        actions.len(),
        1,
        "one line for the widget line, none for the others"
    );
    assert_eq!(actions[0]["target"], "00-release/widget");
    assert_eq!(actions[0]["waiting_count"], 2);
    assert_eq!(actions[0]["since"], "2026-11-22T09:00:00Z");
    assert_eq!(
        actions[0]["command"],
        "cm init 00-release/widget/'<version>' --lane pi --after 00-release/widget/1.0.0 --after 01-a/u/one --after 01-a/u/two --kickoff-file '<kickoff-file>'"
    );
    let paused = limits.replace("paused = false", "paused = true");
    fs::write(c.root.join("LIMITS.toml"), &paused).unwrap();
    assert!(held(&c).is_empty(), "nothing launches while paused");
    fs::write(
        c.root.join("LIMITS.toml"),
        limits.replace("release_after_hours = 10", "release_after_hours = 4"),
    )
    .unwrap();
    // Declaring the cut names it; launching it puts the release in flight.
    assert!(
        declare_release(
            &old,
            &c,
            "00-release/widget/1.1.0",
            "o/widget",
            "v{version}"
        )
        .ok()
    );
    assert_eq!(
        held(&c),
        [(
            "00-release/widget/1.1.0".to_owned(),
            "2026-11-22T09:00:00Z".to_owned(),
            "cm amend 00-release/widget/1.1.0 --kickoff-file '<kickoff-file>'".to_owned()
        )]
    );
    set_track(
        &old,
        &c,
        "00-release/widget/1.1.0",
        Phase::Launched,
        Evidence::default(),
    );
    assert!(held(&c).is_empty());
}

#[test]
fn a_release_no_merged_step_deploys_is_owed_its_deploy_under_the_dial() {
    let old = at("2026-11-22T08:00:00Z");
    let now = at("2026-11-22T16:00:00Z").now;
    let c = campaign(&old);
    for (release, repo) in [
        ("00-release/widget/1.0.0", "o/widget"),
        ("00-release/gadget/1.0.0", "o/gadget"),
        ("00-release/gadget/2.0.0", "o/gadget"),
        ("00-release/lone/1.0.0", "o/lone"),
    ] {
        assert!(declare_release(&old, &c, release, repo, "v{version}").ok());
        set_track(&old, &c, release, Phase::Released, Evidence::default());
    }
    for (pin, gate) in [
        ("01-a/u/widget-pin", "tag:widget@1.0.0"),
        ("01-a/u/gadget-pin", "tag:gadget@1.0.0"),
    ] {
        assert!(declare_work(&old, &c, pin, Lane::Coordinator, &[gate], Work::Rollout).ok());
    }
    set_track(
        &old,
        &c,
        "01-a/u/gadget-pin",
        Phase::Merged,
        Evidence::default(),
    );
    let owed = |c: &Campaign| actions_of(c, now, "released-undeployed");
    assert!(owed(&c).is_empty(), "the dial is absent");
    add_limit(&c, "deploy_after_hours = 4");
    // gadget 2.0.0 has no deploy step; lone has never been deployed by any step.
    assert_eq!(
        owed(&c),
        [
            (
                "00-release/gadget/2.0.0".to_owned(),
                "2026-11-22T08:00Z".to_owned(),
                "tools/cloud-env/deploy.sh 00-release/gadget/2.0.0".to_owned()
            ),
            (
                "01-a/u/widget-pin".to_owned(),
                "2026-11-22T08:00Z".to_owned(),
                "cm amend 01-a/u/widget-pin --kickoff-file '<kickoff-file>'".to_owned()
            ),
        ]
    );
    // A launchable deploy is already its own line; a merged pin is the deploy.
    kickoff(&c, "01-a/u/widget-pin");
    assert_eq!(owed(&c).len(), 1);
    assert_eq!(
        actions_of(&c, now, "launchable-not-launched")[0].0,
        "01-a/u/widget-pin"
    );
    set_track(
        &old,
        &c,
        "01-a/u/widget-pin",
        Phase::Merged,
        Evidence::default(),
    );
    assert_eq!(owed(&c)[0].0, "00-release/gadget/2.0.0");
    // A code PR in the released repository that waits on the tag consumes it, deploys nothing,
    // and is never the line's target; a homelab PR waiting on it is the deploy.
    for (step, lane, pr) in [
        (
            "01-a/u/gadget-consumer",
            Lane::Codex,
            "https://github.com/o/gadget/pull/9",
        ),
        (
            "01-a/u/gadget-homelab",
            Lane::Coordinator,
            "https://github.com/xrl/rpi-homelab/pull/5",
        ),
    ] {
        assert!(declare(&old, &c, step, lane, &["tag:gadget@2.0.0"]).ok());
        set_track(
            &old,
            &c,
            step,
            Phase::Merged,
            Evidence {
                pr: Some(pr.into()),
                sha: Some("a".repeat(40)),
                ..Evidence::default()
            },
        );
        if step.ends_with("consumer") {
            assert_eq!(
                owed(&c),
                [(
                    "00-release/gadget/2.0.0".to_owned(),
                    "2026-11-22T08:00Z".to_owned(),
                    "tools/cloud-env/deploy.sh 00-release/gadget/2.0.0".to_owned()
                )]
            );
        }
    }
    assert!(owed(&c).is_empty());
}

#[cfg(unix)]
#[test]
fn stale_blocks_held_unblocks_and_expired_watches_owe_their_moves() {
    let old = at("2026-11-21T10:00:00Z");
    let recent = at("2026-11-22T11:00:00Z");
    let now = at("2026-11-22T12:00:00Z").now;
    let c = campaign(&old);
    for step in ["01-a/u/stuck", "01-a/u/fresh", "01-a/u/held", "01-a/u/gate"] {
        assert!(declare(&old, &c, step, Lane::Pi, &[]).ok());
    }
    assert!(
        advance(
            &old,
            &c,
            "01-a/u/stuck",
            "blocked:waiting-on-a-person",
            Evidence::default()
        )
        .ok()
    );
    assert!(
        advance(
            &recent,
            &c,
            "01-a/u/fresh",
            "blocked:waiting-on-a-person",
            Evidence::default()
        )
        .ok()
    );
    assert!(
        advance(
            &old,
            &c,
            "01-a/u/held",
            "blocked:until:pr-open:gate",
            Evidence::default()
        )
        .ok()
    );
    assert_eq!(
        actions_of(&c, now, "stale-block"),
        [(
            "01-a/u/stuck".to_owned(),
            "2026-11-21T10:00:00Z".to_owned(),
            "cm unblock 01-a/u/stuck --evidence '<unblock-evidence-file>'".to_owned()
        )]
    );
    assert!(actions_of(&c, now, "unblock-now").is_empty());
    kickoff(&c, "01-a/u/gate");
    open_pr(&old, &c, "01-a/u/gate", "https://github.com/o/r/pull/1");
    assert_eq!(
        actions_of(&c, now, "unblock-now"),
        [(
            "01-a/u/held".to_owned(),
            "2026-11-21T10:00:00Z".to_owned(),
            "cm unblock 01-a/u/held".to_owned()
        )]
    );
    let answered = c.root.join("01-a/u/stuck/evidence/answered.md");
    fs::create_dir_all(answered.parent().unwrap()).unwrap();
    fs::write(&answered, "the person answered\n").unwrap();
    for (step, file) in [
        ("01-a/u/stuck", Some(answered.as_path())),
        ("01-a/u/held", None),
    ] {
        let back =
            commands::unblock(&recent, &c.root, &parse_target(step, false).unwrap(), file).unwrap();
        assert!(back.ok(), "{:?}", back.violations);
    }
    assert!(actions_of(&c, now, "stale-block").is_empty());
    assert!(actions_of(&c, now, "unblock-now").is_empty());

    const PROBE: &str = "01-a/u/probe";
    assert!(declare_work(&old, &c, PROBE, Lane::ClaudeCloud, &[], Work::Study).ok());
    launch_for(&old, &c, PROBE, "session_current");
    let added = cm::holds::watch_add(
        &old,
        &c.root,
        &parse_target(PROBE, true).unwrap(),
        "log:broker.decision",
        "2026-11-21T12:00Z",
    )
    .unwrap();
    assert!(added.ok(), "{:?}", added.violations);
    assert_eq!(
        actions_of(&c, now, "expired-watch"),
        [(
            PROBE.to_owned(),
            "2026-11-21T12:00:00Z".to_owned(),
            format!("cm watch {PROBE} resolve 1 --evidence '<watch-evidence-file>'")
        )]
    );
    let seen = c.root.join(PROBE).join("evidence/seen.md");
    fs::create_dir_all(seen.parent().unwrap()).unwrap();
    fs::write(&seen, "the decision span arrived\n").unwrap();
    let resolved = cm::holds::watch_resolve(
        &recent,
        &c.root,
        &parse_target(PROBE, true).unwrap(),
        1,
        &seen,
    )
    .unwrap();
    assert!(resolved.ok(), "{:?}", resolved.violations);
    assert!(actions_of(&c, now, "expired-watch").is_empty());
}

#[cfg(unix)]
#[test]
fn the_deploy_executors_evidence_and_deployed_digest_clear_released_undeployed() {
    let old = at("2026-11-22T08:00:00Z");
    let now = at("2026-11-22T16:00:00Z");
    let c = campaign(&old);
    const RELEASE: &str = "00-release/widget/1.0.0";
    assert!(declare_release(&old, &c, RELEASE, "o/widget", "v{version}").ok());
    set_track(
        &old,
        &c,
        RELEASE,
        Phase::Released,
        Evidence {
            tag: Some("v1.0.0".into()),
            ..Evidence::default()
        },
    );
    assert!(
        declare_work(
            &old,
            &c,
            "01-a/u/widget-pin",
            Lane::Coordinator,
            &["tag:widget@1.0.0"],
            Work::Rollout
        )
        .ok()
    );
    add_limit(&c, "deploy_after_hours = 4");
    assert_eq!(
        actions_of(&c, now.now, "released-undeployed")[0].0,
        "01-a/u/widget-pin"
    );
    let target = parse_target(RELEASE, true).unwrap();
    let recorded =
        cm::ledger::evidence(&now, &c.root, &target, "deploy", "Argo synced v1.0.0.\n").unwrap();
    assert!(recorded.ok(), "{:?}", recorded.violations);
    let deployed = advance(
        &now,
        &c,
        RELEASE,
        "deployed",
        Evidence {
            digest: Some(format!("sha256:{}", "a".repeat(64))),
            ..Evidence::default()
        },
    );
    assert!(deployed.ok(), "{:?}", deployed.violations);
    assert_eq!(state(&c, RELEASE), Phase::Deployed);
    assert!(actions_of(&c, now.now, "released-undeployed").is_empty());
}

#[test]
fn a_pin_declared_as_code_is_the_deploy_released_undeployed_names() {
    let old = at("2026-11-22T08:00:00Z");
    let now = at("2026-11-22T16:00:00Z").now;
    let c = campaign(&old);
    assert!(
        declare_release(
            &old,
            &c,
            "00-release/widget/1.0.0",
            "o/widget",
            "v{version}"
        )
        .ok()
    );
    set_track(
        &old,
        &c,
        "00-release/widget/1.0.0",
        Phase::Released,
        Evidence::default(),
    );
    assert!(
        declare(
            &old,
            &c,
            "01-a/u/pin",
            Lane::Coordinator,
            &["tag:widget@1.0.0"]
        )
        .ok()
    );
    add_limit(&c, "deploy_after_hours = 4");
    assert_eq!(
        actions_of(&c, now, "released-undeployed"),
        [(
            "01-a/u/pin".to_owned(),
            "2026-11-22T08:00Z".to_owned(),
            "cm amend 01-a/u/pin --kickoff-file '<kickoff-file>'".to_owned()
        )]
    );
}

#[cfg(unix)]
#[test]
fn only_a_deploy_scripts_pin_merges_past_the_gate_and_a_direct_commit_finishes_by_evidence() {
    let host = at("2026-11-25T08:00:00Z");
    let c = campaign(&host);
    for (step, pr) in [
        ("01-a/u/pin", "https://github.com/xrl/rpi-homelab/pull/1"),
        (
            "01-a/u/publish",
            "https://github.com/xrl/rpi-homelab/pull/2",
        ),
    ] {
        assert!(declare_work(&host, &c, step, Lane::Coordinator, &[], Work::Rollout).ok());
        kickoff(&c, step);
        open_pr(&host, &c, step, pr);
    }
    let merge = |step: &str| {
        let sha = plan::track(&plan::load_units(&c.root).unwrap(), step)
            .unwrap()
            .evidence
            .sha
            .clone();
        advance(
            &host,
            &c,
            step,
            "merged",
            Evidence {
                sha,
                ..Evidence::default()
            },
        )
    };
    // A config rollout is model-written: it takes the gate. A script's pin does not.
    assert!(rules(&merge("01-a/u/publish")).contains(&"merge-gate"));
    let pinned = merge("01-a/u/pin");
    assert!(pinned.ok(), "{:?}", pinned.violations);

    // A model-lane step whose work lands as a direct commit to campaign-trail main, with no
    // PR, finishes as evidence-only steps do and never meets the merge refusal.
    for (step, lane) in [
        ("01-a/u/rules", Lane::Coordinator),
        ("01-a/u/tooling", Lane::ClaudeCloud),
    ] {
        assert!(declare(&host, &c, step, lane, &[]).ok());
        kickoff(&c, step);
        if lane != Lane::Coordinator {
            let study = commands::amend(
                &host,
                &c.root,
                &parse_target(step, true).unwrap(),
                &commands::Amendment {
                    study: true,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(study.ok(), "{:?}", study.violations);
        }
        let record = c.root.join(step).join("evidence/commit.md");
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(
            &record,
            "campaign-trail main 1234567: the rule, reviewed.\n",
        )
        .unwrap();
        let done = commands::advance(
            &host,
            &c.root,
            &parse_target(step, true).unwrap(),
            &Phase::Done,
            &Evidence::default(),
            Some(&record),
            None,
        )
        .unwrap();
        assert!(done.ok(), "{step}: {:?}", done.violations);
        assert_eq!(state(&c, step), Phase::Done);
    }
}

const DRIVEN: &str = "07-t/mvp/driven";

fn current_json(c: &Campaign, args: &[&str]) -> (Option<i32>, serde_json::Value) {
    let output = coordinator_cm(c, &[&["--json"], args].concat())
        .output()
        .unwrap();
    let json = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    (output.status.code(), json)
}

fn earlier_coordinators(c: &Campaign) -> (Option<i32>, Vec<String>) {
    let (code, act) = current_json(c, &["next", "--act"]);
    let targets = act["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["kind"] == "earlier-coordinator")
        .map(|action| action["target"].as_str().unwrap().to_owned())
        .collect();
    (code, targets)
}

fn journal(c: &Campaign) -> String {
    fs::read_to_string(c.root.join("JOURNAL.md")).unwrap()
}

fn registry(c: &Campaign) -> Option<String> {
    fs::read_to_string(c.root.join(".cm/lane-drivers.json")).ok()
}

#[test]
#[cfg(unix)]
fn a_registered_drivers_claim_under_its_units_is_live_while_unregistered_and_out_of_prefix_claims_are_earlier_coordinator()
 {
    const STRANGER: &str = "07-t/mvp/stranger";
    const OUTSIDE: &str = "07-t/other/outside";
    const LOOKALIKE: &str = "07-t/mvp2/lookalike";
    const RAW: &str = "07-t/mvp/raw";
    const MINE: &str = "07-t/mvp/mine";

    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    for (step, holder) in [
        (DRIVEN, "session_driver"),
        (STRANGER, "session_stranger"),
        (OUTSIDE, "session_driver"),
        (LOOKALIKE, "session_driver"),
        (MINE, "session_current"),
        // An explicit `--coordinator` is stored as given, so a claim can carry the `cse_` id.
        (RAW, "cse_driver"),
    ] {
        assert!(declare(&host, &c, step, Lane::ClaudeCloud, &[]).ok());
        launch_for(&host, &c, step, holder);
    }
    let all = [DRIVEN, LOOKALIKE, STRANGER, OUTSIDE, RAW].map(str::to_owned);
    let sorted = |mut targets: Vec<String>| {
        targets.sort();
        targets
    };
    let (code, before) = earlier_coordinators(&c);
    assert_eq!(code, Some(1));
    assert_eq!(sorted(before), sorted(all.to_vec()));
    let synced_card = || {
        let synced = coordinator_cm(&c, &["sync"])
            .env("PATH", support::FakeGh::new("exit 1").path())
            .output()
            .unwrap();
        assert!(synced.status.code().is_some(), "{synced:?}");
        fs::read_to_string(c.root.join("CARD.md")).unwrap()
    };
    let unregistered = synced_card();

    let (code, added) = current_json(
        &c,
        &[
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            "session_driver",
            "--unit",
            "07-t/mvp",
        ],
    );
    assert_eq!(code, Some(0), "{added}");
    let (code, after) = earlier_coordinators(&c);
    assert_eq!(code, Some(1));
    assert_eq!(
        sorted(after),
        sorted([LOOKALIKE, STRANGER, OUTSIDE].map(str::to_owned).to_vec()),
        "only the driver's claim under 07-t/mvp is live"
    );

    let (code, replaced) = current_json(
        &c,
        &[
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            "session_driver",
            "--unit",
            "07-t",
        ],
    );
    assert_eq!(code, Some(0), "{replaced}");
    let (code, after) = earlier_coordinators(&c);
    assert_eq!(code, Some(1));
    assert_eq!(after, [STRANGER]);

    // The card counts no caller-relative item, registry or not: an earlier coordinator depends
    // on who asks.
    let card = synced_card();
    assert!(
        card.lines().any(|line| line == "Actionable: 0 (oldest: —)"),
        "{card}"
    );
    assert_eq!(card, unregistered);
}

#[test]
#[cfg(unix)]
fn registering_listing_and_removing_a_lane_driver_journal_who_registered_whom_and_refusals_name_what_to_pass()
 {
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    assert!(declare(&host, &c, DRIVEN, Lane::ClaudeCloud, &[]).ok());
    let add = |args: &[&str]| current_json(&c, &[&["lane", "driver", "add"], args].concat());

    let (code, listed) = current_json(&c, &["lane", "driver", "list"]);
    assert_eq!(code, Some(0));
    assert_eq!(listed["drivers"], serde_json::json!([]));

    let (code, added) = add(&[
        "tooling",
        "--session",
        "session_driver",
        "--unit",
        "07-t/mvp/",
        "--unit",
        "06-d",
        "--unit",
        "07-t/mvp",
    ]);
    assert_eq!(code, Some(0), "{added}");
    assert_eq!(
        added["driver"]["units"],
        serde_json::json!(["06-d", "07-t/mvp"])
    );
    assert_eq!(added["driver"]["by"], "session_current");
    assert_eq!(added["replaced"], serde_json::Value::Null);
    assert_eq!(added["undeclared"], serde_json::json!(["06-d"]));
    let text = journal(&c);
    let heading = added["journal"].as_str().unwrap();
    assert!(heading.ends_with(" — lane driver add tooling: session_driver"));
    let entry = &text[text.find(heading).unwrap()..];
    assert!(
        entry.contains(
            "- session: session_driver\n- units: 06-d, 07-t/mvp\n- registered by: session_current\n"
        ),
        "{entry}"
    );

    let listing = coordinator_cm(&c, &["lane", "driver", "list"])
        .output()
        .unwrap();
    assert_eq!(listing.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(listing.stdout).unwrap(),
        format!(
            "tooling: session_driver for 06-d, 07-t/mvp (registered {} by session_current)\n",
            added["driver"]["at"].as_str().unwrap()
        )
    );
    let (_, listed) = current_json(&c, &["lane", "driver", "list"]);
    assert_eq!(listed["drivers"][0]["lane"], "tooling");
    assert_eq!(listed["drivers"][0]["session"], "session_driver");
    assert_eq!(journal(&c), text, "a list journals nothing");

    let unchanged = registry(&c);
    for (args, rule, says) in [
        (
            &["tooling", "--session", "bad label", "--unit", "07-t/mvp"][..],
            "lane-driver-session",
            "pass --session <label>",
        ),
        (
            &["tooling", "--session", "session_other"],
            "lane-driver-units",
            "pass --unit <NN-name>",
        ),
        (
            &[
                "tooling",
                "--session",
                "session_other",
                "--unit",
                "tick/mvp",
            ],
            "lane-driver-units",
            "pass --unit with a subcampaign, unit or step",
        ),
        (
            &["tooling", "--session", "session_other", "--unit", ""],
            "lane-driver-units",
            "pass --unit",
        ),
        (
            &[
                "LANE-tooling.md/x",
                "--session",
                "session_other",
                "--unit",
                "07-t",
            ],
            "lane-driver-lane",
            "pass the <name> of LANE-<name>.md",
        ),
        (
            &["mine", "--session", "session_current", "--unit", "07-t"],
            "lane-driver-registrar",
            "a driver never registers itself",
        ),
        (
            &[
                "other",
                "--session",
                "session_other",
                "--unit",
                "08-x",
                "--coordinator",
                "session_driver",
            ],
            "lane-driver-registrar",
            "is registered as the driver of lane `tooling`, and only the coordinator registers a driver: if this session is the coordinator now, `cm lane driver remove tooling` first",
        ),
        (
            &[
                "tooling",
                "--session",
                "session_driver",
                "--unit",
                "07-t/mvp",
                "--unit",
                "06-d",
            ],
            "lane-driver-unchanged",
            "`cm lane driver list` shows it",
        ),
        (
            &[
                "tooling",
                "--session",
                "cse_driver",
                "--unit",
                "07-t/mvp",
                "--unit",
                "06-d",
            ],
            "lane-driver-unchanged",
            "already has driver `session_driver`",
        ),
        (
            &[
                "self",
                "--session",
                "cse_current",
                "--unit",
                "07-t",
                "--coordinator",
                "cse_current",
            ],
            "lane-driver-registrar",
            "a driver never registers itself",
        ),
        (
            &[
                "w",
                "--session",
                "cse_w",
                "--unit",
                "07-t",
                "--coordinator",
                " cse_w",
            ],
            "lane-driver-registrar",
            "a driver never registers itself",
        ),
        (
            &[
                "other",
                "--session",
                "session_other",
                "--unit",
                "08-x",
                "--coordinator",
                "cse_driver",
            ],
            "lane-driver-registrar",
            "`session_driver` is registered as the driver of lane `tooling`",
        ),
    ] {
        let (code, refused) = add(args);
        assert_eq!(code, Some(1), "{args:?}: {refused}");
        let violations = refused["violations"].as_array().unwrap();
        assert_eq!(violations.len(), 1, "{args:?}: {refused}");
        assert_eq!(violations[0]["rule"], rule, "{args:?}: {refused}");
        assert!(
            violations[0]["message"].as_str().unwrap().contains(says),
            "{args:?}: {refused}"
        );
        assert_eq!(registry(&c), unchanged, "{args:?}");
        assert_eq!(journal(&c), text, "{args:?}");
    }

    let replaced = coordinator_cm(
        &c,
        &[
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            "cse_next",
            "--unit",
            "07-t/mvp",
            "--unit",
            "09-z",
        ],
    )
    .output()
    .unwrap();
    assert_eq!(replaced.status.code(), Some(0), "{replaced:?}");
    assert_eq!(
        String::from_utf8(replaced.stdout).unwrap(),
        "lane tooling: driver session_next for 07-t/mvp, 09-z; replaces session_driver\n\
         warning: no declared unit or step is under 09-z yet; it covers steps declared there later\n"
    );
    assert!(
        journal(&c).ends_with("- session: session_next\n- units: 07-t/mvp, 09-z\n- registered by: session_current\n- replaces: session_driver for 06-d, 07-t/mvp\n"),
        "{}",
        journal(&c)
    );

    let (code, removed) = current_json(
        &c,
        &[
            "lane",
            "driver",
            "remove",
            "tooling",
            "--coordinator",
            " cse_other",
        ],
    );
    assert_eq!(code, Some(0), "{removed}");
    assert!(
        removed["journal"]
            .as_str()
            .unwrap()
            .ends_with(" — lane driver remove tooling: session_next")
    );
    assert!(journal(&c).ends_with("- units: 07-t/mvp, 09-z\n- removed by: session_other\n"));
    let (code, readded) = current_json(
        &c,
        &[
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            "session_next",
            "--unit",
            "07-t/mvp",
        ],
    );
    assert_eq!(code, Some(0), "{readded}");
    let (code, removed) = current_json(&c, &["lane", "driver", "remove", "tooling"]);
    assert_eq!(code, Some(0), "{removed}");
    assert!(journal(&c).ends_with("- units: 07-t/mvp\n- removed by: session_current\n"));
    let (_, listed) = current_json(&c, &["lane", "driver", "list"]);
    assert_eq!(listed["drivers"], serde_json::json!([]));

    let text = journal(&c);
    let (code, unknown) = current_json(&c, &["lane", "driver", "remove", "tooling"]);
    assert_eq!(code, Some(1), "{unknown}");
    assert_eq!(unknown["violations"][0]["rule"], "lane-driver-unknown");
    assert!(
        unknown["violations"][0]["message"]
            .as_str()
            .unwrap()
            .contains("lane `tooling` has no registered driver")
    );
    assert_eq!(journal(&c), text);

    let usage = Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("-C")
        .arg(&c.root)
        .args(["lane", "driver", "remove", "tooling"])
        .env_remove("CLAUDE_CODE_REMOTE_SESSION_ID")
        .output()
        .unwrap();
    assert_eq!(usage.status.code(), Some(2), "{usage:?}");
    assert!(String::from_utf8_lossy(&usage.stderr).contains("--coordinator"));
}

#[test]
#[cfg(unix)]
fn next_notes_a_driver_held_claim_without_a_command_and_removing_the_driver_flags_it_again() {
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    assert!(declare(&host, &c, DRIVEN, Lane::ClaudeCloud, &[]).ok());
    launch_for(&host, &c, DRIVEN, "session_driver");

    let act = coordinator_cm(&c, &["next", "--act"]).output().unwrap();
    assert_eq!(act.status.code(), Some(1));
    let flagged = String::from_utf8(act.stdout).unwrap();
    assert!(
        flagged.starts_with(&format!(
            "earlier-coordinator {DRIVEN}: claimed by session_driver"
        )),
        "{flagged}"
    );
    let (_, regular) = current_json(&c, &["next"]);
    assert!(regular.get("driver_held").is_none(), "{regular}");

    let (code, added) = current_json(
        &c,
        &[
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            "session_driver",
            "--unit",
            "07-t/mvp",
        ],
    );
    assert_eq!(code, Some(0), "{added}");

    let act = coordinator_cm(&c, &["next", "--act"]).output().unwrap();
    assert_eq!(act.status.code(), Some(0), "{act:?}");
    assert!(act.stdout.is_empty(), "{act:?}");
    let (code, act) = current_json(&c, &["next", "--act"]);
    assert_eq!(code, Some(0));
    assert_eq!(act["actionable"], serde_json::json!([]));
    assert!(
        act.get("driver_held").is_none(),
        "--act prints act lines only: {act}"
    );

    let (code, regular) = current_json(&c, &["next"]);
    assert_eq!(code, Some(0), "{regular}");
    assert_eq!(regular["actionable"], serde_json::json!([]));
    let held = regular["driver_held"].as_array().unwrap();
    assert_eq!(held.len(), 1, "{regular}");
    let note = format!(
        "note: {DRIVEN} is held by session_driver, driver of lane tooling (generation 1, claimed {})",
        held[0]["since"].as_str().unwrap()
    );
    assert_eq!(
        held[0],
        serde_json::json!({
            "target": DRIVEN,
            "driver": "session_driver",
            "driver_lane": "tooling",
            "generation": 1,
            "since": held[0]["since"],
            "note": note,
        })
    );
    assert!(held[0].get("command").is_none());
    let text = coordinator_cm(&c, &["next"]).output().unwrap();
    let text = String::from_utf8(text.stdout).unwrap();
    assert_eq!(
        text.lines().filter(|line| *line == note).count(),
        1,
        "the note is one unnumbered line: {text}"
    );
    let (_, named) = current_json(&c, &["next", DRIVEN]);
    assert_eq!(named["driver_held"][0]["target"], DRIVEN, "{named}");
    let (_, other_lane) = current_json(&c, &["next", "--lane", "codex"]);
    assert!(other_lane.get("driver_held").is_none(), "{other_lane}");
    let own = coordinator_cm(&c, &["--json", "next"])
        .env("CLAUDE_CODE_REMOTE_SESSION_ID", "session_driver")
        .output()
        .unwrap();
    let own: serde_json::Value = serde_json::from_slice(&own.stdout).unwrap();
    assert!(own.get("driver_held").is_none(), "{own}");
    assert_eq!(own["actionable"], serde_json::json!([]));

    let (code, removed) = current_json(&c, &["lane", "driver", "remove", "tooling"]);
    assert_eq!(code, Some(0), "{removed}");
    let (code, targets) = earlier_coordinators(&c);
    assert_eq!(code, Some(1));
    assert_eq!(targets, [DRIVEN]);
    let (_, regular) = current_json(&c, &["next"]);
    assert!(regular.get("driver_held").is_none(), "{regular}");
}

#[test]
#[cfg(unix)]
fn an_unreadable_lane_driver_registry_is_refused_with_the_command_that_restores_it() {
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    assert!(declare(&host, &c, DRIVEN, Lane::ClaudeCloud, &[]).ok());
    launch_for(&host, &c, DRIVEN, "session_driver");
    let registry = c.root.join(".cm/lane-drivers.json");
    let before = journal(&c);
    for (contents, says) in [
        (
            "<<<<<<< ours\n",
            "restore it with `git checkout HEAD -- .cm/lane-drivers.json`, or delete it if it was never committed",
        ),
        (
            "{\"drivers\": {}, \"schema\": 2}\n",
            "if a newer cm wrote it, upgrade cm",
        ),
        (
            "{\"drivers\": {\"tooling\": {\"session\": \"session_driver\", \"units\": [\"07-t\"], \"at\": \"2026-11-25T07:00Z\", \"by\": \"session_current\", \"expires\": \"2026-11-26T00:00Z\"}}}\n",
            "unknown field `expires`",
        ),
    ] {
        fs::write(&registry, contents).unwrap();
        for args in [
            &["next", "--act"][..],
            &["next"],
            &["next", DRIVEN],
            &["lane", "driver", "list"],
            &[
                "lane",
                "driver",
                "add",
                "tooling",
                "--session",
                "session_driver",
                "--unit",
                "07-t",
            ],
            &["lane", "driver", "remove", "tooling"],
            &["lint"],
        ] {
            let (code, refused) = current_json(&c, args);
            assert_eq!(code, Some(1), "{args:?}: {refused}");
            let violation = refused["violations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|violation| violation["rule"] == "lane-drivers-unreadable")
                .unwrap_or_else(|| panic!("{args:?}: {refused}"));
            assert_eq!(violation["path"], ".cm/lane-drivers.json");
            assert!(
                violation["message"].as_str().unwrap().contains(says),
                "{args:?}: {refused}"
            );
        }
        assert_eq!(fs::read_to_string(&registry).unwrap(), contents);
        assert_eq!(journal(&c), before);
    }
}

#[test]
#[cfg(unix)]
fn a_registry_change_whose_journal_entry_fails_leaves_the_registry_as_it_was_and_a_retry_journals_it()
 {
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    assert!(declare(&host, &c, DRIVEN, Lane::ClaudeCloud, &[]).ok());
    launch_for(&host, &c, DRIVEN, "session_driver");
    // A directory where the journal's atomic write puts its temporary file fails the append.
    let obstruction = c.root.join(".JOURNAL.md.cm-tmp");
    let attempt = |args: &[&str], title: &str| {
        let before = (registry(&c), journal(&c));
        fs::create_dir(&obstruction).unwrap();
        let (code, failed) = current_json(&c, args);
        assert_eq!(code, Some(1), "{args:?}: {failed}");
        assert_eq!(failed["violations"][0]["rule"], "lane-driver-journal-write");
        let message = failed["violations"][0]["message"].as_str().unwrap();
        assert!(
            message.contains(".JOURNAL.md.cm-tmp")
                && message.contains("changed nothing")
                && message.contains("re-run the same command"),
            "{args:?}: {failed}"
        );
        assert_eq!(
            (registry(&c), journal(&c)),
            before,
            "{args:?}: a failed journal append leaves the registry as it was"
        );
        fs::remove_dir(&obstruction).unwrap();
        let (code, retried) = current_json(&c, args);
        assert_eq!(code, Some(0), "{args:?}: {retried}");
        assert!(
            retried["journal"].as_str().unwrap().ends_with(title),
            "{args:?}: {retried}"
        );
        assert!(journal(&c).contains(retried["journal"].as_str().unwrap()));
    };

    let add = [
        "lane",
        "driver",
        "add",
        "tooling",
        "--session",
        "session_driver",
        "--unit",
        "07-t/mvp",
    ];
    let before = registry(&c);
    fs::create_dir(&obstruction).unwrap();
    assert_eq!(current_json(&c, &add).0, Some(1));
    assert_eq!(registry(&c), before);
    assert_eq!(earlier_coordinators(&c), (Some(1), vec![DRIVEN.to_owned()]));
    fs::remove_dir(&obstruction).unwrap();
    attempt(&add, " — lane driver add tooling: session_driver");
    assert_eq!(earlier_coordinators(&c), (Some(0), Vec::new()));

    attempt(
        &[
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            "session_next",
            "--unit",
            "07-t/mvp",
        ],
        " — lane driver add tooling: session_next",
    );
    assert!(journal(&c).ends_with("- replaces: session_driver for 07-t/mvp\n"));
    attempt(
        &["lane", "driver", "remove", "tooling"],
        " — lane driver remove tooling: session_next",
    );
    let (_, listed) = current_json(&c, &["lane", "driver", "list"]);
    assert_eq!(listed["drivers"], serde_json::json!([]));
}

#[test]
#[cfg(unix)]
fn a_registry_write_that_fails_after_its_journal_entry_is_refused_with_the_registry_as_it_was_and_the_rerun()
 {
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    assert!(declare(&host, &c, DRIVEN, Lane::ClaudeCloud, &[]).ok());
    launch_for(&host, &c, DRIVEN, "session_driver");
    // A directory where the registry's atomic write puts its temporary file fails the write.
    let obstruction = c.root.join(".cm/.lane-drivers.json.cm-tmp");
    let attempt = |args: &[&str], title: &str| {
        let registered = registry(&c);
        let entries = journal(&c).matches(title).count();
        fs::create_dir(&obstruction).unwrap();
        let (code, failed) = current_json(&c, args);
        assert_eq!(code, Some(1), "{args:?}: {failed}");
        assert_eq!(
            failed["violations"][0]["rule"], "lane-driver-write",
            "{failed}"
        );
        assert_eq!(failed["violations"][0]["path"], ".cm/lane-drivers.json");
        let message = failed["violations"][0]["message"].as_str().unwrap();
        assert!(
            message.contains("is journaled (")
                && message.contains("the registry is as it was")
                && message.contains("re-run the same command, which journals it again"),
            "{args:?}: {failed}"
        );
        assert_eq!(registry(&c), registered, "{args:?}");
        assert_eq!(journal(&c).matches(title).count(), entries + 1, "{args:?}");
        fs::remove_dir(&obstruction).unwrap();
        let (code, retried) = current_json(&c, args);
        assert_eq!(code, Some(0), "{args:?}: {retried}");
        assert_eq!(journal(&c).matches(title).count(), entries + 2, "{args:?}");
    };

    let add = [
        "lane",
        "driver",
        "add",
        "tooling",
        "--session",
        "session_driver",
        "--unit",
        "07-t/mvp",
    ];
    fs::create_dir(&obstruction).unwrap();
    assert_eq!(current_json(&c, &add).0, Some(1));
    assert_eq!(earlier_coordinators(&c), (Some(1), vec![DRIVEN.to_owned()]));
    fs::remove_dir(&obstruction).unwrap();
    assert_eq!(current_json(&c, &add).0, Some(0));
    assert_eq!(earlier_coordinators(&c), (Some(0), Vec::new()));

    attempt(
        &[
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            "session_next",
            "--unit",
            "07-t/mvp",
        ],
        "lane driver add tooling: session_next",
    );
    attempt(
        &["lane", "driver", "remove", "tooling"],
        "lane driver remove tooling: session_next",
    );
    let (_, listed) = current_json(&c, &["lane", "driver", "list"]);
    assert_eq!(listed["drivers"], serde_json::json!([]));
}

#[test]
#[cfg(unix)]
fn a_driver_registered_as_cse_covers_its_explicit_cse_claim_and_its_env_derived_session_claim() {
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    assert!(declare(&host, &c, DRIVEN, Lane::ClaudeCloud, &[]).ok());
    launch_for(&host, &c, DRIVEN, "session_earlier");
    let claim = |expect: &str, explicit: bool| {
        let mut command = coordinator_cm(&c, &["attempt", DRIVEN, "claim", "--expect", expect]);
        if explicit {
            command.args(["--coordinator", "cse_A"]);
        } else {
            command.env("CLAUDE_CODE_REMOTE_SESSION_ID", "cse_A");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let unit = store::load_unit(&c.root.join("07-t/mvp")).unwrap();
        let attempt = unit.steps["driven"].attempt.clone().unwrap();
        (attempt.coordinator, attempt.generation)
    };
    let held = |c: &Campaign| {
        let act = coordinator_cm(c, &["next", "--act"]).output().unwrap();
        assert_eq!(act.status.code(), Some(0), "{act:?}");
        assert!(act.stdout.is_empty(), "{act:?}");
        let (code, regular) = current_json(c, &["next"]);
        assert_eq!(code, Some(0), "{regular}");
        regular["driver_held"][0].clone()
    };

    assert_eq!(claim("1", true), ("cse_A".to_owned(), 2));
    let (code, act) = current_json(&c, &["next", "--act"]);
    assert_eq!(code, Some(1));
    assert_eq!(
        act["actionable"][0]["command"],
        format!("cm attempt {DRIVEN} claim --expect 2")
    );

    let (code, added) = current_json(
        &c,
        &[
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            "cse_A",
            "--unit",
            "07-t/mvp",
        ],
    );
    assert_eq!(code, Some(0), "{added}");
    assert_eq!(added["driver"]["session"], "session_A");
    let listing = coordinator_cm(&c, &["lane", "driver", "list"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(listing.stdout).unwrap(),
        format!(
            "tooling: session_A for 07-t/mvp (registered {} by session_current)\n",
            added["driver"]["at"].as_str().unwrap()
        )
    );

    let note = held(&c);
    assert_eq!(note["driver"], "cse_A");
    assert_eq!(note["generation"], 2);
    assert!(
        note["note"].as_str().unwrap().starts_with(&format!(
            "note: {DRIVEN} is held by cse_A, driver of lane tooling (generation 2, claimed "
        )),
        "{note}"
    );

    let own = coordinator_cm(&c, &["--json", "next"])
        .env("CLAUDE_CODE_REMOTE_SESSION_ID", "cse_A")
        .output()
        .unwrap();
    assert_eq!(own.status.code(), Some(0), "{own:?}");
    let own: serde_json::Value = serde_json::from_slice(&own.stdout).unwrap();
    assert!(own.get("driver_held").is_none(), "{own}");
    assert_eq!(own["actionable"], serde_json::json!([]));

    assert_eq!(claim("2", false), ("session_A".to_owned(), 3));
    let note = held(&c);
    assert_eq!(note["driver"], "session_A");
    assert_eq!(note["generation"], 3);
}

#[test]
#[cfg(unix)]
fn a_session_never_sees_its_own_explicit_cse_claim_as_an_earlier_coordinator() {
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    assert!(declare(&host, &c, DRIVEN, Lane::ClaudeCloud, &[]).ok());
    launch_for(&host, &c, DRIVEN, "session_earlier");
    let claimed = coordinator_cm(
        &c,
        &[
            "attempt",
            DRIVEN,
            "claim",
            "--expect",
            "1",
            "--coordinator",
            "cse_A",
        ],
    )
    .output()
    .unwrap();
    assert!(claimed.status.success(), "{claimed:?}");
    let registry = c.root.join(".cm/lane-drivers.json");
    let entry = |session: &str, unit: &str| {
        format!(
            r#"{{"drivers": {{"tooling": {{"session": "{session}", "units": ["{unit}"], "at": "2026-11-25T07:00Z", "by": "session_current"}}}}}}"#
        )
    };
    for drivers in [
        None,
        Some(entry("session_A", "08-x")),
        Some(entry("session_D", "07-t/mvp")),
    ] {
        match &drivers {
            Some(text) => fs::write(&registry, text).unwrap(),
            None => assert!(!registry.exists()),
        }
        for (viewer, earlier) in [("cse_A", false), ("cse_B", true)] {
            let output = coordinator_cm(&c, &["--json", "next", "--act"])
                .env("CLAUDE_CODE_REMOTE_SESSION_ID", viewer)
                .output()
                .unwrap();
            let act: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let listed = act["actionable"]
                .as_array()
                .unwrap()
                .iter()
                .any(|action| action["kind"] == "earlier-coordinator");
            assert_eq!(listed, earlier, "{viewer} with {drivers:?}: {act}");
            assert_eq!(output.status.code(), Some(i32::from(earlier)), "{act}");
        }
    }
}

#[test]
#[cfg(unix)]
fn re_adding_a_registry_entry_written_as_cse_rewrites_it_as_session_and_journals_the_one_replaced()
{
    let host = Fake {
        now: Timestamp::now(),
    };
    for spelling in ["cse_driver", "session_driver"] {
        let c = campaign(&host);
        assert!(declare(&host, &c, DRIVEN, Lane::ClaudeCloud, &[]).ok());
        fs::write(
            c.root.join(".cm/lane-drivers.json"),
            r#"{"drivers": {"tooling": {"session": "cse_driver", "units": ["07-t/mvp"], "at": "2026-11-25T07:00Z", "by": "session_current"}}}"#,
        )
        .unwrap();
        let add = [
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            spelling,
            "--unit",
            "07-t/mvp",
        ];
        let added = coordinator_cm(&c, &add).output().unwrap();
        assert_eq!(added.status.code(), Some(0), "{spelling}: {added:?}");
        assert_eq!(
            String::from_utf8(added.stdout).unwrap(),
            "lane tooling: driver session_driver for 07-t/mvp; replaces cse_driver\n"
        );
        assert!(
            journal(&c).ends_with("- session: session_driver\n- units: 07-t/mvp\n- registered by: session_current\n- replaces: cse_driver for 07-t/mvp\n"),
            "{}",
            journal(&c)
        );
        let (code, again) = current_json(&c, &add);
        assert_eq!(code, Some(1), "{again}");
        assert_eq!(again["violations"][0]["rule"], "lane-driver-unchanged");
    }
}

#[test]
#[cfg(unix)]
fn a_registry_entry_written_as_cse_covers_its_session_claims_and_is_guarded_as_registered() {
    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    assert!(declare(&host, &c, DRIVEN, Lane::ClaudeCloud, &[]).ok());
    launch_for(&host, &c, DRIVEN, "session_driver");
    fs::write(
        c.root.join(".cm/lane-drivers.json"),
        r#"{"drivers": {"tooling": {"session": "cse_driver", "units": ["07-t/mvp"], "at": "2026-11-25T07:00Z", "by": "session_current"}}}"#,
    )
    .unwrap();
    assert_eq!(earlier_coordinators(&c), (Some(0), Vec::new()));
    let (_, regular) = current_json(&c, &["next"]);
    assert_eq!(
        regular["driver_held"][0]["driver_lane"], "tooling",
        "{regular}"
    );
    let (code, refused) = current_json(
        &c,
        &[
            "lane",
            "driver",
            "add",
            "other",
            "--session",
            "session_other",
            "--unit",
            "08-x",
            "--coordinator",
            "session_driver",
        ],
    );
    assert_eq!(code, Some(1), "{refused}");
    assert_eq!(refused["violations"][0]["rule"], "lane-driver-registrar");
}

/// GitHub as these open PRs, each clean and green at its head.
struct GreenPulls(BTreeMap<String, String>);

impl Forge for GreenPulls {
    fn pull(&self, url: &str) -> Result<Pull, ForgeError> {
        Ok(Pull {
            state: PullState::Open,
            merge_commit: None,
            merged_at: None,
            head: self.0.get(url).map(|head| CommitSha::new(head.clone())),
            head_ref: None,
            head_repo: None,
            base: Some(CommitSha::new("b".repeat(40))),
            mergeable_state: Some("clean".to_owned().into()),
        })
    }
    fn checks(
        &self,
        _: &cm::forge::GithubRepo,
        _: &CommitSha,
    ) -> Result<Vec<cm::forge::CheckState>, ForgeError> {
        Ok(vec![cm::forge::CheckState {
            name: "test".into(),
            state: "success".to_owned().into(),
        }])
    }
    fn tag_exists(
        &self,
        _: &cm::forge::GithubRepo,
        _: &cm::forge::TagName,
    ) -> Result<bool, ForgeError> {
        Ok(false)
    }
    fn tag_contains(
        &self,
        _: &cm::forge::GithubRepo,
        _: &cm::forge::TagName,
        _: &CommitSha,
    ) -> Result<bool, ForgeError> {
        Ok(false)
    }
}

#[cfg(unix)]
#[test]
fn a_script_pin_is_merge_ready_on_clean_green_ci_and_owes_no_review() {
    let host = at("2026-11-25T08:00:00Z");
    let c = campaign(&host);
    let mut heads = BTreeMap::new();
    let mut seen = BTreeMap::new();
    for (step, pr, lane, work) in [
        (
            "01-a/u/pin",
            "https://github.com/xrl/rpi-homelab/pull/1",
            Lane::Coordinator,
            Work::Rollout,
        ),
        (
            "01-a/u/publish",
            "https://github.com/xrl/rpi-homelab/pull/2",
            Lane::Coordinator,
            Work::Rollout,
        ),
        (
            "01-a/u/local",
            "https://github.com/o/r/pull/3",
            Lane::Pi,
            Work::Code,
        ),
    ] {
        assert!(declare_work(&host, &c, step, lane, &[], work).ok());
        kickoff(&c, step);
        open_pr(&host, &c, step, pr);
        let head = plan::track(&plan::load_units(&c.root).unwrap(), step)
            .unwrap()
            .evidence
            .sha
            .clone()
            .unwrap();
        heads.insert(pr.to_owned(), head.clone());
        seen.insert(
            pr.to_owned(),
            plan::Observed {
                base: Some("b".repeat(40)),
                ci_head: Some(head.clone()),
                ci_base: Some("b".repeat(40)),
                ci_green: Some(true),
                target: step.to_owned(),
                at: "2026-11-25T08:00Z".into(),
                head: Some(head),
                head_ref: None,
                head_repo: None,
                mergeable_state: Some("clean".to_owned().into()),
            },
        );
    }
    store::write_json(&plan::pulls_path(&c.root), &seen).unwrap();
    let next = plan::next_with(&c.root, None, None, host.now, Some(&GreenPulls(heads))).unwrap();
    let kinds: Vec<(String, String)> = next.fields["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| ["merge-ready", "review-owed"].contains(&action["kind"].as_str().unwrap()))
        .map(|action| {
            (
                action["kind"].as_str().unwrap().to_owned(),
                action["target"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    // The pin merges on CI alone; the config rollout is owed its reviews, and so is a PR from a
    // lane no model writes in, which needs any one verdict.
    assert_eq!(
        kinds,
        [
            ("review-owed".to_owned(), "01-a/u/local".to_owned()),
            ("merge-ready".to_owned(), "01-a/u/pin".to_owned()),
            ("review-owed".to_owned(), "01-a/u/publish".to_owned()),
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_pi_or_undeclared_lane_pr_is_merge_ready_after_one_verdict() {
    let host = at("2026-11-25T08:00:00Z");
    let c = campaign(&host);
    let mut heads = BTreeMap::new();
    let mut seen = BTreeMap::new();
    assert!(declare(&host, &c, "01-a/u/local", Lane::Pi, &[]).ok());
    for (step, pr) in [
        ("01-a/u/local", "https://github.com/o/r/pull/3"),
        ("01-a/u/loose", "https://github.com/o/r/pull/4"),
    ] {
        kickoff(&c, step);
        open_pr(&host, &c, step, pr);
        let head = plan::track(&plan::load_units(&c.root).unwrap(), step)
            .unwrap()
            .evidence
            .sha
            .clone()
            .unwrap();
        heads.insert(pr.to_owned(), head.clone());
        seen.insert(
            pr.to_owned(),
            plan::Observed {
                base: Some("b".repeat(40)),
                ci_head: Some(head.clone()),
                ci_base: Some("b".repeat(40)),
                ci_green: Some(true),
                target: step.to_owned(),
                at: "2026-11-25T08:00Z".into(),
                head: Some(head),
                head_ref: None,
                head_repo: None,
                mergeable_state: Some("clean".to_owned().into()),
            },
        );
    }
    store::write_json(&plan::pulls_path(&c.root), &seen).unwrap();
    let forge = GreenPulls(heads.clone());
    let kinds = || {
        plan::next_with(&c.root, None, None, host.now, Some(&forge))
            .unwrap()
            .fields["actionable"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|action| {
                ["merge-ready", "review-owed"].contains(&action["kind"].as_str().unwrap())
            })
            .map(|action| {
                (
                    action["kind"].as_str().unwrap().to_owned(),
                    action["target"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let owed = |step: &str| ("review-owed".to_owned(), step.to_owned());
    let ready = |step: &str| ("merge-ready".to_owned(), step.to_owned());
    assert_eq!(kinds(), [owed("01-a/u/local"), owed("01-a/u/loose")]);
    // One cleared verdict, from any reviewer, is all a lane no model writes in needs: no Astra
    // receipt binds it.
    for (step, pr) in [
        ("01-a/u/local", "https://github.com/o/r/pull/3"),
        ("01-a/u/loose", "https://github.com/o/r/pull/4"),
    ] {
        let head = &heads[pr];
        let report = c.root.join(format!("{step}/evidence/review.md"));
        fs::create_dir_all(report.parent().unwrap()).unwrap();
        fs::write(
            &report,
            format!("# Review\n\nRead.\n\n```cm-review\nhead: {head}\n```\n\nACCEPT\n"),
        )
        .unwrap();
        let recorded = cm::verdict::record(
            &host,
            &c.root,
            &parse_target(step, true).unwrap(),
            &report,
            Some("claude"),
            None,
        )
        .unwrap();
        assert!(recorded.ok(), "{step}: {:?}", recorded.violations);
    }
    assert_eq!(kinds(), [ready("01-a/u/local"), ready("01-a/u/loose")]);
}

#[cfg(unix)]
#[test]
fn a_now_unit_sorts_first_in_next_act_and_the_card() {
    let host = at("2026-11-22T10:00:00Z");
    let c = campaign(&host);
    for step in ["01-a/u/first", "01-b/v/second"] {
        assert!(declare(&host, &c, step, Lane::ClaudeCloud, &[]).ok());
        kickoff(&c, step);
    }
    let order = |c: &Campaign| {
        let next = plan::next_at(&c.root, None, None, host.now).unwrap();
        let steps: Vec<String> = next.fields["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["target"].as_str().unwrap().to_owned())
            .collect();
        let actions: Vec<String> = next.fields["actionable"]
            .as_array()
            .unwrap()
            .iter()
            .map(|action| action["target"].as_str().unwrap().to_owned())
            .collect();
        (steps, actions)
    };
    let amend = |target: &str, priority: cm::state::Priority| {
        commands::amend(
            &host,
            &c.root,
            &parse_target(target, false).unwrap(),
            &commands::Amendment {
                priority: Some(priority),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let alphabetical = vec!["01-a/u/first".to_owned(), "01-b/v/second".to_owned()];
    assert_eq!(order(&c), (alphabetical.clone(), alphabetical.clone()));
    let amended = amend("01-b/v", cm::state::Priority::Now);
    assert!(amended.ok(), "{:?}", amended.violations);
    assert_eq!(amended.fields["changes"][0], "priority whenever → now");
    let now_first = vec!["01-b/v/second".to_owned(), "01-a/u/first".to_owned()];
    assert_eq!(order(&c), (now_first.clone(), now_first));
    assert_eq!(
        rules(&amend("01-b/v", cm::state::Priority::Now)),
        ["amend-empty"]
    );
    // Beside step flags, --priority rides along with the step's amendment; a unit takes no
    // step flags.
    let both = commands::amend(
        &host,
        &c.root,
        &parse_target("01-a/u/first", true).unwrap(),
        &commands::Amendment {
            lane: Some(Lane::Codex),
            priority: Some(cm::state::Priority::Now),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(both.ok(), "{:?}", both.violations);
    assert_eq!(
        both.fields["changes"].as_array().unwrap().last().unwrap(),
        "priority whenever → now"
    );
    let unit_flags = commands::amend(
        &host,
        &c.root,
        &parse_target("01-b/v", false).unwrap(),
        &commands::Amendment {
            lane: Some(Lane::Codex),
            priority: Some(cm::state::Priority::Whenever),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rules(&unit_flags), ["amend-target"]);
    // --priority alone on a step amends its unit.
    let alone = amend("01-a/u/first", cm::state::Priority::Whenever);
    assert!(alone.ok(), "{:?}", alone.violations);
    assert_eq!(alone.fields["target"], "01-a/u");
    let act = coordinator_cm(&c, &["next", "--act"]).output().unwrap();
    let act = String::from_utf8(act.stdout).unwrap();
    assert!(
        act.lines().next().unwrap().contains("01-b/v/second"),
        "{act}"
    );
    let synced = sync(&host, &FakeForge::default(), &c.root).unwrap();
    assert!(synced.ok(), "{:?}", synced.violations);
    let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
    let next = card.split_once("## Next\n\n").unwrap().1;
    assert!(next.starts_with("1. `01-b/v/second`"), "{card}");
    assert!(
        fs::read_to_string(c.root.join("JOURNAL.md"))
            .unwrap()
            .contains("amend 01-b/v")
    );
}

#[cfg(unix)]
#[test]
fn card_guarantee_lines_name_the_oldest_of_each_wait() {
    let old = at("2026-11-22T08:00:00Z");
    let host = at("2026-11-22T16:00:00Z");
    let c = campaign(&old);
    for (release, repo) in [
        ("00-release/widget/1.0.0", "o/widget"),
        ("00-release/gadget/1.0.0", "o/gadget"),
    ] {
        assert!(declare_release(&old, &c, release, repo, "v{version}").ok());
        set_track(&old, &c, release, Phase::Released, Evidence::default());
    }
    assert!(declare(&old, &c, "01-a/u/one", Lane::Codex, &[]).ok());
    set_track(
        &old,
        &c,
        "01-a/u/one",
        Phase::Merged,
        Evidence {
            pr: Some("https://github.com/o/widget/pull/1".into()),
            sha: Some("a".repeat(40)),
            merged_at: Some("2026-11-22T09:00:00Z".into()),
            ..Evidence::default()
        },
    );
    for (pin, gate) in [
        ("01-a/u/widget-pin", "tag:widget@1.0.0"),
        ("01-a/u/gadget-pin", "tag:gadget@1.0.0"),
    ] {
        assert!(declare_work(&old, &c, pin, Lane::Coordinator, &[gate], Work::Rollout).ok());
    }
    set_track(
        &old,
        &c,
        "01-a/u/widget-pin",
        Phase::Deployed,
        Evidence::default(),
    );
    assert!(declare(&old, &c, "01-a/u/open", Lane::ClaudeCloud, &[]).ok());
    launch_for(&old, &c, "01-a/u/open", "session_current");
    assert!(declare(&old, &c, "01-a/u/ready", Lane::ClaudeCloud, &[]).ok());
    kickoff(&c, "01-a/u/ready");
    sync(&host, &FakeForge::default(), &c.root).unwrap();
    let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
    let lines: Vec<&str> = card
        .lines()
        .skip_while(|line| !line.starts_with("Actionable: "))
        .skip(1)
        .take(6)
        .collect();
    assert_eq!(
        lines,
        [
            "Deployed in 24 h: 1 (last: 2026-11-22T08:00Z)",
            "Oldest open code card: 01-a/u/open since 2026-11-22T08:00:00Z",
            "Oldest merge-ready: —",
            "Oldest unreleased merge: 01-a/u/one since 2026-11-22T09:00:00Z",
            "Oldest undeployed tag: gadget@1.0.0 since 2026-11-22T08:00Z",
            "Launchable at sync: 1 (oldest: 2026-11-22T08:00:00Z)",
        ],
        "{card}"
    );
    // `last` is the newest deploy ever, not the newest inside the window.
    sync(&at("2026-11-25T16:00:00Z"), &FakeForge::default(), &c.root).unwrap();
    let card = fs::read_to_string(c.root.join("CARD.md")).unwrap();
    assert!(
        card.lines()
            .any(|line| line == "Deployed in 24 h: 0 (last: 2026-11-22T08:00Z)"),
        "{card}"
    );
}

#[test]
fn weight_is_simple_only_when_the_checklist_holds() {
    use cm::plan::{Weight, weight_check};
    let line = |text: &str| weight_check(&format!("# Kickoff\n\n{text}\n\nGo.\n"));
    for simple in [
        "Weight: simple — repos: dekopon; files: 3; surface: none",
        "- weight: Simple - repos: `dekopon`; files: src/a.rs, src/b.rs; surface: `none`",
        "WEIGHT: simple: repos: dekopon; files: 2 files; surface: None",
    ] {
        assert_eq!(line(simple), Ok(Weight::Simple), "{simple}");
    }
    for complex in [
        "Weight: complex — repos: dekopon; files: 1; surface: none",
        "Weight: complex — repos: dekopon, cm; files: 12 files; surface: auth",
        "No weight line.",
    ] {
        assert_eq!(line(complex), Ok(Weight::Complex), "{complex}");
    }
    for (contradicted, why) in [
        (
            "Weight: simple — repos: dekopon, cm; files: 1; surface: none",
            "2 repo(s)",
        ),
        (
            "Weight: simple — repos: dekopon; files: 12; surface: none",
            "12 file(s)",
        ),
        (
            "Weight: simple — repos: dekopon; files: 4 files; surface: none",
            "4 file(s)",
        ),
        (
            "Weight: simple — repos: dekopon; files: ; surface: none",
            "no file(s)",
        ),
        (
            "Weight: simple — repos: dekopon; files: 1; surface: auth",
            "surface auth",
        ),
    ] {
        let refused = line(contradicted).unwrap_err();
        assert_eq!(refused.rule, "weight-contradiction", "{contradicted}");
        assert!(refused.message.contains(why), "{}", refused.message);
    }
    for malformed in [
        "Weight: simple",
        "Weight: easy — repos: dekopon; files: 1; surface: none",
        "Weight: simple — repos: dekopon; files: 1",
        "Weight: simple repos: dekopon; files: 1; surface: none",
    ] {
        assert_eq!(
            line(malformed).unwrap_err().rule,
            "weight-malformed",
            "{malformed}"
        );
    }
}

#[test]
fn kickoff_files_and_lint_refuse_a_weight_line_by_code() {
    let host = at("2026-11-22T10:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/card", Lane::Codex, &[]).ok());
    let amend = |kickoff: &str| {
        commands::amend(
            &host,
            &c.root,
            &parse_target("01-a/u/card", true).unwrap(),
            &commands::Amendment {
                kickoff: Some(kickoff.to_owned()),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let contradicted = "Go.\n\nWeight: simple — repos: dekopon, cm; files: 1; surface: none\n";
    assert_eq!(rules(&amend(contradicted)), ["weight-contradiction"]);
    assert!(amend("Go.\n\nWeight: simple — repos: dekopon; files: 1; surface: none\n").ok());
    let next = plan::next_at(&c.root, None, None, host.now).unwrap();
    assert_eq!(next.fields["steps"][0]["weight"], "simple");
    // A hand edit is caught by lint, by the same code.
    fs::write(
        c.root.join("01-a/u/card/kickoff.md"),
        "Go.\n\nWeight: simple — repos: dekopon\n",
    )
    .unwrap();
    let linted = lint(&c.root).unwrap();
    assert!(
        linted
            .violations
            .iter()
            .any(|v| v.rule == "weight-malformed" && v.path == "01-a/u/card"),
        "{:?}",
        linted.violations
    );
}

#[cfg(unix)]
#[test]
fn an_owner_queue_block_names_an_open_item_and_add_block_files_and_blocks_in_one_write() {
    let host = at("2026-11-25T02:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/park", Lane::Codex, &[]).ok());
    let queue = c.root.join("OWNER-QUEUE.md");
    // A number guessed from the journal names no open item.
    assert_eq!(
        rules(&advance(
            &host,
            &c,
            "01-a/u/park",
            "blocked:until:owner-queue:31",
            Evidence::default()
        )),
        ["owner-queue-not-open"]
    );
    let item = cm::ledger::QueueItem {
        title: "Chart termination",
        context: "the broker quotes a token on a parse error",
        question: "Redact it in the chart?",
        recommendation: "yes",
    };
    // A step that cannot block refuses the whole command: no item is filed.
    let before = fs::read_to_string(&queue).unwrap();
    let refused = cm::ledger::owner_queue_add_blocking(
        &host,
        &c.root,
        &item,
        Some(&parse_target("01-a/u/missing", true).unwrap()),
    )
    .unwrap();
    assert!(!refused.ok());
    assert_eq!(fs::read_to_string(&queue).unwrap(), before);
    let filed = cm::ledger::owner_queue_add_blocking(
        &host,
        &c.root,
        &item,
        Some(&parse_target("01-a/u/park", true).unwrap()),
    )
    .unwrap();
    assert!(filed.ok(), "{:?}", filed.violations);
    assert_eq!(filed.fields["item"], 1);
    assert!(
        fs::read_to_string(&queue)
            .unwrap()
            .contains("## 1. Chart termination\n")
    );
    assert_eq!(
        state(&c, "01-a/u/park"),
        Phase::Blocked("until:owner-queue:1".into())
    );
    let linted = |c: &Campaign| {
        lint(&c.root)
            .unwrap()
            .violations
            .into_iter()
            .filter(|v| v.rule.starts_with("owner-queue-"))
            .map(|v| (v.rule, v.path))
            .collect::<Vec<_>>()
    };
    assert!(linted(&c).is_empty());
    // The answer arrives after the block: the block holds and is met, not dangling.
    let answered =
        cm::ledger::owner_queue_answer(&at("2026-11-25T03:00:00Z"), &c.root, 1, "Redact it.")
            .unwrap();
    assert!(answered.ok(), "{:?}", answered.violations);
    assert!(linted(&c).is_empty());
    // A block written after its item closed holds nothing; a hand-written heading is not cm's.
    set_track(
        &at("2026-11-25T04:00:00Z"),
        &c,
        "01-a/u/park",
        Phase::Blocked("until:owner-queue:1".into()),
        Evidence::default(),
    );
    let text = fs::read_to_string(&queue).unwrap();
    fs::write(
        &queue,
        format!("{text}\n## Chart termination (item 1)\n\nContext: x\nQuestion?\nRecommendation: y\nAnswer:\n"),
    )
    .unwrap();
    assert_eq!(
        linted(&c),
        [
            ("owner-queue-heading", "OWNER-QUEUE.md".to_owned()),
            ("owner-queue-dangling", "01-a/u/park".to_owned()),
        ]
    );
}

#[cfg(unix)]
#[test]
fn an_owner_queue_number_past_u32_is_refused_by_the_one_item_parser() {
    let host = at("2026-11-25T02:00:00Z");
    let c = campaign(&host);
    assert!(declare(&host, &c, "01-a/u/park", Lane::Codex, &[]).ok());
    let refused = commands::advance(
        &host,
        &c.root,
        &parse_target("01-a/u/park", true).unwrap(),
        &Phase::Blocked("until:owner-queue:4294967296".into()),
        &Evidence::default(),
        None,
        None,
    );
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("positive item number")
    );
    assert_eq!(state(&c, "01-a/u/park"), Phase::Drafted);
    // State written by hand with such a number does not even load: the one parser refuses it.
    set_track(
        &host,
        &c,
        "01-a/u/park",
        Phase::Blocked("until:owner-queue:4294967296".into()),
        Evidence::default(),
    );
    let linted = lint(&c.root).unwrap();
    assert!(
        linted
            .violations
            .iter()
            .any(|v| v.rule == "state-parse" && v.message.contains("positive item number")),
        "{:?}",
        linted.violations
    );
    assert!(plan::next_at(&c.root, None, None, host.now).is_err());
}

#[cfg(unix)]
#[test]
fn one_parts_merge_is_not_its_steps_deploy() {
    let host = at("2026-11-22T16:00:00Z");
    let c = campaign(&host);
    assert!(
        declare_work(
            &host,
            &c,
            "01-a/u/pin",
            Lane::Coordinator,
            &[],
            Work::Rollout
        )
        .ok()
    );
    let moved = |target: &str| {
        let dir = c.root.join("01-a/u");
        let mut unit = store::load_unit(&dir).unwrap();
        unit.history.push(cm::state::Move {
            at: "2026-11-22T15:00Z".into(),
            target: target.to_owned(),
            from: Phase::PrOpen,
            to: Phase::Merged,
            evidence: Evidence::default(),
        });
        commands::write_unit(&dir, &unit).unwrap();
        sync(&host, &FakeForge::default(), &c.root).unwrap();
        fs::read_to_string(c.root.join("CARD.md"))
            .unwrap()
            .lines()
            .find(|line| line.starts_with("Deployed in 24 h: "))
            .unwrap()
            .to_owned()
    };
    assert_eq!(moved("01-a/u/pin#a"), "Deployed in 24 h: 0 (last: —)");
    assert_eq!(
        moved("01-a/u/pin"),
        "Deployed in 24 h: 1 (last: 2026-11-22T15:00Z)"
    );
}

fn review_action(host: &Fake, c: &Campaign, target: &str) -> serde_json::Value {
    let scope = parse_target(target, true).unwrap();
    let out = plan::next_with(&c.root, Some(&scope), None, host.now(), None).unwrap();
    out.fields["actionable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "review-owed")
        .expect("review owed")
        .clone()
}

#[test]
fn release_0_102_0_review_requires_its_authoritative_pr_and_observed_range() {
    use serde_json::json;

    let host = at("2026-11-28T17:50Z");
    let c = campaign(&host);
    let target = "00-release/dekopon/0.102.0";
    let repo = "dekopon-agents/dekopon";
    let pr = "https://github.com/dekopon-agents/dekopon/pull/5102";
    let branch = "release/0.102.0";
    let head = "a".repeat(40);
    let base = "db60e028d1d906f77287168e435521f871871e0f";

    assert!(declare_release(&host, &c, target, repo, "v{version}").ok());
    kickoff(&c, target);
    open_pr(&host, &c, target, pr);
    assert_eq!(
        review_action(&host, &c, target)["qualification"],
        json!({"kind": "blocked", "reason": "observed-pr"})
    );

    let mut forge = FakeForge::default();
    let pull = Pull {
        head_ref: Some(branch.into()),
        head_repo: Some(repo.parse().unwrap()),
        base: Some(CommitSha::new(base)),
        ..open(&head)
    };
    forge.pulls.insert(pr.into(), pull.clone());
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    let action = review_action(&host, &c, target);
    assert_eq!(action["pr"], pr);
    assert_eq!(action["head"], head);
    assert_eq!(action["base"], base);
    assert_eq!(
        action["qualification"],
        json!({
            "kind": "release-prep",
            "repo": repo,
            "version": "0.102.0",
            "tag": "v0.102.0",
            "branch": branch
        })
    );

    forge.broken.insert(pr.into());
    assert!(rules(&sync(&host, &forge, &c.root).unwrap()).contains(&"sync-unknown"));
    assert_eq!(
        review_action(&host, &c, target)["qualification"],
        json!({"kind": "blocked", "reason": "observed-head-repo"})
    );
    forge.broken.remove(pr);

    for (changed, reason) in [
        (
            Pull {
                head_ref: Some("release/0.101.0".into()),
                ..pull.clone()
            },
            "release-branch",
        ),
        (
            Pull {
                head_repo: Some("fork-owner/dekopon".parse().unwrap()),
                ..pull.clone()
            },
            "release-head-repo",
        ),
        (
            Pull {
                head: Some(CommitSha::new("abcdef0")),
                ..pull.clone()
            },
            "observed-head",
        ),
        (
            Pull {
                base: Some(CommitSha::new("abcdef0")),
                ..pull.clone()
            },
            "observed-base",
        ),
        (
            Pull {
                head_ref: None,
                ..pull.clone()
            },
            "observed-release-branch",
        ),
        (
            Pull {
                base: Some(CommitSha::new(&head)),
                ..pull.clone()
            },
            "distinct-head-and-base",
        ),
    ] {
        forge.pulls.insert(pr.into(), changed);
        assert!(sync(&host, &forge, &c.root).unwrap().ok());
        assert_eq!(
            review_action(&host, &c, target)["qualification"],
            json!({"kind": "blocked", "reason": reason})
        );
    }

    forge.pulls.insert(pr.into(), pull);
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    let unit_dir = c.root.join("00-release/dekopon");
    let original = store::load_unit(&unit_dir).unwrap();
    for (url, as_part, reason) in [
        ("not a pull URL", false, "authoritative-pr"),
        (
            "https://github.com/wrong-owner/dekopon/pull/5102",
            false,
            "release-repo",
        ),
        (pr, true, "authoritative-release-pr"),
    ] {
        let mut unit = original.clone();
        let step = unit.steps.get_mut("0.102.0").unwrap();
        if as_part {
            step.parts.insert("chart".into(), step.track.clone());
        } else {
            step.track.evidence.pr = Some(url.into());
        }
        store::write_json(&store::state_path(&unit_dir), &unit).unwrap();
        assert_eq!(
            review_action(&host, &c, target)["qualification"],
            json!({"kind": "blocked", "reason": reason})
        );
    }
    store::write_json(&store::state_path(&unit_dir), &original).unwrap();
    assert_eq!(
        review_action(&host, &c, target)["qualification"],
        action["qualification"]
    );
}

#[test]
fn pr_1034_replay_compares_named_failures_and_refuses_stale_results() {
    use serde_json::json;

    let host = at("2026-11-28T17:50Z");
    let c = campaign(&host);
    let target = "13-rx/issuer-core/kid";
    let repo = "dekopon-agents/dekopon";
    let pr = "https://github.com/dekopon-agents/dekopon/pull/1034";
    let head = "ba650e951aeab04c3d42af792f1a6246f0cdad01";
    let base = "0be8b01455856031356880060556ef226a4e5f18";
    let mut forge = FakeForge::default();
    let pull = Pull {
        head_repo: Some(repo.parse().unwrap()),
        head_ref: Some("mnemosyne/issuer-core-kid".into()),
        base: Some(CommitSha::new(base)),
        ..open(head)
    };

    assert!(declare(&host, &c, target, Lane::Pi, &[]).ok());
    kickoff(&c, target);
    open_pr(&host, &c, target, pr);
    forge.pulls.insert(pr.into(), pull.clone());
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(
        review_action(&host, &c, target)["qualification"],
        json!({"kind": "ordinary"})
    );

    forge.pulls.get_mut(pr).unwrap().head_ref = Some("release/0.102.0".into());
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(
        review_action(&host, &c, target)["qualification"],
        json!({"kind": "ordinary"})
    );

    let dir = c.root.join(target).join("evidence");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rust-comparison-{head}.json"));
    let conditions = json!({
        "rustc_commit": "c".repeat(40),
        "cargo_commit": "d".repeat(40),
        "target": "aarch64-apple-darwin",
        "environment_sha256": "e".repeat(64),
    });
    let bash = json!({"harness": "dekopon-shell/lib", "name": "ifs::real_bash"});
    let flaky =
        json!({"harness": "dekopon-brokerd/lib", "name": "digests::channel_schedule_and_watch"});
    let run = |revision, argv: &[&str], failures: &[serde_json::Value]| {
        json!({
            "revision": revision,
            "conditions": conditions,
            "argv": argv,
            "exit": 101,
            "completed": true,
            "failed_tests": failures,
        })
    };
    let full = [
        "cargo",
        "test",
        "--workspace",
        "--all-features",
        "--locked",
        "--no-fail-fast",
    ];
    let narrower = [
        "cargo",
        "test",
        "-p",
        "dekopon-brokerd",
        "--locked",
        "digests::channel_schedule_and_watch",
    ];
    let mut evidence = json!({
        "schema": 1,
        "pr": pr,
        "primary": {
            "base": run(base, &full, std::slice::from_ref(&bash)),
            "head": run(head, &full, &[bash.clone(), flaky.clone()]),
        },
    });
    let compare = |evidence: &serde_json::Value| {
        store::write_json(&path, evidence).unwrap();
        let raw = fs::read(&path).unwrap();
        let action = review_action(&host, &c, target);
        assert_eq!(fs::read(&path).unwrap(), raw);
        action["rust_comparison"].clone()
    };
    let refused = compare(&evidence);
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["reason"], "head-only-failures");
    assert_eq!(refused["tests"], json!([flaky]));

    let pair = |argv: &[&str]| {
        json!({
            "base": run(base, argv, std::slice::from_ref(&flaky)),
            "head": run(head, argv, std::slice::from_ref(&flaky)),
        })
    };
    evidence["reruns"] = json!([pair(&narrower)]);
    assert_eq!(compare(&evidence)["reason"], "comparison-rerun-argv");

    let rerun = [full.as_slice(), &["digests::channel_schedule_and_watch"]].concat();
    evidence["reruns"] = json!([pair(&rerun)]);
    let accepted = compare(&evidence);
    assert_eq!(accepted["status"], "pre-existing");
    assert_eq!(accepted["tests"], json!([flaky, bash]));
    use sha2::{Digest, Sha256};
    assert_eq!(
        accepted["sha256"],
        format!("{:x}", Sha256::digest(fs::read(&path).unwrap()))
    );

    let mut changed = evidence.clone();
    changed["reruns"][0]["base"]["conditions"]["environment_sha256"] = json!("f".repeat(64));
    assert_eq!(compare(&changed)["reason"], "comparison-conditions");

    for side in ["base", "head"] {
        changed = evidence.clone();
        changed["primary"][side]["revision"] = json!("f".repeat(40));
        assert_eq!(compare(&changed)["reason"], "comparison-range", "{side}");
    }

    changed = evidence.clone();
    changed["pr"] = json!("https://github.com/dekopon-agents/dekopon/pull/5102");
    assert_eq!(compare(&changed)["reason"], "comparison-pr");

    assert_eq!(compare(&evidence)["status"], "pre-existing");
    forge.pulls.insert(
        pr.into(),
        Pull {
            base: Some(CommitSha::new("f".repeat(40))),
            ..pull.clone()
        },
    );
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    assert_eq!(
        review_action(&host, &c, target)["rust_comparison"]["reason"],
        "comparison-range"
    );
    let moved_head = "f".repeat(40);
    forge.pulls.insert(
        pr.into(),
        Pull {
            head: Some(CommitSha::new(&moved_head)),
            ..pull
        },
    );
    assert!(sync(&host, &forge, &c.root).unwrap().ok());
    let moved = review_action(&host, &c, target);
    assert_eq!(moved["head"], moved_head);
    assert_eq!(moved["base"], base);
    assert_eq!(
        moved["rust_comparison"]["reason"],
        "comparison-evidence-unavailable"
    );
}

#[test]
fn dispatch_recovery_lines_follow_the_attempt_and_the_kickoff_intent() {
    use cm::attempt::Act;
    use cm::tick::exec::registry;
    use serde_json::{Value, json};

    let host = Fake {
        now: Timestamp::now(),
    };
    let c = campaign(&host);
    let registry = registry();
    let cases = [
        ("01-a/u/no-attempt", Lane::Codex, None, "", None),
        (
            "01-a/u/codex-worker",
            Lane::Codex,
            Some("Lane: codex-cloud (gpt-6.2-sol xhigh)"),
            "",
            Some("undispatched"),
        ),
        (
            "01-a/u/legacy-worker-lane",
            Lane::Codex,
            Some("Lane: gpt-6 low"),
            "",
            Some("undispatched"),
        ),
        (
            "00-release/dekopon/0.103.0",
            Lane::Coordinator,
            Some(
                "- Flow is 0.102.0's. A Codex worker (gpt-6.2-sol xhigh) opens the prep PR from `prep-brief.md`.",
            ),
            "",
            Some("undispatched"),
        ),
        (
            "01-a/u/manual-coordinator",
            Lane::Coordinator,
            Some("Lane: coordinator\nRead the prior work by a Codex worker."),
            "",
            None,
        ),
        ("01-a/u/manual-owner", Lane::Owner, None, "", None),
        ("01-a/u/manual-mac", Lane::Mac, None, "", None),
        ("01-a/u/manual-study", Lane::Coordinator, None, "", None),
        (
            "01-a/u/begun",
            Lane::Codex,
            Some("Dispatch: thread"),
            "begin",
            Some("unreconciled"),
        ),
        (
            "01-a/u/thread-only",
            Lane::Codex,
            Some("Dispatch: thread"),
            "thread",
            Some("unreconciled"),
        ),
        (
            "01-a/u/turn-recorded",
            Lane::Codex,
            Some("Dispatch: thread"),
            "turn",
            None,
        ),
        (
            "01-a/u/completed",
            Lane::Codex,
            Some("Dispatch: thread"),
            "end",
            None,
        ),
        (
            "01-a/u/expired",
            Lane::Codex,
            Some("Dispatch: thread"),
            "expire",
            None,
        ),
        (
            "01-a/u/blocked",
            Lane::Codex,
            Some("Dispatch: thread"),
            "block",
            None,
        ),
        ("01-a/u/historical", Lane::Codex, None, "legacy", None),
        (
            "01-a/u/earlier",
            Lane::Codex,
            Some("Dispatch: thread"),
            "earlier",
            Some("undispatched"),
        ),
        (
            "01-a/u/driver",
            Lane::Codex,
            Some("Dispatch: thread"),
            "driver",
            Some("undispatched"),
        ),
    ];
    let mut expected = BTreeMap::new();
    for (target, lane, intent, progress, kind) in cases {
        let declared = if target.starts_with("00-release/") {
            commands::declare(
                &host,
                &c.root.join(target),
                &Declaration {
                    lane: Some(Lane::Coordinator),
                    ships: Ships {
                        github: Some("dekopon-agents/dekopon".parse().unwrap()),
                        tag: Some("v{version}".into()),
                    },
                    ..Declaration::default()
                },
            )
            .unwrap()
        } else {
            declare_work(
                &host,
                &c,
                target,
                if lane == Lane::Mac {
                    Lane::Coordinator
                } else {
                    lane
                },
                &[],
                if target.ends_with("manual-study") {
                    Work::Study
                } else {
                    Work::Code
                },
            )
        };
        assert!(declared.ok(), "{target}: {:?}", declared.violations);
        let coordinator = match progress {
            "earlier" => "session_earlier",
            "driver" => "session_driver",
            _ => "session_current",
        };
        let mut claim = launch_for(&host, &c, target, coordinator);
        let mut generation = 1;
        if progress == "earlier" {
            let claimed = cm::attempt::attempt(
                &host,
                &c.root,
                &parse_target(target, true).unwrap(),
                None,
                &Act::Claim {
                    coordinator: coordinator.into(),
                    expect: 1,
                },
            )
            .unwrap();
            assert!(claimed.ok());
            claim = claimed.fields["claim"].as_str().unwrap().to_owned();
            generation = 2;
        }
        if let Some(intent) = intent {
            c.kickoff(target, &format!("repo: dekopon-agents/dekopon\n{intent}\n"));
        }
        let mut request = None;
        if matches!(progress, "begin" | "thread" | "turn") {
            let mut begin = vec!["attempt", target, "--claim", &claim, "begin", "thread"];
            if progress != "begin" {
                begin.push("--job");
            }
            let (code, begun) = current_json(&c, &begin);
            assert_eq!(code, Some(0), "{begun}");
            let id = begun["dispatch_request"].as_str().unwrap();
            request = Some(id.to_owned());
            if progress != "begin" {
                let mut record = vec![
                    "attempt",
                    target,
                    "--claim",
                    &claim,
                    "record",
                    "thread",
                    "thread-1",
                    "--request",
                    id,
                ];
                if progress == "turn" {
                    record.extend(["--turn", "turn-1"]);
                }
                let (code, receipt) = current_json(&c, &record);
                assert_eq!(code, Some(0), "{receipt}");
            }
        }
        if progress == "end" {
            attempt_action(
                &host,
                &c,
                target,
                Some(&claim),
                Act::End {
                    outcome: cm::state::AttemptOutcome::Complete,
                    file: None,
                    at: None,
                },
            );
        }
        if matches!(progress, "expire" | "block" | "legacy")
            || lane == Lane::Mac
            || target.ends_with("no-attempt")
        {
            let (unit, step) = target.rsplit_once('/').unwrap();
            let path = store::state_path(&c.root.join(unit));
            let mut state: Value = store::read_json(&path).unwrap();
            let step = &mut state["steps"][step];
            match progress {
                "legacy" => {
                    step["attempt"]["actions"] = json!([{
                        "kind": "thread", "began": cm::host::stamp(host.now()), "generation": 1,
                    }])
                }
                "expire" => step["attempt"]["deadline"] = json!("2000-01-01T00:00:00Z"),
                "block" => {
                    step["state"] = json!("blocked:owner");
                    step["blocked_from"] = json!("launched");
                }
                _ if lane == Lane::Mac => {
                    step["lane"] = json!("mac");
                    step["attempt"]["lane"] = json!("mac");
                }
                _ => {
                    step.as_object_mut().unwrap().remove("attempt");
                }
            }
            store::write_json(&path, &state).unwrap();
        }
        if let Some(kind) = kind {
            let besides = if progress == "thread" {
                "turn"
            } else {
                "thread"
            };
            let fence = format!("--generation {generation} --claim {claim}");
            let (command, detail) = if let Some(request) = &request {
                (
                    format!("cm attempt {target} reconcile {besides} {request} {fence}"),
                    format!("generation {generation} has no {besides} receipt for {request}"),
                )
            } else {
                let job = if matches!(
                    target,
                    "01-a/u/codex-worker"
                        | "01-a/u/legacy-worker-lane"
                        | "00-release/dekopon/0.103.0"
                ) {
                    " --job"
                } else {
                    ""
                };
                (
                    format!("cm attempt {target} begin thread{job} {fence}"),
                    format!("generation {generation} owes thread dispatch"),
                )
            };
            expected.insert(target, (kind, generation, request, command, detail, lane));
        }
    }
    let (code, registered) = current_json(
        &c,
        &[
            "lane",
            "driver",
            "add",
            "tooling",
            "--session",
            "session_driver",
            "--unit",
            "01-a/u/driver",
        ],
    );
    assert_eq!(code, Some(0), "{registered}");
    let (_, next) = current_json(&c, &["next", "--act"]);
    let actions = next["actionable"].as_array().unwrap();
    let recovery: BTreeMap<_, _> = actions
        .iter()
        .filter(|action| {
            matches!(
                action["kind"].as_str(),
                Some("undispatched" | "unreconciled")
            )
        })
        .map(|action| (action["target"].as_str().unwrap(), action))
        .collect();
    assert_eq!(recovery.len(), expected.len(), "{next}");
    let output = coordinator_cm(&c, &["next", "--act"]).output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    for (target, (kind, generation, request, command, detail, lane)) in expected {
        let action = recovery[target];
        assert_eq!(action["kind"], kind, "{target}");
        assert_eq!(action["generation"], generation, "{target}");
        assert_eq!(action["request"], json!(request), "{target}");
        assert_eq!(action["command"], command, "{target}");
        if matches!(
            target,
            "00-release/dekopon/0.103.0" | "01-a/u/legacy-worker-lane"
        ) {
            let args: Vec<_> = command.split_ascii_whitespace().skip(1).collect();
            let (code, begun) = current_json(&c, &args);
            assert_eq!(code, Some(0), "{target}: {begun}");
            assert!(begun["dispatch_request"].is_string(), "{begun}");
        }
        let prefix = format!("{kind} {target}: {detail}");
        let line = text
            .lines()
            .filter(|line| line.starts_with(&prefix))
            .collect::<Vec<_>>();
        assert_eq!(line.len(), 1, "{text}");
        assert!(line[0].ends_with(&format!("— `{command}`")), "{line:?}");
        assert_eq!(
            registry.lookup(kind, Some(lane.name())).map(|(key, _)| key),
            (kind == "unreconciled").then_some("unreconciled"),
        );
    }
    assert_eq!(earlier_coordinators(&c).1, ["01-a/u/earlier"]);
}

#[test]
fn dispatch_intent_distinguishes_legacy_threads_standalone_turns_and_worker_jobs() {
    use serde_json::{Value, json};

    const STEP: &str = "17-cm-errors/wake-rejection/build";
    const WORKER: &str = "Lane: codex-cloud (gpt-6.2-sol xhigh)\n";
    const STANDALONE: &str = "Dispatch: thread\n";
    let host = Fake {
        now: Timestamp::now(),
    };
    let cases = [
        ("legacy worker", WORKER, true, false, false, None),
        ("legacy standalone", STANDALONE, true, false, false, None),
        ("unmarked thread", "Go.\n", false, false, false, None),
        (
            "standalone",
            STANDALONE,
            false,
            false,
            false,
            Some("undispatched"),
        ),
        (
            "worker declaration",
            WORKER,
            false,
            false,
            true,
            Some("unreconciled"),
        ),
        ("worker command", WORKER, false, true, true, None),
        (
            "explicit job",
            STANDALONE,
            false,
            false,
            true,
            Some("unreconciled"),
        ),
    ];

    for (case, kickoff, legacy, printed, compound, expected) in cases {
        let c = campaign(&host);
        assert!(declare(&host, &c, STEP, Lane::Codex, &[]).ok());
        let claim = launch_for(&host, &c, STEP, "session_current");
        c.kickoff(STEP, kickoff);
        let next = || {
            let (_, next) = current_json(&c, &["next", STEP, "--act"]);
            next["actionable"]
                .as_array()
                .unwrap()
                .iter()
                .find(|action| {
                    matches!(
                        action["kind"].as_str(),
                        Some("undispatched" | "unreconciled")
                    )
                })
                .cloned()
        };
        if legacy {
            let path = store::state_path(&c.root.join("17-cm-errors/wake-rejection"));
            let mut state: Value = store::read_json(&path).unwrap();
            state["steps"]["build"]["attempt"]["actions"] = json!([{
                "kind": "thread", "began": cm::host::stamp(host.now()), "generation": 1, "id": "t-legacy",
            }]);
            store::write_json(&path, &state).unwrap();
            assert_eq!(next(), None, "{case}");
            continue;
        }

        let (code, begun) = if printed {
            let line = next().unwrap();
            let command = line["command"].as_str().unwrap();
            assert_eq!(
                command,
                format!("cm attempt {STEP} begin thread --job --generation 1 --claim {claim}")
            );
            current_json(
                &c,
                &command.split_ascii_whitespace().skip(1).collect::<Vec<_>>(),
            )
        } else {
            let mut begin = vec!["attempt", STEP, "begin", "thread", "--claim", &claim];
            if case == "explicit job" {
                begin.push("--job");
            }
            current_json(&c, &begin)
        };
        assert_eq!(code, Some(0), "{case}: {begun}");
        let thread = &begun["attempt"]["actions"][0];
        assert_eq!(thread["job"].as_bool().unwrap_or(false), compound, "{case}");
        let id = begun["dispatch_request"].as_str().unwrap();
        let record = [
            "attempt",
            STEP,
            "record",
            "thread",
            "t-1",
            "--request",
            id,
            "--claim",
            &claim,
        ];
        let record_with_turn = [&record[..], &["--turn", "u-1"]].concat();
        if !compound {
            let (code, invalid) = current_json(&c, &record_with_turn);
            assert_eq!(code, Some(1), "{case}: {invalid}");
        }
        let receipt: &[&str] = if printed { &record_with_turn } else { &record };
        let (code, recorded) = current_json(&c, receipt);
        assert_eq!(code, Some(0), "{case}: {recorded}");
        let line = next();
        assert_eq!(
            line.as_ref().and_then(|line| line["kind"].as_str()),
            expected,
            "{case}: {line:?}"
        );
        let turn = [
            "attempt",
            STEP,
            "begin",
            "turn",
            "--generation",
            "1",
            "--claim",
            &claim,
        ];

        if printed {
            assert_eq!(recorded["attempt"]["actions"][1]["id"], "u-1");
        } else if compound {
            let line = line.unwrap();
            assert_eq!(line["request"], id);
            assert_eq!(line["dispatch_kind"], "turn");
            assert_eq!(recorded["attempt"]["actions"].as_array().unwrap().len(), 2);
            assert_eq!(current_json(&c, &turn).0, Some(1));
            let (code, recorded) = current_json(&c, &record_with_turn);
            assert_eq!(code, Some(0), "{case}: {recorded}");
            assert_eq!(recorded["attempt"]["actions"][1]["id"], "u-1");
            assert_eq!(next(), None, "{case}");
        } else {
            assert_eq!(recorded["attempt"]["actions"].as_array().unwrap().len(), 1);
            if let Some(line) = line {
                assert_eq!(
                    line["command"],
                    format!("cm attempt {STEP} begin turn --generation 1 --claim {claim}")
                );
                let (code, begun) = current_json(&c, &turn);
                assert_eq!(code, Some(0), "{case}: {begun}");
                assert_ne!(begun["dispatch_request"].as_str().unwrap(), id);
            }
        }
    }
}

#[cfg(unix)]
struct WorkerPrFixture {
    campaign: Campaign,
    gh: support::FakeGh,
    claim: String,
    receipt: serde_json::Value,
}

#[cfg(unix)]
impl WorkerPrFixture {
    const STEP: &str = "01-a/u/worker";
    const PR: &str = "https://github.com/o/r/pull/7";
    const BRANCH: &str = "feature/worker";

    fn new() -> Self {
        Self::launch_at(Timestamp::now())
    }

    fn launch_at(now: Timestamp) -> Self {
        let host = Fake { now };
        let campaign = campaign(&host);
        let head = git(
            &campaign.root,
            &["commit", "--allow-empty", "-m", "worker head"],
        );
        assert!(head.contains("worker head"));
        let head = git(&campaign.root, &["rev-parse", "HEAD"]);
        let (claim, receipt) = Self::launch_worker(&host, &campaign, Self::STEP, Self::PR, &head);
        let gh = support::FakeGh::new(
            r#"printf '%s\n' "$*" >>"$FAKE_GH/calls"
case "$*" in
    "api repos/o/r/pulls/"*)
        if [ -f "$FAKE_GH/unavailable" ]; then
            exec sleep 40
        fi ;;
esac
case "$*" in
    "api repos/o/r/pulls/7"|"api repos/o/r/pulls/8"|"api repos/o/r/pulls/7 --include")
        cat "$FAKE_GH/pull.json" ;;
    "api --method GET repos/o/r/pulls -f state=open -f head=o:feature/worker -f per_page=2")
        printf '[{"html_url":"https://github.com/o/r/pull/7"}]\n' ;;
    *) exit 1 ;;
esac"#,
        );
        let fixture = Self {
            campaign,
            gh,
            claim,
            receipt,
        };
        fixture.write_pull(&fixture.pull());
        fixture
    }

    fn launch_worker(
        host: &Fake,
        campaign: &Campaign,
        step: &str,
        pr: &str,
        head: &str,
    ) -> (String, serde_json::Value) {
        let target = parse_target(step, true).unwrap();
        assert!(declare_work(host, campaign, step, Lane::Codex, &[], Work::Code).ok());
        campaign.kickoff(
            step,
            &format!(
                "repo: o/r\n\n# Build\n\n- Lane: codex-cloud (gpt-6.2-sol xhigh). You may push one branch `{}` to o/r.\n",
                Self::BRANCH
            ),
        );
        let launched = commands::launch_remote(
            host,
            &campaign.root,
            &target,
            Some(&campaign.root),
            &commands::Remote {
                coordinator: Some("session_current".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(launched.ok(), "{:?}", launched.violations);
        let claim = launched.fields["attempt"]["claim"]
            .as_str()
            .unwrap()
            .to_owned();
        let (code, begun) = current_json(
            campaign,
            &[
                "attempt", step, "--claim", &claim, "begin", "thread", "--job",
            ],
        );
        assert_eq!(code, Some(0), "{begun}");
        let request = begun["dispatch_request"].as_str().unwrap();
        let (code, recorded) = current_json(
            campaign,
            &[
                "attempt",
                step,
                "--claim",
                &claim,
                "record",
                "thread",
                "thread-1",
                "--request",
                request,
                "--turn",
                "turn-1",
            ],
        );
        assert_eq!(code, Some(0), "{recorded}");
        let receipt = serde_json::json!({
            "step": step, "attempt": format!("{step}#1"), "generation": 1,
            "request": request, "thread": "thread-1", "turn": "turn-1",
            "pr": pr, "head": head, "head_ref": Self::BRANCH,
        });
        (claim, receipt)
    }

    fn followup_turn(&self, admit: bool) -> String {
        let (code, begun) = self.json(&[
            "attempt",
            Self::STEP,
            "--claim",
            &self.claim,
            "begin",
            "turn",
        ]);
        assert_eq!(code, Some(0), "{begun}");
        let request = begun["dispatch_request"].as_str().unwrap();
        if admit {
            let (code, recorded) = self.json(&[
                "attempt",
                Self::STEP,
                "--claim",
                &self.claim,
                "record",
                "turn",
                "turn-2",
                "--request",
                request,
            ]);
            assert_eq!(code, Some(0), "{recorded}");
        }
        request.to_owned()
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.gh.fixture().join("calls")).unwrap_or_default()
    }

    fn pull(&self) -> serde_json::Value {
        serde_json::json!({
            "state": "open", "merged": false, "draft": false, "html_url": Self::PR,
            "head": {
                "sha": self.receipt["head"], "ref": Self::BRANCH, "repo": {"full_name": "o/r"},
            },
            "base": {"sha": "c".repeat(40), "repo": {"full_name": "o/r"}},
        })
    }

    fn write_pull(&self, pull: &serde_json::Value) {
        store::write_json(&self.gh.fixture().join("pull.json"), pull).unwrap();
    }

    fn cm(&self, args: &[&str], json: bool) -> std::process::Output {
        let mut command = coordinator_cm(&self.campaign, args);
        if json {
            command.arg("--json");
        }
        command.env("PATH", self.gh.path()).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> (Option<i32>, serde_json::Value) {
        let output = self.cm(args, true);
        let report = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {output:?}"));
        (output.status.code(), report)
    }

    fn deliver(&self, receipt: &serde_json::Value) -> (Option<i32>, serde_json::Value) {
        self.deliver_with(receipt, &self.claim)
    }

    fn deliver_with(
        &self,
        receipt: &serde_json::Value,
        claim: &str,
    ) -> (Option<i32>, serde_json::Value) {
        self.json(&[
            "attempt",
            receipt["step"].as_str().unwrap(),
            "--claim",
            claim,
            "record",
            "worker-pr",
            &receipt.to_string(),
        ])
    }

    fn actions(&self) -> Vec<serde_json::Value> {
        let (code, next) = self.json(&["next", Self::STEP, "--act"]);
        assert!(matches!(code, Some(0 | 1)), "{next}");
        next["actionable"].as_array().unwrap().clone()
    }

    fn receipt_paths(&self) -> Vec<std::path::PathBuf> {
        let dir = Path::new(Self::STEP).join("evidence/worker-pr");
        self.campaign
            .files()
            .into_keys()
            .filter(|path| path.starts_with(&dir))
            .collect()
    }

    fn attach_command(&self) -> String {
        format!(
            "cm advance {} pr-open --pr {} --sha {} --repo {}",
            Self::STEP,
            Self::PR,
            self.receipt["head"].as_str().unwrap(),
            self.campaign.root.display(),
        )
    }

    fn attach(&self) {
        let (code, report) = self.json(&[
            "advance",
            Self::STEP,
            "pr-open",
            "--pr",
            Self::PR,
            "--sha",
            self.receipt["head"].as_str().unwrap(),
            "--repo",
            self.campaign.root.to_str().unwrap(),
        ]);
        assert_eq!(code, Some(0), "{report}");
        assert_eq!(state(&self.campaign, Self::STEP), Phase::PrOpen);
    }
}

#[cfg(unix)]
#[test]
fn worker_pr_receipts_are_fenced_and_produce_one_coordinator_action() {
    use WorkerPrFixture as F;
    use serde_json::{Value, json};

    let cases = [
        ("valid", "attach-pr", None),
        ("duplicate", "attach-pr", None),
        (
            "wrong receipt repo",
            "worker-pr-ambiguous",
            Some("worker-pr-receipt"),
        ),
        (
            "wrong forge repo",
            "worker-pr-ambiguous",
            Some("worker-pr-receipt"),
        ),
        ("wrong PR", "worker-pr-ambiguous", Some("worker-pr-receipt")),
        ("draft", "worker-pr-ambiguous", Some("worker-pr-receipt")),
        ("closed", "worker-pr-ambiguous", Some("worker-pr-receipt")),
        (
            "wrong branch",
            "worker-pr-ambiguous",
            Some("worker-pr-receipt"),
        ),
        (
            "fork head",
            "worker-pr-ambiguous",
            Some("worker-pr-receipt"),
        ),
        (
            "unverifiable",
            "worker-pr-ambiguous",
            Some("worker-pr-receipt"),
        ),
        ("head moved", "worker-pr-ambiguous", None),
        (
            "stale on arrival",
            "worker-pr-ambiguous",
            Some("worker-pr-receipt"),
        ),
        ("wrong generation", "", Some("attempt-fenced")),
        ("unknown attempt", "", Some("worker-pr-receipt")),
        ("wrong request", "", Some("worker-pr-receipt")),
        ("wrong turn", "", Some("worker-pr-receipt")),
        ("no dispatch intent", "", Some("worker-pr-receipt")),
        ("coordinator restart", "attach-pr", None),
        ("already attached", "", None),
    ];
    for (name, kind, refusal) in cases {
        let mut f = F::new();
        let mut receipt = f.receipt.clone();
        let mut pull = f.pull();
        match name {
            "wrong receipt repo" => receipt["pr"] = json!("https://github.com/other/r/pull/7"),
            "wrong forge repo" => pull["base"]["repo"]["full_name"] = json!("other/r"),
            "wrong PR" => receipt["pr"] = json!("https://github.com/o/r/pull/8"),
            "draft" => pull["draft"] = json!(true),
            "closed" => pull["state"] = json!("closed"),
            "wrong branch" => {
                receipt["head_ref"] = json!("another/branch");
                pull["head"]["ref"] = receipt["head_ref"].clone();
            }
            "fork head" => pull["head"]["repo"]["full_name"] = json!("fork/r"),
            "unverifiable" => pull["draft"] = Value::Null,
            "stale on arrival" => pull["head"]["sha"] = json!("b".repeat(40)),
            "wrong generation" => receipt["generation"] = json!(2),
            "unknown attempt" => receipt["attempt"] = json!("01-a/u/worker#99"),
            "wrong request" => receipt["request"] = json!("unknown-dispatch"),
            "wrong turn" => receipt["turn"] = json!("previous-turn"),
            "no dispatch intent" => f
                .campaign
                .kickoff(F::STEP, "repo: o/r\n\nBranch: feature/worker\n"),
            "already attached" => f.attach(),
            _ => {}
        }
        f.write_pull(&pull);

        let (code, report) = f.deliver(&receipt);
        if let Some(rule) = refusal {
            assert_eq!(code, Some(1), "{name}: {report}");
            assert_eq!(report["violations"][0]["rule"], rule, "{name}: {report}");
            let command = if rule == "attempt-fenced" {
                "claim --expect 1"
            } else {
                "next --act"
            };
            let next = &report["violations"][0]["next"];
            assert!(next.to_string().contains(command), "{name}: {next}");
        } else {
            assert_eq!(code, Some(0), "{name}: {report}");
        }
        if name == "head moved" {
            pull["head"]["sha"] = json!("b".repeat(40));
            f.write_pull(&pull);
        }
        let paths = f.receipt_paths();
        assert_eq!(paths.len(), usize::from(!kind.is_empty()), "{name}");
        if name == "coordinator restart" {
            let (code, claimed) = f.json(&["attempt", F::STEP, "claim", "--expect", "1"]);
            assert_eq!(code, Some(0), "{claimed}");
            f.claim = claimed["claim"].as_str().unwrap().to_owned();
            let (code, stale) = f.deliver(&receipt);
            assert_eq!(code, Some(1), "{stale}");
            assert_eq!(stale["violations"][0]["rule"], "attempt-fenced");
            receipt["generation"] = json!(2);
            let before = f.campaign.files();
            let (code, replay) = f.deliver(&receipt);
            assert_eq!(code, Some(0), "{replay}");
            assert_eq!(f.campaign.files(), before);
        }
        if name == "duplicate" || name == "already attached" {
            let before = f.campaign.files();
            let reads = fs::read_to_string(f.gh.fixture().join("calls")).unwrap();
            let (code, report) = f.deliver(&receipt);
            assert_eq!(code, Some(0), "{name}: {report}");
            assert_eq!(f.campaign.files(), before, "{name}");
            if name == "duplicate" {
                assert_eq!(
                    fs::read_to_string(f.gh.fixture().join("calls")).unwrap(),
                    reads
                );
            }
        }
        let actions = f.actions();
        if kind.is_empty() {
            assert!(
                actions.iter().all(|action| !matches!(
                    action["kind"].as_str(),
                    Some("attach-pr" | "worker-pr-ambiguous")
                )),
                "{name}: {actions:?}"
            );
        } else {
            assert_eq!(actions.len(), 1, "{name}: {actions:?}");
            let action = &actions[0];
            assert_eq!(action["kind"], kind, "{name}: {action}");
            assert_eq!(action["target"], F::STEP);
            assert_eq!(action["evidence"], paths[0].to_str().unwrap());
            if kind == "attach-pr" {
                assert_eq!(action["command"], f.attach_command());
            } else {
                let output = f.cm(&["next", F::STEP, "--act"], false);
                let stdout = String::from_utf8(output.stdout).unwrap();
                assert_eq!(stdout.lines().count(), 1, "{name}: {stdout}");
                assert!(stdout.starts_with(&format!("{kind} {}: coordinator:", F::STEP)));
                assert!(stdout.contains(paths[0].to_str().unwrap()), "{stdout}");
            }
        }
        assert_eq!(
            state(&f.campaign, F::STEP),
            if name == "already attached" {
                Phase::PrOpen
            } else {
                Phase::Launched
            },
            "{name}",
        );
    }
}

#[cfg(unix)]
#[test]
fn worker_pr_attachment_survives_restarts_and_replay() {
    use WorkerPrFixture as F;
    use cm::attempt::Act;

    let f = F::new();
    let host = Fake {
        now: Timestamp::now(),
    };
    for act in [
        Act::Begin {
            kind: "branch".to_owned(),
        },
        Act::Record {
            kind: "branch".to_owned(),
            id: F::BRANCH.to_owned(),
        },
        Act::End {
            outcome: cm::state::AttemptOutcome::Complete,
            file: None,
            at: None,
        },
    ] {
        attempt_action(&host, &f.campaign, F::STEP, Some(&f.claim), act);
    }
    let (code, delivered) = f.deliver(&f.receipt);
    assert_eq!(code, Some(0), "{delivered}");
    let (code, synced) = f.json(&["sync"]);
    assert_eq!(code, Some(0), "{synced}");
    assert_eq!(state(&f.campaign, F::STEP), Phase::Launched);
    let output = f.cm(&["next", F::STEP, "--act"], false);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(stdout.starts_with(&format!("attach-pr {}: ", F::STEP)));
    assert!(stdout.contains(&f.attach_command()), "{stdout}");
    f.attach();
    let actions = f.actions();
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert_eq!(actions[0]["kind"], "review-owed", "{actions:?}");
    assert_eq!(actions[0]["head"], f.receipt["head"]);
    let before = f.campaign.files();
    let (code, report) = f.deliver(&f.receipt);
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(f.campaign.files(), before);
    assert_eq!(f.actions(), actions);
    assert_eq!(f.receipt_paths().len(), 1);

    let next_head = "b".repeat(40);
    let mut pull = f.pull();
    pull["head"]["sha"] = serde_json::json!(next_head);
    f.write_pull(&pull);
    let (code, synced) = f.json(&["sync"]);
    assert_eq!(code, Some(0), "{synced}");
    let actions = f.actions();
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert_eq!(actions[0]["kind"], "review-owed");
    assert_eq!(actions[0]["head"], next_head);
    let before = f.campaign.files();
    let (code, replay) = f.deliver(&f.receipt);
    assert_eq!(code, Some(0), "{replay}");
    assert_eq!(f.campaign.files(), before);
    let mut late = f.receipt.clone();
    late["head"] = serde_json::json!("d".repeat(40));
    let (code, refused) = f.deliver(&late);
    assert_eq!(code, Some(1), "{refused}");
    assert_eq!(refused["violations"][0]["rule"], "worker-pr-receipt");
    assert_eq!(f.campaign.files(), before);
}

#[cfg(unix)]
#[test]
fn worker_pr_identity_keeps_one_receipt_per_admitted_request_and_pr_head() {
    use WorkerPrFixture as F;
    use serde_json::json;

    for (case, newer_turn, adds_receipt, expects_attach) in [
        ("exact duplicate", false, false, true),
        ("same request after claim takeover", false, false, true),
        ("new turn, same head", true, true, true),
        ("corrected branch", false, true, true),
        ("new turn, new head", true, true, true),
        ("earlier admitted turn replay", true, false, false),
    ] {
        let mut f = F::new();
        let mut first = f.receipt.clone();
        if case == "corrected branch" {
            first["head_ref"] = json!("feature/typo");
        }
        let (code, initial) = f.deliver(&first);
        assert_eq!(
            code,
            Some(i32::from(case == "corrected branch")),
            "{case}: {initial}"
        );
        let stored = f.receipt_paths();
        assert_eq!(stored.len(), 1, "{case}");
        let mut next = f.receipt.clone();
        if case == "same request after claim takeover" {
            let (code, claimed) = f.json(&["attempt", F::STEP, "claim", "--expect", "1"]);
            assert_eq!(code, Some(0), "{claimed}");
            f.claim = claimed["claim"].as_str().unwrap().to_owned();
            next["generation"] = json!(2);
        }
        if newer_turn {
            let request = f.followup_turn(true);
            if case != "earlier admitted turn replay" {
                next["request"] = json!(request);
                next["turn"] = json!("turn-2");
            }
        }
        if case == "new turn, new head" {
            next["head"] = json!("b".repeat(40));
            let mut pull = f.pull();
            pull["head"]["sha"] = next["head"].clone();
            f.write_pull(&pull);
        }

        let before = f.campaign.files();
        let calls = f.calls();
        let (code, report) = f.deliver(&next);
        assert_eq!(code, Some(0), "{case}: {report}");
        let evidence = if adds_receipt {
            let evidence = report["evidence"].as_str().unwrap();
            assert_eq!(f.receipt_paths().len(), 2, "{case}");
            assert_ne!(Path::new(evidence), stored[0], "{case}");
            assert_eq!(f.campaign.files()[&stored[0]], before[&stored[0]], "{case}");
            evidence
        } else {
            assert_eq!(f.campaign.files(), before, "{case}");
            assert_eq!(f.calls(), calls, "{case}");
            stored[0].to_str().unwrap()
        };
        let actions = f.actions();
        assert_eq!(
            actions.len(),
            usize::from(expects_attach),
            "{case}: {actions:?}"
        );
        if expects_attach {
            assert_eq!(actions[0]["kind"], "attach-pr", "{case}: {actions:?}");
            assert_eq!(actions[0]["head"], next["head"], "{case}");
            assert_eq!(actions[0]["evidence"], evidence, "{case}");
        }
    }
}

#[cfg(unix)]
#[test]
fn worker_pr_verification_and_precedence_follow_the_live_attempt() {
    use WorkerPrFixture as F;
    use cm::attempt::Act;
    use serde_json::{Value, json};

    let cases = [
        ("draft", "attached", "", Phase::PrOpen),
        ("unavailable", "attached", "", Phase::PrOpen),
        ("closed", "attached", "", Phase::PrOpen),
        ("moved", "attached", "", Phase::PrOpen),
        ("ready", "current", "attach-pr", Phase::Launched),
        ("draft", "current", "worker-pr-ambiguous", Phase::Launched),
        ("ready", "absent", "stalled-attempt", Phase::PrOpen),
        (
            "draft",
            "truncated receipt",
            "worker-pr-ambiguous",
            Phase::Launched,
        ),
        (
            "draft",
            "unknown receipt field",
            "worker-pr-ambiguous",
            Phase::Launched,
        ),
        ("draft", "restarted", "undispatched", Phase::Launched),
        (
            "draft",
            "restarted with branch",
            "undispatched",
            Phase::PrOpen,
        ),
        ("ready", "newer pending", "unreconciled", Phase::PrOpen),
        ("ready", "newer admitted", "", Phase::PrOpen),
        (
            "ready",
            "newer admitted, stalled",
            "stalled-attempt",
            Phase::PrOpen,
        ),
    ];
    for (pr, attempt, expected, synced_phase) in cases {
        let stalled = matches!(
            attempt,
            "current"
                | "absent"
                | "truncated receipt"
                | "unknown receipt field"
                | "newer admitted, stalled"
        );
        let now = Timestamp::now();
        let launched_at = if stalled {
            now - jiff::SignedDuration::from_hours(3)
        } else {
            now
        };
        let f = F::launch_at(launched_at);
        let branch = || {
            let host = Fake {
                now: Timestamp::now(),
            };
            for act in [
                Act::Begin {
                    kind: "branch".to_owned(),
                },
                Act::Record {
                    kind: "branch".to_owned(),
                    id: F::BRANCH.to_owned(),
                },
            ] {
                attempt_action(&host, &f.campaign, F::STEP, Some(&f.claim), act);
            }
        };
        let mut pull = f.pull();
        match pr {
            "draft" => pull["draft"] = json!(true),
            "unavailable" => pull["draft"] = Value::Null,
            "closed" => pull["state"] = json!("closed"),
            _ => {}
        }
        f.write_pull(&pull);
        if attempt == "attached" {
            f.attach();
            let mut late = f.receipt.clone();
            late["head"] = json!("d".repeat(40));
            let before = f.campaign.files();
            let (code, refused) = f.deliver(&late);
            assert_eq!(code, Some(1), "{pr}: {refused}");
            let violation = &refused["violations"][0];
            assert_eq!(violation["rule"], "worker-pr-receipt", "{refused}");
            assert!(
                violation["message"]
                    .as_str()
                    .unwrap()
                    .contains("evidence/worker-pr/"),
                "{refused}"
            );
            assert!(
                violation["next"][0]["command"]
                    .as_str()
                    .unwrap()
                    .ends_with(" sync"),
                "{refused}"
            );
            assert_eq!(f.campaign.files(), before, "{pr}");
            assert_eq!(f.actions()[0]["kind"], "review-owed");
            continue;
        }

        if attempt != "absent" {
            let (code, delivered) = f.deliver(&f.receipt);
            assert_eq!(code, Some(i32::from(pr == "draft")), "{delivered}");
            let paths = f.receipt_paths();
            assert_eq!(paths.len(), 1);
            let path = f.campaign.root.join(&paths[0]);
            match attempt {
                "truncated receipt" => fs::write(&path, b"{").unwrap(),
                "unknown receipt field" => {
                    let mut malformed = f.receipt.clone();
                    malformed["future_field"] = json!(true);
                    store::write_json(&path, &malformed).unwrap();
                }
                _ => {}
            }
        }
        match attempt {
            "restarted" | "restarted with branch" => {
                let (code, ended) =
                    f.json(&["attempt", F::STEP, "--claim", &f.claim, "end", "unknown"]);
                assert_eq!(code, Some(0), "{ended}");
                let (code, restarted) = f.json(&[
                    "attempt",
                    F::STEP,
                    "--claim",
                    &f.claim,
                    "restart",
                    "--lane",
                    "codex",
                ]);
                assert_eq!(code, Some(0), "{restarted}");
                if attempt == "restarted with branch" {
                    branch();
                    f.write_pull(&f.pull());
                }
            }
            "newer pending" | "newer admitted" | "newer admitted, stalled" => {
                branch();
                f.followup_turn(attempt != "newer pending");
            }
            "current" | "absent" | "truncated receipt" | "unknown receipt field" => branch(),
            _ => unreachable!(),
        }
        let actions = f.actions();
        let kinds: Vec<_> = actions
            .iter()
            .map(|action| action["kind"].as_str().unwrap())
            .collect();

        if attempt == "newer admitted, stalled" {
            let (code, claimed) = f.json(&[
                "attempt",
                F::STEP,
                "claim",
                "--expect",
                "1",
                "--coordinator",
                "session_other",
            ]);
            assert_eq!(code, Some(0), "{claimed}");
            let actions = f.actions();
            let kinds: Vec<_> = actions
                .iter()
                .map(|action| action["kind"].as_str().unwrap())
                .collect();
            assert_eq!(
                kinds,
                ["stalled-attempt", "earlier-coordinator"],
                "{actions:?}"
            );
        }
        let (code, synced) = f.json(&["sync"]);
        assert_eq!(code, Some(0), "{pr}/{attempt}: {synced}");
        assert_eq!(
            (kinds.as_slice(), state(&f.campaign, F::STEP)),
            (
                (!expected.is_empty()).then_some(expected).as_slice(),
                synced_phase
            ),
            "{pr}/{attempt}: {actions:?}",
        );
        if expected == "worker-pr-ambiguous" {
            let path = f.receipt_paths();
            let action = &actions[0];
            let rendered = cm::tick::act::ActLine::read(action.clone(), &f.campaign.root).text();
            assert!(
                rendered.starts_with(&format!(
                    "worker-pr-ambiguous {}: cm advance {} pr-open",
                    F::STEP,
                    F::STEP
                )),
                "{rendered}"
            );
            assert!(
                rendered.ends_with(&format!(" (coordinator: inspect {})", path[0].display())),
                "{rendered}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn worker_pr_reads_share_a_pr_cache_and_a_deadline_across_steps() {
    use WorkerPrFixture as F;
    use cm::tick::proc::{Cmd, Exit, Proc, SystemProc};
    use serde_json::{Value, json};
    use std::time::Duration;

    let f = F::new();
    for head in ['a', 'b', 'd', 'e'] {
        let mut receipt = f.receipt.clone();
        receipt["head"] = json!(head.to_string().repeat(40));
        f.deliver(&receipt);
    }
    assert_eq!(f.receipt_paths().len(), 4);
    let host = Fake {
        now: Timestamp::now(),
    };
    for number in 8..=10 {
        let step = format!("01-a/u/worker-{number}");
        let pr = format!("https://github.com/o/r/pull/{number}");
        let (claim, receipt) = F::launch_worker(
            &host,
            &f.campaign,
            &step,
            &pr,
            f.receipt["head"].as_str().unwrap(),
        );
        f.deliver_with(&receipt, &claim);
    }
    assert_eq!(
        f.campaign
            .files()
            .keys()
            .filter(|path| path
                .parent()
                .is_some_and(|dir| dir.ends_with("evidence/worker-pr")))
            .count(),
        7
    );
    fs::write(f.gh.fixture().join("calls"), "").unwrap();
    fs::write(f.gh.fixture().join("unavailable"), "").unwrap();

    let ran = SystemProc
        .run(
            &Cmd::new(env!("CARGO_BIN_EXE_cm"))
                .arg("-C")
                .arg(&f.campaign.root)
                .args(["--json", "next", "--act"])
                .env("PATH", f.gh.path())
                .env("CLAUDE_CODE_REMOTE_SESSION_ID", "cse_current")
                .env_remove("CM_CODEX_WEEKLY_PCT")
                .timeout(Duration::from_secs(26)),
        )
        .unwrap();
    assert_eq!(ran.exit, Exit::Code(1), "{ran:?}");
    let report: Value = serde_json::from_slice(&ran.stdout).unwrap();
    let actions = report["actionable"].as_array().unwrap();
    assert_eq!(actions.len(), 4, "{report}");
    for action in actions {
        assert_eq!(action["kind"], "worker-pr-ambiguous", "{report}");
    }
    assert_eq!(
        f.calls().lines().collect::<Vec<_>>(),
        [
            "api repos/o/r/pulls/7",
            "api repos/o/r/pulls/10",
            "api repos/o/r/pulls/8"
        ],
    );
}
