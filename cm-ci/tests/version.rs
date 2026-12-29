//! `cm-ci version-commit`, `check-tag` and `release-ci` in a scratch repository, offline.
#![allow(clippy::disallowed_methods)]

#[path = "version/release_ci.rs"]
mod release_ci;

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

const MANIFEST: &str = "[workspace]\nmembers = []\n\n[package]\nname = \"cm\"\n\
    version = \"0.4.0\"\n\n[dependencies]\nother = { version = \"0.4.0\" }\n";
const LOCK: &str = "version = 4\n\n[[package]]\nname = \"alpha\"\nversion = \"0.4.0\"\n\n\
    [[package]]\nname = \"cm\"\nversion = \"0.4.0\"\ndependencies = [\n \"alpha\",\n]\n\n\
    [[package]]\nname = \"cm-ci\"\nversion = \"0.4.0\"\n";

struct Repo(tempfile::TempDir);

impl Repo {
    /// `origin/main` at a first commit that says 0.4.0, checked out.
    fn new() -> Self {
        let repo = Self(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "-b", "work"]);
        for (file, text) in [
            ("Cargo.toml", MANIFEST),
            ("Cargo.lock", LOCK),
            ("src/main.rs", "fn main() {}\n"),
            ("é name", "kept\n"),
        ] {
            repo.write(file, text);
        }
        let first = repo.commit("First");
        repo.git(&["update-ref", "refs/remotes/origin/main", &first]);
        repo
    }

    fn dir(&self) -> &Path {
        self.0.path()
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(self.dir())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Ada Example",
                "-c",
                "user.email=ada@example.net",
            ])
            .args(args)
            .stderr(Stdio::inherit())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.dir().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Commits everything on what is checked out.
    fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn cm_ci(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cm-ci"))
            .current_dir(self.dir())
            // Another committer and clock than the source's: neither may show in the commit.
            .env("GIT_COMMITTER_NAME", "Someone Else")
            .env("GIT_AUTHOR_DATE", "@1 +0000")
            .args(args)
            .output()
            .unwrap()
    }

    fn preview(&self, sha: &str, version: &str) -> Value {
        let out = self.cm_ci(&["version-commit", sha, version]);
        assert!(out.status.success(), "{}", err(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.cm_ci(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty());
        err(&out)
    }
}

fn err(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn the_version_commit_changes_only_the_version_and_is_the_same_each_time() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    let refs = repo.git(&["for-each-ref"]);
    let preview = repo.preview(&source, "0.5.0");
    let commit = preview["commit"].as_str().unwrap();
    assert_eq!(
        preview,
        json!({"version": "0.5.0", "source": source, "commit": commit})
    );
    assert_eq!(repo.git(&["rev-parse", &format!("{commit}^@")]), source);
    assert_eq!(
        repo.git(&["diff", "--name-only", &source, commit]),
        "Cargo.lock\nCargo.toml"
    );
    let show = |file: &str| repo.git(&["show", &format!("{commit}:{file}")]);
    let own = |text: &str| {
        text.replacen(
            "name = \"cm\"\nversion = \"0.4.0\"",
            "name = \"cm\"\nversion = \"0.5.0\"",
            1,
        )
    };
    assert_eq!(show("Cargo.toml"), own(MANIFEST).trim_end());
    assert_eq!(show("Cargo.lock"), own(LOCK).trim_end());
    let who = "--format=%an %ae %ad|%cn %ce %cd";
    let mut lines = [commit, &source].map(|at| repo.git(&["show", "-s", who, at]));
    assert_eq!(lines[0], lines[1]);
    lines[0].clear();
    assert!(
        repo.git(&["show", "-s", "--format=%B", commit])
            .contains(&source)
    );

    // A second later, in the same checkout and with the preview's commit to hold it to.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let again = repo.cm_ci(&["version-commit", &source, "0.5.0", "--expect", commit]);
    assert_eq!(
        serde_json::from_slice::<Value>(&again.stdout).unwrap(),
        preview
    );
    // Nothing moved: no branch, tag, index or file.
    assert_eq!(repo.git(&["for-each-ref"]), refs);
    assert_eq!(repo.git(&["status", "--porcelain"]), "");

    let other = repo.refused(&["version-commit", &source, "0.5.1", "--expect", commit]);
    assert!(other.contains(&format!("not {commit}")), "{other}");
}

#[test]
fn a_source_that_already_says_the_version_is_the_commit_and_one_below_it_is_refused() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    assert_eq!(repo.preview(&source, "0.4.0")["commit"], source.as_str());
    let below = repo.refused(&["version-commit", &source, "0.3.9"]);
    assert!(below.contains("0.3.9 is below 0.4.0"), "{below}");
    let ahead = repo.commit("Not on main");
    let off = repo.refused(&["version-commit", &ahead, "0.5.0"]);
    assert!(off.contains("is not on origin/main"), "{off}");
    let short = repo.refused(&["version-commit", &source[..12], "0.5.0"]);
    assert!(short.contains("not a full commit SHA"), "{short}");
    repo.refused(&["version-commit", &source, "0.5"]);
}

#[test]
fn a_tag_is_taken_on_main_or_on_a_version_commit_on_top_of_it() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    let made = repo.preview(&source, "0.5.0")["commit"]
        .as_str()
        .unwrap()
        .to_owned();
    // `main` moving on changes neither.
    repo.git(&[
        "update-ref",
        "refs/remotes/origin/main",
        &repo.commit("Later"),
    ]);
    for (tag, commit, version) in [("cm-0.4.0", &source, "0.4.0"), ("cm-0.5.0", &made, "0.5.0")] {
        let out = repo.cm_ci(&["check-tag", tag, commit]);
        assert!(out.status.success(), "{}", err(&out));
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("{version}\n")
        );
    }

    let both = repo.refused(&["check-tag", "cm-0.6.0", &made]);
    assert!(
        both.contains("does not match Cargo.toml version 0.5.0"),
        "{both}"
    );
    for tag in ["cm-0.5.0-rc1", "cm-0.5", "cm-ci-0.5.0", "0.5.0"] {
        let refused = repo.refused(&["check-tag", tag, &made]);
        assert!(refused.contains("is not cm-<major>"), "{refused}");
    }
}

#[test]
fn a_tag_off_main_or_on_a_commit_that_changes_a_third_file_is_refused() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    let bumped = MANIFEST.replacen("version = \"0.4.0\"", "version = \"0.5.0\"", 1);

    repo.write("Cargo.toml", &bumped);
    repo.write("src/main.rs", "fn main() { loop {} }\n");
    let third = repo.commit("A third file");
    let refused = repo.refused(&["check-tag", "cm-0.5.0", &third]);
    assert!(
        refused.contains("more than the version: src/main.rs"),
        "{refused}"
    );

    // A version commit whose parent is off main, and a merge of two commits on main.
    repo.git(&["reset", "-q", "--hard", &source]);
    let off = repo.commit("Off main");
    repo.write("Cargo.toml", &bumped);
    let above = repo.commit("Release");
    let refused = repo.refused(&["check-tag", "cm-0.5.0", &above]);
    assert!(refused.contains(&format!("parents ({off})")), "{refused}");
    let tree = repo.git(&["rev-parse", &format!("{above}^{{tree}}")]);
    let merge = repo.git(&[
        "commit-tree",
        &tree,
        "-p",
        &source,
        "-p",
        &off,
        "-m",
        "Merge",
    ]);
    // Both reasons are given at once.
    let refused = repo.refused(&["check-tag", "cm-0.7.0", &merge]);
    assert!(
        refused.contains("are not one commit that is") && refused.contains("does not match"),
        "{refused}"
    );
}
