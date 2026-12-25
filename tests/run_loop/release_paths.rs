//! What counts toward a release when a repository is landed directly, or a row takes only some
//! of its paths, and which commit and floor such a row then goes by.

use super::*;

/// One commit on `main`.
#[derive(Clone, Copy)]
enum Did {
    /// Merged a pull request from a card's branch.
    Merged,
    /// Merged a pull request from this branch.
    From(&'static str),
    /// Landed directly by ship.
    Landed,
    /// An ordinary commit whose title looks like a landing's line.
    Titled,
    Plain,
    /// Reverts the commit of this number, as ship does.
    Reverted(u32),
    /// The same, as `git revert` writes it.
    GitReverted(u32),
}

/// The commits `(number, what it did)`, newest first, down to `below`.
fn main_line(commits: &[(u32, Did)], below: u32) -> Vec<Value> {
    let head = sha(7);
    (commits.iter().enumerate())
        .map(|(i, (n, did))| {
            let parent = commits.get(i + 1).map_or(below, |(p, _)| *p);
            let merged = |branch: &str| {
                json!([{"number": n, "headRefName": branch, "baseRefName": "main",
                    "mergeCommit": {"oid": sha(*n)}}])
            };
            let (message, pulls) = match did {
                Did::Merged => ("A card (#5)".to_owned(), merged("card/demo/a")),
                Did::From(branch) => ("An update (#5)".to_owned(), merged(branch)),
                Did::Landed => (
                    format!(
                        "A change\n\nCard: one~ship~1\nPull request: {REPO}#5\n\
                         Reviewed head: {head}"
                    ),
                    json!([]),
                ),
                Did::Titled => (format!("Card: one\n\nNot Reviewed head: {head}"), json!([])),
                Did::Plain => ("Routine".to_owned(), json!([])),
                Did::Reverted(landed) => (
                    format!(
                        "Revert {0}\n\nThis reverts commit {0}: run 9 of CI on it ended failure.",
                        sha(*landed)
                    ),
                    json!([]),
                ),
                Did::GitReverted(landed) => (
                    format!(
                        "Revert \"A card (#5)\"\n\nThis reverts commit {}.",
                        sha(*landed)
                    ),
                    json!([]),
                ),
            };
            json!({"oid": sha(*n), "message": message, "parents": {"nodes": [{"oid": sha(parent)}]},
                "associatedPullRequests": {"nodes": pulls}})
        })
        .collect()
}

/// A row without a chart, at v0.122.0 on `sha(10)`, that takes `paths` when given.
fn row(every: u32, paths: &str) -> (Rig, Forge) {
    let rig = Rig::new();
    configure_with(&rig, every, paths);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&text.replace("chart_tag_prefix = \"chart-\"", ""));
    let forge = Forge::new(&rig);
    forge.released(&sha(10));
    forge.runs(&[]);
    (rig, forge)
}

const OURS: &str = "paths = [\"!tool/\"]";

fn dispatch(source: u32, version: &str) -> String {
    format!(
        "workflow run release.yml -R {REPO} --ref main -f sha={} -f version={version} \
         -f publish_commit=",
        sha(source)
    )
}

/// The reads of commits' files, by commit, in order.
fn files_read(rig: &Rig) -> Vec<String> {
    fs::read_to_string(rig.path("home/gh-calls"))
        .unwrap()
        .lines()
        .filter_map(|call| call.strip_prefix(&format!("api repos/{REPO}/commits/")))
        .filter_map(|rest| Some(rest.split_once("?per_page=100")?.0.to_owned()))
        .collect()
}

impl Forge {
    fn line_of(&self, commits: &[(u32, Did)]) {
        self.history("", &sha(9), main_line(commits, 10), None);
    }

    fn files(&self, commit: u32, files: &[&str]) {
        let files: Vec<Value> = files.iter().map(|f| json!({"filename": f})).collect();
        self.answer(
            &format!("repos/{REPO}/commits/{}?per_page=100", sha(commit)),
            json!([{"sha": sha(commit), "files": files}]),
        );
    }

    /// One CI run on `commit`, and the floor it uploaded.
    fn tested(&self, commit: u32, id: u64, conclusion: Option<&str>, floor: Option<&str>) {
        self.ci(&sha(commit), &[run(id, "CI", conclusion, 1)]);
        if let Some(bump) = floor {
            self.floor(id, bump);
        }
    }
}

#[test]
fn a_row_counts_only_the_cards_that_change_its_paths_and_reads_each_commit_once() {
    let line = [
        (103, Did::Merged),
        (102, Did::Merged),
        (101, Did::Plain),
        (100, Did::Merged),
    ];
    for (paths, count) in [(OURS, 1), ("", 3)] {
        let (rig, forge) = row(6, paths);
        forge.line_of(&line);
        forge.files(103, &["tool/src/main.rs"]);
        forge.files(102, &["tool/a", "src/main.rs"]);
        // A rename out of the row's paths is a change to them; this one is within the tool's.
        forge.answer(
            &format!("repos/{REPO}/commits/{}?per_page=100", sha(100)),
            json!([{"files": [{"filename": "tool/b", "previous_filename": "tool/c"}]}]),
        );
        let api = serve(&rig, vec![]);
        let log = passes(&rig, &api, 2);
        has_line(&log, &format!("{count} of 6 card merges since v0.122.0"));
        // A restarted loop reads none of them again, and the one between two cards never was.
        passes(&rig, &api, 1);
        let read = if paths.is_empty() {
            vec![]
        } else {
            vec![sha(103), sha(102), sha(100)]
        };
        assert_eq!(files_read(&rig), read);
        assert!(writes(&rig).is_empty());
    }
}

#[test]
fn a_direct_landing_counts_once_and_neither_an_ordinary_commit_nor_a_reverted_one_does() {
    for paths in ["", OURS] {
        let (rig, forge) = row(6, paths);
        let line = [
            (106, Did::Reverted(103)),
            (105, Did::Plain),
            (104, Did::Titled),
            (103, Did::Landed),
            (102, Did::Merged),
            (101, Did::Landed),
            (100, Did::Plain),
        ];
        forge.line_of(&line);
        for (n, _) in line {
            forge.files(n, &["src/main.rs"]);
        }
        let api = serve(&rig, vec![]);
        let log = passes(&rig, &api, 1);
        has_line(&log, "2 of 6 card merges since v0.122.0");
        // The revert reverted: the landing is back.
        let mut line = line.to_vec();
        line.insert(0, (107, Did::Reverted(106)));
        forge.line_of(&line);
        forge.files(107, &["src/main.rs"]);
        let log = passes(&rig, &api, 1);
        has_line(&log, "3 of 6 card merges since v0.122.0");
    }
}

#[test]
fn a_merged_card_that_was_reverted_cuts_nothing_until_the_revert_is_reverted() {
    for paths in ["", OURS] {
        let (rig, forge) = row(1, paths);
        let line = [(102, Did::GitReverted(101)), (101, Did::Merged)];
        forge.line_of(&line);
        for n in [101, 102, 103] {
            forge.files(n, &["src/main.rs"]);
            forge.tested(n, 800 + u64::from(n), Some("success"), Some("patch"));
        }
        let api = serve(&rig, vec![]);
        let log = passes(&rig, &api, 1);
        has_line(&log, "0 of 1 card merges since v0.122.0");
        assert!(writes(&rig).is_empty(), "{log}");
        forge.line_of(&[(103, Did::GitReverted(102)), line[0], line[1]]);
        passes(&rig, &api, 1);
        assert_eq!(writes(&rig), [dispatch(103, "0.122.1")]);
    }
}

const CARGO: Did = Did::From("dependabot/cargo/patch-0123456789");
const ACTIONS: Did = Did::From("dependabot/github_actions/patch-0123456789");

#[test]
fn a_merge_from_a_branch_in_also_counts_cuts_a_release_as_a_cards_does() {
    let also = "also_counts = [\"dependabot/cargo/\"]";
    for (setting, did, cuts) in [
        (also, CARGO, true),
        (also, ACTIONS, false),
        (also, Did::Merged, true),
        ("", CARGO, false),
        ("", ACTIONS, false),
        ("also_counts = []", CARGO, false),
        (
            "also_counts = [\"deps/\", \"dependabot/cargo/\"]",
            CARGO,
            true,
        ),
    ] {
        let (rig, forge) = row(1, setting);
        forge.line_of(&[(101, did)]);
        forge.tested(101, 901, Some("success"), Some("patch"));
        let api = serve(&rig, vec![]);
        let log = passes(&rig, &api, 1);
        if cuts {
            assert_eq!(writes(&rig), [dispatch(101, "0.122.1")], "{setting}: {log}");
        } else {
            has_line(&log, "0 of 1 card merges since v0.122.0");
            assert!(writes(&rig).is_empty(), "{setting}: {log}");
        }
    }
}

#[test]
fn a_merge_that_also_counts_is_held_to_the_rows_paths_and_to_reverts_too() {
    let (rig, forge) = row(6, &format!("{OURS}\nalso_counts = [\"dependabot/cargo/\"]"));
    let line = [
        (104, Did::GitReverted(103)),
        (103, CARGO),
        (102, CARGO),
        (101, CARGO),
    ];
    forge.line_of(&line);
    for (n, _) in line {
        forge.files(n, &["Cargo.lock"]);
    }
    forge.files(102, &["tool/Cargo.toml"]);
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 1);
    has_line(&log, "1 of 6 card merges since v0.122.0");
}

#[test]
fn a_tag_1200_commits_down_is_reached_and_later_passes_read_one_page() {
    let (rig, forge) = row(6, "");
    let commits: Vec<(u32, Did)> = (0..1200)
        .map(|i| {
            let did = if i % 400 == 399 {
                Did::Landed
            } else {
                Did::Plain
            };
            (2000 - i, did)
        })
        .collect();
    let mut nodes = main_line(&commits, 10);
    nodes.extend(main_line(&[(10, Did::Merged)], 9));
    let pages: Vec<&[Value]> = nodes.chunks(100).collect();
    for (i, page) in pages.iter().enumerate() {
        let name = if i == 0 {
            String::new()
        } else {
            format!("-c{i}")
        };
        let next = (i + 1 < pages.len()).then(|| format!("c{}", i + 1));
        forge.history(&name, &sha(9), page.to_vec(), next.as_deref());
    }
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 3);
    has_line(&log, "3 of 6 card merges since v0.122.0");
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    let paged = calls.lines().filter(|l| l.contains("cursor=c")).count();
    // The oldest of them says the tag is below it, so the thirteenth page is not read.
    assert_eq!(paged, 11, "the first pass alone reads past the first page");
}

/// Two commits outside the row's paths on top of a card at `sha(101)`.
fn outside_on_top(every: u32) -> (Rig, Forge) {
    let (rig, forge) = row(every, OURS);
    forge.line_of(&[(103, Did::Merged), (102, Did::Plain), (101, Did::Landed)]);
    forge.files(103, &["tool/a"]);
    forge.files(102, &["tool/b"]);
    forge.files(101, &["src/main.rs"]);
    for commit in [101, 102, 103] {
        forge.ci(&sha(commit), &[]);
    }
    (rig, forge)
}

#[test]
fn the_source_and_floor_are_the_newest_selected_commits_and_a_failure_waits_for_a_newer_one() {
    let (rig, forge) = outside_on_top(1);
    forge.tested(101, 901, Some("success"), Some("patch"));
    forge.tested(103, 903, Some("success"), Some("minor"));
    fs::write(forge.0.join("write-error"), "HTTP 422: refused").unwrap();
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    assert_eq!(writes(&rig), [dispatch(101, "0.122.1")]);
    let held = format!("the release of 0.122.1 failed from {}", sha(101));
    has_line(&log, &held);

    // `main` moves on outside the row's paths: the same source, so nothing more.
    let above = [
        (104, Did::Plain),
        (103, Did::Merged),
        (102, Did::Plain),
        (101, Did::Landed),
    ];
    forge.line_of(&above);
    forge.files(104, &["tool/c"]);
    fs::remove_file(forge.0.join("write-error")).unwrap();
    has_line(&passes(&rig, &api, 1), &held);
    assert_eq!(writes(&rig).len(), 1);

    let mut above = above.to_vec();
    above.insert(0, (105, Did::Plain));
    forge.line_of(&above);
    forge.files(105, &["src/lib.rs"]);
    forge.tested(105, 905, Some("success"), Some("patch"));
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig)[1..], [dispatch(105, "0.122.1")]);
}

#[test]
fn a_row_with_paths_waits_for_a_floor_and_never_takes_the_next_minor() {
    let red = format!("CI on {} is red: run 901 ended failure", sha(101));
    let going = format!("CI run 901 on {} is going", sha(101));
    let none = "no successful run has uploaded one";
    for (conclusion, listed, why) in [
        (None, true, going.as_str()),
        (Some("failure"), true, red.as_str()),
        (Some("cancelled"), true, none),
        (Some("success"), true, none),
        (None, false, none),
    ] {
        let (rig, forge) = outside_on_top(1);
        if listed {
            forge.tested(101, 901, conclusion, None);
        }
        let api = serve(&rig, vec![]);
        let log = passes(&rig, &api, 2);
        let waits = format!("waiting for a semver-floor on {} or above it: ", sha(101));
        has_line(&log, &format!("{waits}{why}"));
        assert!(writes(&rig).is_empty(), "{log}");
        // The push's last commit has it. A source still going or red holds it all the same.
        forge.tested(103, 903, Some("success"), Some("patch"));
        passes(&rig, &api, 1);
        let settled = !matches!((listed, conclusion), (true, None | Some("failure")));
        let expected = if settled {
            vec![dispatch(101, "0.122.1")]
        } else {
            vec![]
        };
        assert_eq!(writes(&rig), expected, "{conclusion:?} {listed}");
    }
}

#[test]
fn a_row_with_a_bump_cuts_at_once_with_runs_going_and_reads_none() {
    for (bump, version) in [("minor", "0.123.0"), ("patch", "0.122.1")] {
        for paths in ["", OURS] {
            let (rig, forge) = row(1, &format!("{paths}\nbump = \"{bump}\""));
            forge.line_of(&[(101, Did::Merged)]);
            forge.files(101, &["src/main.rs"]);
            forge.tested(101, 901, None, None);
            let api = serve(&rig, vec![]);
            let log = passes(&rig, &api, 1);
            assert_eq!(writes(&rig), [dispatch(101, version)], "{paths}: {log}");
            let first = release_lines(&log)[0];
            let says = format!("version: the settings say bump = \"{bump}\"");
            assert!(first.ends_with(&says), "{log}");
            let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
            assert!(!calls.contains("head_sha="), "{calls}");
            assert_eq!(
                kept(&rig)["flight"]["basis"],
                json!({"from": "settings", "bump": bump})
            );
        }
    }
}

#[test]
fn merges_during_a_release_are_all_in_the_one_after_it() {
    for paths in ["", OURS] {
        let (rig, forge) = row(1, &format!("{paths}\nbump = \"minor\""));
        for n in 101..=104 {
            forge.files(n, &["src/main.rs"]);
        }
        let landed = [104, 103, 102, 101].map(|n| (n, Did::Merged));
        forge.line_of(&landed[3..]);
        let source = sha(101);
        forge.after().runs(&[preview_run(801, &source, None)]);
        let api = serve(&rig, vec![]);
        passes(&rig, &api, 2);
        forge.line_of(&landed);
        passes(&rig, &api, 2);
        assert_eq!(writes(&rig), [dispatch(101, "0.123.0")]);

        forge.runs(&[
            preview_run(801, &source, Some("success")),
            publish_run(802, &source, Some("success")),
        ]);
        forge.preview(&source, &source);
        forge.tags("v", &[("v0.122.0", &sha(10)), ("v0.123.0", &source)]);
        forge.tag_runs("v0.123.0", &[run(900, "Build", Some("success"), 1)]);
        let jobs = [
            ("attest", Some("success")),
            ("publish-image", Some("success")),
        ];
        forge.jobs(900, &jobs);
        let log = passes(&rig, &api, 3);
        has_line(&log, "released v0.123.0");
        let expected = [dispatch(101, "0.123.0"), dispatch(104, "0.124.0")];
        assert_eq!(writes(&rig), expected, "{paths}: {log}");
    }
}

#[test]
fn a_red_run_beside_the_floor_holds_it_and_a_run_started_by_hand_does_not() {
    let (rig, forge) = outside_on_top(1);
    let mut other = run(904, "Other tests", Some("failure"), 1);
    forge.floor(903, "patch");
    forge.ci(
        &sha(103),
        &[other.clone(), run(903, "CI", Some("success"), 1)],
    );
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 1);
    has_line(
        &log,
        &format!("CI on {} is red: run 904 ended failure", sha(103)),
    );
    assert!(writes(&rig).is_empty());
    // As a release's own dispatch is, on whatever commit is then `main`'s head. Neither its end
    // nor a floor it uploaded says anything of the commit.
    other["event"] = json!("workflow_dispatch");
    let mut by_hand = run(905, "CI", Some("success"), 1);
    by_hand["event"] = json!("workflow_dispatch");
    forge.floor(905, "minor");
    forge.ci(&sha(101), &[by_hand]);
    forge.ci(&sha(103), &[other, run(903, "CI", Some("success"), 1)]);
    passes(&rig, &api, 1);
    assert_eq!(writes(&rig), [dispatch(101, "0.122.1")]);
}

#[test]
fn a_floor_that_does_not_read_holds_the_row_and_names_its_run() {
    let (rig, forge) = outside_on_top(1);
    forge.tested(101, 901, Some("success"), Some("huge"));
    forge.tested(103, 903, Some("success"), Some("patch"));
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 1);
    let line = has_line(&log, "the semver-floor artifact of run 901: ");
    assert!(line.contains("huge"), "{line}");
    assert!(writes(&rig).is_empty(), "{log}");
}

#[test]
fn two_rows_of_one_repository_each_cut_only_on_their_own_cards() {
    let (rig, forge, _) = counted(6, &SIX);
    pair(&rig, REPO, None);
    let text = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let text = text
        .replace("every = 6", "every = 1\npaths = [\"!tool/\"]")
        .replace("every = 5", "every = 1\npaths = [\"tool/\"]");
    rig.settings(&text);
    pair_tags(&forge, REPO, "0.1.2", "0.4.2", &sha(10));
    forge.line_of(&[(101, Did::Landed)]);
    forge.files(101, &["tool/src/main.rs"]);
    forge.tested(101, 900, Some("success"), Some("patch"));
    ci_floor(&forge, REPO, &sha(101), "patch");
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 1);
    has_line(&log, "0 of 1 card merges since cm-0.1.2");
    let cut = |workflow: &str, source: u32, version: &str| {
        format!(
            "workflow run {workflow} -R {REPO} --ref main -f sha={} -f version={version} \
             -f publish_commit=",
            sha(source)
        )
    };
    assert_eq!(writes(&rig), [cut("ci.yml", 101, "0.4.3")]);

    forge.line_of(&[(102, Did::Merged), (101, Did::Landed)]);
    forge.files(102, &["src/main.rs"]);
    forge.tested(102, 902, Some("success"), Some("minor"));
    passes(&rig, &api, 1);
    let expected = [
        cut("ci.yml", 101, "0.4.3"),
        cut("release.yml", 102, "0.2.0"),
    ];
    assert_eq!(writes(&rig), expected);
}

#[test]
fn boot_refuses_paths_with_an_empty_prefix() {
    for paths in ["[]", "[\"\"]", "[\"src/\", \"!\"]"] {
        let (rig, _) = row(1, &format!("paths = {paths}"));
        let api = serve(&rig, vec![]);
        let why = boot_error(&rig, &api);
        assert!(
            why.contains("[release.dekopon]") && why.contains("none empty"),
            "{why}"
        );
    }
}
