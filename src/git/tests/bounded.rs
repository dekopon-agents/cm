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
printf 'Receiving objects: 100%% (2/2)\rremote: retry later\n' >&2
exec sleep 30"#,
    );
    let error = remote_tip_with(&work, "main", |args, class| {
        if !args.starts_with(&["-c", "fetch.unpackLimit=1", "fetch", "--progress"]) {
            return run_class(&work, args, class);
        }
        assert_eq!(class, Class::Network);
        crate::git::transfer(
            command(&work)?
                .args(args)
                .env("WORK", &work)
                .env("MARKER", &marker)
                .env("PATH", path_with(dir.path())),
            &shown(&work, args),
            Mode::Run {
                class,
                shorter: Shorter {
                    ceiling: Some(Duration::from_secs(1)),
                    ..Shorter::default()
                },
                stdin: None,
            },
        )
    })
    .unwrap_err();
    assert!(marker.exists(), "{error}");
    assert!(matches!(error, Error::Tool { command, why }
        if command.contains(" fetch ") && why.contains("ceiling of 1s (Network)")
            && why.contains("last sample saw") && why.contains("remote: retry later") && !why.contains("Receiving objects"),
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
                    .arg("--")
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

#[test]
fn a_slow_single_blob_fetch_survives_but_a_silent_origin_stalls() {
    const WINDOW: Duration = Duration::from_secs(4);
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("source");
    let work = dir.path().join("client");
    for repo in [&origin, &work] {
        std::fs::create_dir(repo).unwrap();
        git(repo, &["init", "-q", "-b", "main"]).unwrap();
    }
    let mut blob = vec![0; 416 * 1024];
    getrandom::fill(&mut blob).unwrap();
    std::fs::write(origin.join("blob"), &blob).unwrap();
    git(&origin, &["add", "blob"]).unwrap();
    git(
        &origin,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "blob",
        ],
    )
    .unwrap();
    git(&work, &["remote", "add", "origin", ORIGIN]).unwrap();

    // A local SSH substitute carries the real upload-pack protocol, including
    // negotiation on stdin. Pace the response within one object, allowing a
    // whole 64 KiB sideband packet to arrive comfortably inside each window.
    let relay = dir.path().join("relay");
    script(
        &relay,
        r#"exec perl -e '
        open my $pack, "-|", "git", "upload-pack", $ENV{SOURCE} or die $!;
        my $sent = 0;
        while (my $n = sysread $pack, my $buf, 1024) {
            select undef, undef, undef, .032;
            syswrite(STDOUT, $buf) == $n or die $!;
            $sent += $n;
            if ($ENV{PAUSE} && $sent >= 208 * 1024) {
                open my $flag, ">", $ENV{PAUSE} or die $!;
                close $flag;
                sleep 60;
            }
        }
        close $pack or die $!;
    '"#,
    );
    let paused = dir.path().join("paused");
    let fetch = |pause: &Path| {
        crate::git::fetch_with(&work, "refs/heads/main", &|args, class| {
            if class != Class::Network {
                return run_class(&work, args, class);
            }
            let out = crate::git::transfer(
                command(&work)?
                    .args(args)
                    .env("GIT_SSH_COMMAND", "\"$RELAY\"")
                    .env("GIT_SSH_VARIANT", "ssh")
                    .env("RELAY", &relay)
                    .env("SOURCE", &origin)
                    .env("PAUSE", pause),
                &shown(&work, args),
                Mode::Run {
                    class,
                    shorter: Shorter {
                        stall: Some(WINDOW),
                        ceiling: Some(Duration::from_secs(35)),
                        ..Shorter::default()
                    },
                    stdin: None,
                },
            )?;
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("Receiving objects:"),
                "{out:?}"
            );
            let kept = crate::git::transfer_stderr(&out.stderr);
            assert!(
                !kept.contains("objects:") && !kept.contains("remote: Total"),
                "{kept}"
            );
            Ok(out)
        })
    };
    let error = fetch(&paused).unwrap_err();
    assert!(paused.exists(), "{error}");
    assert!(
        error.to_string().contains("stall window of 4s (Network)"),
        "{error}"
    );
    let began = Instant::now();
    fetch(Path::new("")).unwrap();
    assert!(began.elapsed() >= 3 * WINDOW);
    assert_eq!(
        crate::git::bytes(&work, &["show", "FETCH_HEAD:blob"]).unwrap(),
        blob
    );
}

/// Isolate PATH in a fresh test process so all the public entry points run
/// against the same stand-in, without changing the other tests' Git.
fn with_git(test: &str, body: &str, run: impl FnOnce(&Path)) {
    if let Some(dir) = std::env::var_os("CM_TEST_GIT_FIXTURE") {
        run(Path::new(&dir));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    script(&dir.path().join("git"), body);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("CM_TEST_GIT_FIXTURE", dir.path())
        .env("LC_ALL", "de_DE.UTF-8")
        .env("GIT_SSH_COMMAND", "false")
        .env("PATH", path_with(dir.path()))
        .output()
        .unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{out:?}"
    );
}

#[test]
fn both_pushes_can_be_silent_past_the_network_stall_window() {
    with_git(
        "git::tests::bounded::both_pushes_can_be_silent_past_the_network_stall_window",
        r#"case " $* " in
    *" --progress "*) exit 7 ;;
    *" push --quiet --no-follow-tags origin "*"refs/heads/topic "*|*" push --porcelain --no-follow-tags origin "*"refs/heads/main "*)
        sleep 63
        printf 'remote: Counting objects: 1, done.\n' >&2
        exit 1 ;;
    *" ls-remote origin refs/heads/main "*) exec sleep 63 ;;
    *) exit 8 ;;
esac"#,
        |dir| {
            let head = crate::git::Oid::parse(&"1".repeat(40)).unwrap();
            std::thread::scope(|scope| {
                for main in [true, false] {
                    let head = &head;
                    scope.spawn(move || {
                        let began = Instant::now();
                        let error = if main {
                            crate::git::push_main(dir, head).map(drop).unwrap_err()
                        } else {
                            crate::git::push_to(dir, ORIGIN, ORIGIN, "topic", head, None).unwrap_err()
                        };
                        assert!(matches!(&error, Error::Tool { why, .. } if why == "remote: Counting objects: 1, done."), "{error}");
                        assert!(began.elapsed() > Duration::from_secs(60));
                    });
                }
                let error = remote_has(dir, "main").unwrap_err();
                assert!(
                    error.to_string().contains("stall window of 60s (Network)"),
                    "{error}"
                );
            });
        },
    );
}

#[test]
fn fetch_and_both_clones_preserve_diagnostics_after_progress() {
    with_git(
        "git::tests::bounded::fetch_and_both_clones_preserve_diagnostics_after_progress",
        r#"case " $* " in
    *" rev-parse --is-shallow-repository "*) echo false; exit 0 ;;
    *" -c fetch.unpackLimit=1 fetch --progress "*|*" clone --no-local --progress -- "*|*" clone --no-local --progress --no-checkout --config cm.pendingCheckout=true -- "*) ;;
    *) exit 8 ;;
esac
exec >&2
[ "$LC_ALL" = C ] || printf 'unexpected locale %s\n' "$LC_ALL"
printf 'Resolving deltas: 100%% (4/4), completed with 1 local object.\n'
printf 'Resolving deltas: 100%% (6/6), completed with 2 local objects.\n'
printf 'remote: Enumerating objects: 3, done.        \nremote: Counting objects:  33%% (1/3)        \r'
printf 'remote: Total 3 (delta 0), reused 0 (delta 0), pack-reused 0 (from 0)        \n'
printf 'Receiving objects:  66%% (2/3), 127.96 KiB | 11.00 KiB/s\rfatal: bad https://user@example.invalid/path\n'
printf 'remote: Total quota exceeded\nremote: Counting objects: 1 blocked by policy\nhook declined\n'
exit 1"#,
        |dir| {
            for error in [
                crate::git::fetch(dir, "main").unwrap_err(),
                crate::git::clone_into(&dir.join("loop"), ORIGIN).unwrap_err(),
                crate::worktree::clone_for_work(&dir.join("manual"), ORIGIN).unwrap_err(),
            ] {
                let Error::Tool { why, .. } = error else {
                    panic!("{error}")
                };
                let why = why.strip_prefix("exit status: 1: ").unwrap_or(&why);
                assert_eq!(
                    why,
                    "fatal: bad https://example.invalid/path\nremote: Total quota exceeded\nremote: Counting objects: 1 blocked by policy\nhook declined"
                );
            }
        },
    );
}

#[test]
fn stalled_fetch_and_both_clones_keep_redacted_diagnostics() {
    with_git(
        "git::tests::bounded::stalled_fetch_and_both_clones_keep_redacted_diagnostics",
        r#"case " $* " in
    *" rev-parse --is-shallow-repository "*) echo false; exit 0 ;;
esac
printf 'Receiving objects:  66%% (2/3)\rremote: retry later https://user@example.invalid/path\nhook declined\n' >&2
exec sleep 90"#,
        |dir| {
            std::thread::scope(|scope| {
                for op in ["fetch", "loop", "manual"] {
                    scope.spawn(move || {
                        let error = match op {
                            "fetch" => crate::git::fetch(dir, "main"),
                            "loop" => crate::git::clone_into(&dir.join(op), ORIGIN),
                            _ => crate::worktree::clone_for_work(&dir.join(op), ORIGIN),
                        }
                        .unwrap_err();
                        let why = error.to_string();
                        assert!(
                            why.contains("stall window of 60s (Network)")
                                && why.contains("last sample saw"),
                            "{why}"
                        );
                        assert!(
                            why.contains(
                                "remote: retry later https://example.invalid/path\nhook declined"
                            ),
                            "{why}"
                        );
                        assert!(
                            !why.contains("Receiving objects") && !why.contains("user@"),
                            "{why}"
                        );
                    });
                }
            });
        },
    );
}
