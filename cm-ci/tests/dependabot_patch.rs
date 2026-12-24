//! `cm-ci dependabot-patch` on messages as Dependabot writes them, for made-up crates.
#![allow(clippy::disallowed_methods)]

use std::io::Write;
use std::process::{Command, Output, Stdio};

const PATCH: Option<&str> = Some("version-update:semver-patch");
const MINOR: Option<&str> = Some("version-update:semver-minor");

fn run(message: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cm-ci"))
        .arg("dependabot-patch")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(message).unwrap();
    child.wait_with_output().unwrap()
}

/// The answer, and what stderr says.
fn ask(message: &str) -> (String, String) {
    let out = run(message.as_bytes());
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let (answer, why) = (text(out.stdout), text(out.stderr));
    assert!(out.status.success(), "{why}");
    (answer, why)
}

fn yes(message: &str) {
    assert_eq!(ask(message), ("yes\n".into(), String::new()), "{message}");
}

/// A no whose reasons are `whys`, a line each.
fn no(message: &str, whys: &[&str]) {
    let (answer, why) = ask(message);
    assert_eq!(answer, "no\n", "{message}");
    assert_eq!(why.lines().count(), whys.len(), "{why}");
    for (line, expected) in why.lines().zip(whys) {
        assert!(line.contains(expected), "{line:?} lacks {expected:?}");
    }
}

/// The list that ends a message.
fn list(crates: &[(&str, Option<&str>)]) -> String {
    let mut text = "---\nupdated-dependencies:\n".to_owned();
    for (name, update_type) in crates {
        let kind = update_type.map_or("indirect", |_| "direct:production");
        text += &format!(
            "- dependency-name: {name}\n  dependency-version: 1.2.4\n  dependency-type: {kind}\n"
        );
        if let Some(update_type) = update_type {
            text += &format!("  update-type: {update_type}\n");
        }
    }
    text + "...\n\nSigned-off-by: dependabot[bot] <support@github.com>\n"
}

/// The message for one crate, whose first line of the body is `bumps`.
fn one(bumps: &str, update_type: Option<&str>) -> String {
    format!(
        "Bump examplelib\n\n{bumps}\n- [Commits](https://example.com/examplelib/compare/v1...v2)\n\n{}",
        list(&[("examplelib", update_type)])
    )
}

fn bumped(from: &str, to: &str) -> String {
    let bumps = format!("Bumps [examplelib](https://example.com/examplelib) from {from} to {to}.");
    one(&bumps, None)
}

/// The message for a group: the `Updates` lines, then the list.
fn group(updates: &[&str], crates: &[(&str, Option<&str>)]) -> String {
    let updates: Vec<String> = (updates.iter())
        .map(|line| format!("Updates {line}\n- [Commits](https://example.com/commits)\n\n"))
        .collect();
    format!(
        "Bump the patch group with 2 updates\n\nBumps the patch group with 2 updates: \
         [examplelib](https://example.com/examplelib) and [samplelib](https://example.com/samplelib).\
         \n\n\n{}{}",
        updates.concat(),
        list(crates)
    )
}

#[test]
fn a_patch_by_its_update_type_is_one() {
    let bumps = "Bumps [examplelib](https://example.com/examplelib) from 1.2.3 to 1.2.4.";
    yes(&one(bumps, PATCH));
    // Dependabot's word is enough where the message gives no versions.
    yes(&one("Bumps examplelib.", PATCH));
}

#[test]
fn any_other_update_type_waits() {
    let bumps = "Bumps [examplelib](https://example.com/examplelib) from 1.2.3 to 1.2.4.";
    for level in [
        "version-update:semver-minor",
        "version-update:semver-major",
        "",
    ] {
        let why = format!("examplelib is a {level:?}");
        no(&one(bumps, Some(level)), &[&why]);
    }
}

#[test]
fn a_group_is_a_patch_only_when_each_crate_in_it_is() {
    let updates = [
        "`examplelib` from 1.2.3 to 1.2.4",
        "`samplelib` from 0.4.0 to 0.4.9",
    ];
    yes(&group(
        &updates,
        &[("examplelib", PATCH), ("samplelib", PATCH)],
    ));
    yes(&group(
        &updates,
        &[("examplelib", PATCH), ("samplelib", None)],
    ));
    yes(&group(
        &updates,
        &[("examplelib", None), ("samplelib", None)],
    ));
    no(
        &group(&updates, &[("examplelib", PATCH), ("samplelib", MINOR)]),
        &["samplelib is a \"version-update:semver-minor\""],
    );
    // Every reason is given.
    no(
        &group(
            &["`samplelib` from 0.4.0 to 0.5.0"],
            &[
                ("examplelib", MINOR),
                ("samplelib", None),
                ("otherlib", None),
            ],
        ),
        &[
            "examplelib is a",
            "samplelib from 0.4.0 to 0.5.0 is not a patch",
            "otherlib has no update-type",
        ],
    );
}

#[test]
fn an_indirect_crate_goes_by_its_versions() {
    for (from, to) in [
        ("1.2.3", "1.2.4"),
        ("0.103.9", "0.103.17"),
        ("1.2.1+spec-1.1.0", "1.2.2+spec-1.2.0"),
    ] {
        yes(&bumped(from, to));
    }
    for (from, to) in [
        ("1.2.3", "1.3.0"),
        ("1.2.3", "1.3.4"),
        ("1.2.3", "2.2.4"),
        ("0.4.1", "0.5.2"),
        ("1.2.3", "1.2.3"),
        ("1.2.4", "1.2.3"),
        ("0.0.3", "0.0.4"),
    ] {
        let why = format!("examplelib from {from} to {to} is not a patch");
        no(&bumped(from, to), &[&why]);
    }
    let sentence = "from 1.2.3 to 1.2.4. This release includes the previously tagged commit.";
    yes(&one(&format!("Bumps examplelib {sentence}"), None));
}

#[test]
fn an_indirect_crate_whose_versions_do_not_read_waits() {
    let unread = ["examplelib has no update-type, and the message does not give its versions"];
    for (from, to) in [
        ("1.2", "1.3"),
        ("1.2.3-rc.1", "1.2.3"),
        ("1a2b3c4", "5d6e7f8"),
        ("1.2.3, 1.3.0", "1.3.1"),
        ("1.2.3", "1.2.4 and from 1.3.0 to 1.4.0"),
    ] {
        no(&bumped(from, to), &unread);
    }
    let link = "[examplelib](https://example.com/examplelib)";
    for bumps in [
        String::new(),
        format!("Bumps {link} to 1.2.4."),
        format!("Removes {link}."),
        "Bumps [examplelib-core](https://example.com/core) from 1.2.3 to 1.2.4.".to_owned(),
        "Updates `examplelib` to 1.2.4".to_owned(),
        "| [examplelib](https://example.com/examplelib) | `1.2.3` | `1.2.4` |".to_owned(),
    ] {
        no(&one(&bumps, None), &unread);
    }
}

#[test]
fn a_crate_with_more_than_one_from_version_needs_each_to_pass() {
    let crates = [("examplelib", None)];
    let first = "`examplelib` from 1.2.3 to 1.2.4";
    yes(&group(
        &[first, "`examplelib` from 2.0.0 to 2.0.1"],
        &crates,
    ));
    no(
        &group(&[first, "`examplelib` from 1.1.0 to 1.2.4"], &crates),
        &["examplelib from 1.1.0 to 1.2.4 is not a patch"],
    );
    no(
        &group(&[first, "`examplelib` to 2.0.1"], &crates),
        &["examplelib has no update-type"],
    );
}

#[test]
fn a_message_without_a_whole_list_waits() {
    let bumps = "Bumps [examplelib](https://example.com/examplelib) from 1.2.3 to 1.2.4.";
    let whole = one(bumps, PATCH);
    let (before, _) = whole.split_once("---\n").unwrap();
    let none = "lists no updated-dependencies:";
    no("", &[none]);
    no(before, &[none]);
    no(
        &format!("{before}---\nupdated-dependencies:\n...\n"),
        &[none],
    );
    let unread = "updated-dependencies: does not read at";
    let (cut, _) = whole.split_once("...\n").unwrap();
    no(cut, &[unread]);
    for line in [
        "- examplelib",
        "- dependency-type: indirect",
        "- dependency-name:",
        "  update-type: x",
    ] {
        no(
            &format!("{before}---\nupdated-dependencies:\n{line}\n...\n"),
            &[unread],
        );
    }
}

#[test]
fn a_message_that_cannot_be_read_is_a_failure_and_no_answer() {
    let out = run(b"\xff");
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("could not read the commit message"));
}
