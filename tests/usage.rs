//! Standalone usage checks with only a local gauge and a temporary home.

#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::process::Command;

use common::{cm_command, text, tool};

const SETTINGS: &[&str] = &["--settings", "cm/settings.toml"];
const LIVE: &str = r#"push_through = [
    { account = "codex", until = "2099-01-01T00:00:00Z" },
    { account = "claude:example", until = "2099-01-01T00:00:00Z" },
]"#;

fn gauge(home: &std::path::Path, account: &str) -> Command {
    fs::create_dir(home.join(".claude-example")).unwrap();
    fs::create_dir(home.join("cm")).unwrap();
    fs::write(home.join("cm/settings.toml"), LIVE).unwrap();
    tool(
        home,
        "codexbar",
        r#"set -eu
first=no
if [ ! -s calls ]; then first=yes; fi
echo read >> calls
case "$ACCOUNT" in
    codex)
        test "$*" = 'usage --provider codex --json'
        test -z "${CLAUDE_CONFIG_DIR+x}" ;;
    claude:example)
        test "$*" = 'usage --provider claude --source cli --json'
        test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-example" ;;
    *) exit 2 ;;
esac
if [ "$first" = yes ] && [ "${FAIL_FIRST:-}" ]; then
    printf 'gauge\noffline\n' >&2
    exit 1
fi
printf '[{"usage":{"secondary":{"usedPercent":%s%s}}}]\n' "$USED" "${RESET:-}"
"#,
    );
    let mut cmd = cm_command();
    cmd.env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", home)
        .env("XDG_CONFIG_HOME", home)
        .env("CM_API", "invalid")
        .env("CM_USAGE_CEILING", "100")
        .env("CLAUDE_CONFIG_DIR", "inherited")
        .env("ACCOUNT", account)
        .args(["usage", account]);
    cmd
}

fn check(cmd: &mut Command, success: bool, reads: usize) -> String {
    let calls = cmd.get_current_dir().unwrap().join("calls");
    fs::write(&calls, "").unwrap();
    let out = cmd.output().unwrap();
    let (stdout, stderr) = text(&out);
    let line = format!("{stdout}{stderr}");
    assert_eq!(
        out.status.code(),
        Some(if success { 0 } else { 1 }),
        "{line}"
    );
    assert_eq!(line.lines().count(), 1, "{line}");
    assert_eq!(
        fs::read_to_string(calls).unwrap().lines().count(),
        reads,
        "{line}"
    );
    line
}

#[test]
fn weekly_limits_and_explicit_overrides_without_api_or_config() {
    for (account, below, limit) in [("codex", "94.99", "95"), ("claude:example", "89.99", "90")] {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = gauge(dir.path(), account);
        if account == "codex" {
            cmd.env("RESET", r#","resetsAt":"2099-01-01T00:00:00Z""#);
        }
        let allowed = check(cmd.env("USED", below), true, 1);
        assert!(
            allowed.contains(account) && allowed.contains("may start"),
            "{allowed}"
        );
        for used in [limit, "99"] {
            let held = check(cmd.env("USED", used), false, 1);
            assert!(
                held.contains(account)
                    && held.contains(&format!("{used}% weekly"))
                    && held.contains(&format!("ceiling {limit}%")),
                "{held}"
            );
        }
        let allowed = check(cmd.env("USED", limit).args(SETTINGS), true, 1);
        assert!(
            allowed.contains(account) && allowed.contains("push_through"),
            "{allowed}"
        );
    }
}

#[test]
fn one_retry_and_no_override_for_two_failed_reads() {
    for account in ["codex", "claude:example"] {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = gauge(dir.path(), account);
        cmd.env("FAIL_FIRST", "1").env("USED", "0");
        check(&mut cmd, true, 2);
        check(cmd.env("USED", "null"), false, 2);
        let error = check(cmd.args(SETTINGS), false, 2);
        for reason in [
            account,
            "gauge unread",
            "offline",
            "On retry",
            "usedPercent",
        ] {
            assert!(error.contains(reason), "{error}");
        }
    }
}

#[test]
fn overrides_must_match_the_account_and_reset_and_still_be_live() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = gauge(dir.path(), "codex");
    cmd.env("USED", "98").args(SETTINGS);
    assert!(check(&mut cmd, false, 1).contains("no reset"));
    cmd.env("RESET", r#","resetsAt":"2099-01-02T00:00:00Z""#);
    assert!(check(&mut cmd, false, 1).contains("more than one hour"));

    let dir = tempfile::tempdir().unwrap();
    let mut cmd = gauge(dir.path(), "claude:example");
    cmd.env("USED", "98").args(SETTINGS);
    let file = dir.path().join("cm/settings.toml");
    fs::write(&file, LIVE.replace("example", "other")).unwrap();
    assert!(check(&mut cmd, false, 1).contains("ceiling 90%"));
    fs::write(&file, LIVE.replace("2099", "2000")).unwrap();
    assert!(check(&mut cmd, false, 1).contains("lapsed"));
}

#[test]
fn a_gauge_override_stands_in_for_two_failed_reads_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = gauge(dir.path(), "claude:example");
    cmd.args(SETTINGS).env("USED", "null");
    let file = dir.path().join("cm/settings.toml");
    let write = |used: u32, hours: i64| {
        let at = time::OffsetDateTime::now_utc() + time::Duration::hours(hours);
        let (hour, minute, second) = at.to_hms();
        let until = format!("{}T{hour:02}:{minute:02}:{second:02}Z", at.date());
        let entry = format!("{{ account = 'claude:example', used = {used}, until = '{until}' }}");
        fs::write(&file, format!("gauge_override = [{entry}]")).unwrap();
        until
    };
    let until = write(71, 1);
    let allowed = check(&mut cmd, true, 2);
    let reason = format!("claude:example may start (gauge override 71% until {until})");
    assert!(allowed.contains(&reason), "{allowed}");
    // A real reading wins.
    let held = check(cmd.env("USED", "95"), false, 1);
    assert!(
        held.contains("95% weekly") && !held.contains("override"),
        "{held}"
    );
    cmd.env("USED", "null");
    write(90, 1);
    let held = check(&mut cmd, false, 2);
    assert!(held.contains("gauge_override 90%"), "{held}");
    let until = write(71, -1);
    let held = check(&mut cmd, false, 2);
    for reason in ["gauge unread", &format!("gauge_override ended at {until}")] {
        assert!(held.contains(reason), "{held}");
    }
    write(71, 8 * 24);
    let refused = check(&mut cmd, false, 0);
    assert!(refused.contains("more than seven days"), "{refused}");
}

#[test]
fn bad_accounts_and_invalid_settings_fail_before_the_read() {
    for (name, reason) in [
        ("claude", "expected codex or claude:<profile>"),
        ("claude:", "refused Claude profile"),
        ("claude:Memory", "refused Claude profile"),
        ("claude:a/b", "refused Claude profile"),
        ("claude:missing", ".claude-missing"),
        ("codex:other", "expected codex or claude:<profile>"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let error = check(&mut gauge(dir.path(), name), false, 0);
        assert!(error.contains(reason), "{error}");
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = gauge(dir.path(), "codex");
    fs::write(
        dir.path().join("cm/settings.toml"),
        r#"push_through = [
        { account = "codex", until = "2099-01-01T00:00:00Z" },
        { account = "codex", until = "bad", ceiling = 100 },
        { account = "claude:memory", until = "2099-01-01T00:00:00Z" },
    ]"#,
    )
    .unwrap();
    let error = check(cmd.args(SETTINGS), false, 0);
    for problem in [
        "named twice",
        "RFC 3339",
        "unknown key",
        "refused Claude profile",
    ] {
        assert!(error.contains(problem), "{error}");
    }
}

#[test]
fn profile_aliases_share_reserves_but_not_weekly_grants() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let mut cmd = gauge(home, "claude:example");
    cmd.args(SETTINGS);
    // Exercise case folding where available and the same directory identity elsewhere.
    let alias = home.join(".claude-Example");
    if !alias.exists() {
        std::os::unix::fs::symlink(home.join(".claude-example"), alias).unwrap();
    }
    let file = home.join("cm/settings.toml");
    let until = common::stamp(time::OffsetDateTime::now_utc() + time::Duration::hours(1));
    let reserve = "[reserve]\n'claude:Example' = { weekly = 70 }";
    fs::write(
        &file,
        format!(
            "push_through = [{{ account = 'claude:Example', until = '{until}' }}]\n\
             gauge_override = [{{ account = 'claude:Example', used = 0, until = '{until}' }}]\n\
             {reserve}"
        ),
    )
    .unwrap();
    check(cmd.env("USED", "29"), true, 1);
    let held = check(cmd.env("USED", "30"), false, 1);
    assert!(held.contains("ceiling 30%"), "{held}");
    let unread = check(cmd.env("USED", "null"), false, 2);
    assert!(unread.contains("gauge unread"), "{unread}");

    fs::write(
        &file,
        format!(
            "gauge_override = [{{ account = 'claude:example', used = 30, until = '{until}' }}]\n\
             {reserve}"
        ),
    )
    .unwrap();
    let held = check(&mut cmd, false, 2);
    assert!(
        held.contains("gauge_override 30%") && held.contains("ceiling 30%"),
        "{held}"
    );

    fs::write(
        &file,
        format!("{reserve}\n'claude:example' = {{ weekly = 0 }}"),
    )
    .unwrap();
    let refused = check(&mut cmd, false, 0);
    for part in ["claude:Example", "claude:example", "same profile directory"] {
        assert!(refused.contains(part), "{refused}");
    }
}

#[test]
fn five_hour_usage_holds_with_defaults_push_through_and_reserve() {
    for (settings, script, detail) in common::five_hour_cases() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = gauge(dir.path(), "codex");
        tool(
            dir.path(),
            "codexbar",
            &format!("echo read >> calls\n{script}"),
        );
        if let Some(settings) = settings {
            fs::write(dir.path().join("cm/settings.toml"), settings).unwrap();
            cmd.args(SETTINGS);
        }
        let line = check(&mut cmd, false, 1);
        assert!(line.contains(&detail), "{line}");
    }
}

fn check_fractional_reserve(
    window: &str,
    reads: usize,
    setup: impl Fn(&mut Command, &str) -> String,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = gauge(dir.path(), "codex");
    cmd.args(SETTINGS);
    for (reserve, display, [below, at, above]) in [
        ("66.6", "33.4", ["33.39", "33.4", "33.41"]),
        (
            "99.0000152587890625",
            "0.999984741",
            ["0.99", "0.9999847412109375", "0.999984741210939"],
        ),
    ] {
        for (used, starts) in [(below, true), (at, false), (above, false)] {
            let entry = setup(&mut cmd, used);
            let settings = format!("{entry}\n[reserve]\ncodex = {{ {window} = {reserve} }}");
            fs::write(dir.path().join("cm/settings.toml"), settings).unwrap();
            let line = check(&mut cmd, starts, reads);
            if !starts {
                assert!(line.contains(&format!("ceiling {display}%")), "{line}");
            }
        }
    }
}

#[test]
fn fractional_five_hour_reserve() {
    check_fractional_reserve("five_hour", 1, |cmd, used| {
        tool(
            cmd.get_current_dir().unwrap(),
            "codexbar",
            r#"echo read >> calls
printf '[{"usage":{"primary":{"windowMinutes":300,"usedPercent":%s}}}]' "$USED""#,
        );
        cmd.env("USED", used);
        String::new()
    });
}

#[test]
fn fractional_weekly_reserve() {
    check_fractional_reserve("weekly", 1, |cmd, used| {
        cmd.env("USED", used);
        String::new()
    });
}

#[test]
fn fractional_weekly_reserve_on_override() {
    check_fractional_reserve("weekly", 2, |cmd, used| {
        cmd.env("USED", "null");
        let at = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
        let (hour, minute, second) = at.to_hms();
        let until = format!("{}T{hour:02}:{minute:02}:{second:02}Z", at.date());
        format!("gauge_override = [{{ account = 'codex', used = {used}, until = '{until}' }}]")
    });
}

#[test]
fn unread_primary_reports_the_five_hour_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = gauge(dir.path(), "codex");
    tool(
        dir.path(),
        "codexbar",
        r#"echo read >> calls
echo '[{"usage":{"primary":{"windowMinutes":300,"usedPercent":null}}}]'"#,
    );
    fs::write(
        dir.path().join("cm/settings.toml"),
        "[reserve]\ncodex = { five_hour = 10 }",
    )
    .unwrap();
    let line = check(cmd.args(SETTINGS), false, 2);
    for part in [
        "5-hour gauge unread",
        "usage.primary.usedPercent",
        "ceiling 90%",
    ] {
        assert!(line.contains(part), "{line}");
    }
    assert!(!line.contains("weekly"), "{line}");
}

#[test]
fn invalid_run_and_reserve_settings_are_reported_together() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = gauge(dir.path(), "codex");
    fs::write(
        dir.path().join("cm/settings.toml"),
        "run.adjudicate_tries = 0\n[reserve]\ncodex = { daily = 44, weekly = 200 }",
    )
    .unwrap();
    let line = check(cmd.args(SETTINGS), false, 0);
    for part in [
        "adjudicate_tries",
        "codex",
        "unknown key \"daily\"",
        "weekly 200",
    ] {
        assert!(line.contains(part), "{line}");
    }
}

#[test]
fn reserve_names_are_checked_without_a_lane_table() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = gauge(dir.path(), "codex");
    fs::write(
        dir.path().join("cm/settings.toml"),
        "[reserve]\nother = {weekly = 5}",
    )
    .unwrap();
    let line = check(cmd.args(SETTINGS), false, 0);
    assert!(
        line.contains("other") && line.contains("expected codex"),
        "{line}"
    );
}

#[test]
fn settings_help_explains_both_reserves() {
    for args in [&["usage"][..], &["work"], &["run"], &["card", "check"]] {
        let out = cm_command().args(args).arg("--help").output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let help = text(&out).0;
        for word in [
            "--settings",
            "[reserve]",
            "five_hour",
            "5-hour",
            "weekly",
            "push_through",
        ] {
            assert!(help.contains(word), "{word}: {help}");
        }
    }
}
