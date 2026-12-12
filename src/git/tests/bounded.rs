use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use super::repository;
use crate::error::Error;
use crate::git::{clone_command, command, git, remote_has, remote_tip_with, run_class, shown};
use crate::spawn::{Class, Mode, Shorter, Spec};

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn path_with(bin: &Path) -> std::ffi::OsString {
    std::env::join_paths(
        std::iter::once(bin.to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap()
}

#[test]
fn remote_tip_cleans_up_a_ref_written_by_a_timed_out_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let (work, _, _) = repository(dir.path());
    let marker = dir.path().join("wrote-ref");
    let shim = dir.path().join("git");
    script(
        &shim,
        r#"set -eu
PATH="${PATH#*:}" git "$@"
for last do :; done
PATH="${PATH#*:}" git -C "$WORK" show-ref --verify --quiet "${last#*:}"
touch "$MARKER"
exec sleep 30"#,
    );
    let error = remote_tip_with(&work, "main", |args, class| {
        if args[0] != "fetch" {
            return run_class(&work, args, class);
        }
        assert_eq!(class, Class::Network);
        Ok(command(&work)?
            .args(args)
            .env("WORK", &work)
            .env("MARKER", &marker)
            .env("PATH", path_with(dir.path()))
            .start(
                &shown(&work, args),
                Mode::Run {
                    class,
                    shorter: Shorter {
                        ceiling: Some(Duration::from_secs(1)),
                        ..Shorter::default()
                    },
                    stdin: None,
                },
            )?)
    })
    .unwrap_err();
    assert!(marker.exists(), "{error}");
    assert!(matches!(error, Error::Tool { command, why }
        if command.contains(" fetch ") && why.contains("ceiling of 1s (Network)")
            && why.contains("last sample saw"),
    ));
    assert_eq!(git(&work, &["for-each-ref", "refs/cm/tip/"]).unwrap(), "");
}

#[test]
fn remote_tip_preserves_a_read_spawn_error_and_removes_the_ref() {
    let dir = tempfile::tempdir().unwrap();
    let (work, _, _) = repository(dir.path());
    let error = remote_tip_with(&work, "main", |args, class| {
        if args[0] == "show-ref" {
            assert_eq!(class, Class::Local);
            return Ok(Spec::new(dir.path().join("missing-git"))
                .start(&shown(&work, args), Mode::run(class))?);
        }
        run_class(&work, args, class)
    })
    .unwrap_err();
    assert!(matches!(error, Error::Tool { command, why }
            if command.contains(" show-ref ") && why.contains("could not start")),);
    assert_eq!(git(&work, &["for-each-ref", "refs/cm/tip/"]).unwrap(), "");
}

#[test]
fn remote_tip_returns_a_removal_failure_after_a_successful_read() {
    let dir = tempfile::tempdir().unwrap();
    let (work, _, _) = repository(dir.path());
    let error = remote_tip_with(&work, "main", |args, class| {
        if args[0] == "update-ref" {
            assert_eq!(class, Class::Local);
            return Ok(Spec::new(dir.path().join("missing-git"))
                .start(&shown(&work, args), Mode::run(class))?);
        }
        run_class(&work, args, class)
    })
    .unwrap_err();
    assert!(matches!(error, Error::Tool { command, why }
            if command.contains(" update-ref -d ") && why.contains("could not start")),);
}

const ORIGIN: &str = "ssh://git@example.invalid/repo";

enum Ssh {
    Default,
    EnvCommand,
    EnvProgram,
    RepoConfig,
    Template,
}

/// The child gives every Git call the same isolated configuration without changing
/// process-wide environment variables while other tests are running.
fn ssh_case(test: &str, choice: Ssh) {
    let child = std::env::var("CM_TEST_SSH_CASE");
    if child.as_deref() == Ok(test) {
        let dir = std::env::var_os("CM_TEST_SSH_REPO").unwrap();
        let dir = Path::new(&dir);
        let began = Instant::now();
        let why = match choice {
            Ssh::Template => {
                let out = clone_command(dir)
                    .arg(ORIGIN)
                    .arg("cloned")
                    .start("git clone into cloned", Mode::run(Class::Network))
                    .unwrap();
                assert!(!out.status.success(), "{out:?}");
                String::from_utf8(out.stderr).unwrap()
            }
            _ => match remote_has(dir, "main").unwrap_err() {
                Error::Tool { command, why } => {
                    assert!(command.contains(" ls-remote "), "{command}");
                    why
                }
                error => panic!("{error:?}"),
            },
        };
        let expected = match choice {
            Ssh::Default => "default with BatchMode",
            Ssh::EnvCommand => "override env-command as given",
            Ssh::EnvProgram => "override env-program as given",
            Ssh::RepoConfig => "override repo-config as given",
            Ssh::Template => "override template as given",
        };
        assert!(why.contains(expected), "{why}");
        assert!(began.elapsed() < Duration::from_secs(5));
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let bin = dir.path().join("bin");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&bin).unwrap();
    let isolated_git = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(&work)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}");
    };
    isolated_git(&["init", "-q"]);
    isolated_git(&["remote", "add", "origin", ORIGIN]);
    script(
        &bin.join("ssh"),
        r#"while [ "$#" -gt 0 ]; do
    if [ "$1" = "-o" ] && [ "${2:-}" = "BatchMode=yes" ]; then
        echo "default with BatchMode" >&2; exit 255
    fi
    shift
done
echo "default without BatchMode" >&2
exit 255"#,
    );
    script(
        &bin.join("custom-ssh"),
        r#"case " $* " in
    *BatchMode*) echo "override changed" >&2 ;;
    *" --env-command "*) echo "override env-command as given" >&2 ;;
    *" --repo-config "*) echo "override repo-config as given" >&2 ;;
    *" --template "*) echo "override template as given" >&2 ;;
    *) echo "override env-program as given" >&2 ;;
esac
exit 255"#,
    );
    let mut check = Command::new(std::env::current_exe().unwrap());
    check
        .args(["--exact", test, "--nocapture"])
        .env("CM_TEST_SSH_CASE", test)
        .env("CM_TEST_SSH_REPO", &work)
        .env("PATH", path_with(&bin))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_SSH_VARIANT", "ssh")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_SSH")
        .env_remove("GIT_SSH_COMMAND");
    match choice {
        Ssh::Default => {}
        Ssh::EnvCommand => {
            check.env("GIT_SSH_COMMAND", "custom-ssh --env-command");
        }
        Ssh::EnvProgram => {
            check.env("GIT_SSH", "custom-ssh");
        }
        Ssh::RepoConfig => isolated_git(&["config", "core.sshCommand", "custom-ssh --repo-config"]),
        Ssh::Template => {
            let template = dir.path().join("template");
            std::fs::create_dir(&template).unwrap();
            std::fs::write(
                template.join("config"),
                "[core]\n\tsshCommand = custom-ssh --template\n",
            )
            .unwrap();
            check.env("GIT_TEMPLATE_DIR", template);
        }
    }
    let out = check.output().unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{out:?}"
    );
}

#[test]
fn default_ssh_has_batch_mode() {
    ssh_case(
        "git::tests::bounded::default_ssh_has_batch_mode",
        Ssh::Default,
    );
}

#[test]
fn git_ssh_command_is_kept_as_given() {
    ssh_case(
        "git::tests::bounded::git_ssh_command_is_kept_as_given",
        Ssh::EnvCommand,
    );
}

#[test]
fn git_ssh_is_kept_as_given() {
    ssh_case(
        "git::tests::bounded::git_ssh_is_kept_as_given",
        Ssh::EnvProgram,
    );
}

#[test]
fn configured_ssh_command_is_kept_as_given() {
    ssh_case(
        "git::tests::bounded::configured_ssh_command_is_kept_as_given",
        Ssh::RepoConfig,
    );
}

#[test]
fn clone_uses_the_new_repos_ssh_configuration() {
    ssh_case(
        "git::tests::bounded::clone_uses_the_new_repos_ssh_configuration",
        Ssh::Template,
    );
}
