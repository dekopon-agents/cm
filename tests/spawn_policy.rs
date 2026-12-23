//! Check the Clippy rule on both new and borrowed production commands.

#![allow(clippy::disallowed_methods)]

use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn production_commands_have_one_construction_site_in_each_crate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_no_other_allowance(&root.join("src"), &root.join("src"), "spawn.rs");
    let ci = root.join("cm-ci/src");
    assert_no_other_allowance(&ci, &ci, "git.rs");

    let scratch = tempfile::tempdir().unwrap();
    let probe = scratch.path().join("production.rs");
    fs::write(
        &probe,
        r#"
        use std::process::Command;
        fn launch(command: &mut Command) {
            let _ = command.spawn();
            let _ = command.status();
            let _ = command.output();
        }
        fn main() { launch(&mut Command::new("probe")); }
        "#,
    )
    .unwrap();
    let out = Command::new("clippy-driver")
        .current_dir(root)
        .env("CLIPPY_CONF_DIR", root)
        .args(["--edition=2024", "--emit=metadata", "-D", "warnings"])
        .arg("--out-dir")
        .arg(scratch.path())
        .arg(probe)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    for method in ["new", "spawn", "status", "output"] {
        assert!(
            stderr.contains(&format!(
                "use of a disallowed method `std::process::Command::{method}`"
            )),
            "{stderr}"
        );
    }
}

/// No file below `src` but `site` allows itself a `Command`.
fn assert_no_other_allowance(dir: &Path, src: &Path, site: &str) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            assert_no_other_allowance(&path, src, site);
        } else if path.extension().is_some_and(|ext| ext == "rs") && path != src.join(site) {
            let text = fs::read_to_string(&path).unwrap();
            for line in text.lines() {
                if path == src.join("main.rs")
                    && line == "#![cfg_attr(test, allow(clippy::disallowed_methods))]"
                {
                    continue;
                }
                assert!(
                    !line.contains("clippy::disallowed_methods"),
                    "{} allows production process launches",
                    path.display()
                );
            }
        }
    }
}
