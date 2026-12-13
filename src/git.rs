//! The Git checks every registration makes: a file's bytes come from `git show
//! <commit>:<path>`, and only a commit the remote's main holds, fetched by its full name
//! and compared by id, is read.

use std::ffi::OsStr;
use std::fmt;
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Output;

use sha2::{Digest, Sha256};

use crate::api::types::FileBody;
use crate::error::Error;
use crate::spawn::{Class, Failure, Mode, Spec};

/// A full object id, 40 or 64 lowercase hex digits. Only parsing makes one, so no commit
/// cm hands to Git can be read as an option, a range or a name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Oid(String);

impl Oid {
    pub fn parse(text: &str) -> Result<Self, String> {
        let hex = text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        match hex && matches!(text.len(), 40 | 64) {
            true => Ok(Self(text.to_owned())),
            false => Err(format!("{text:?} is not a full object id")),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Oid {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        Self::parse(&text)
    }
}

impl From<Oid> for String {
    fn from(oid: Oid) -> Self {
        oid.0
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The variables that point Git at another repository, index, object store or history
/// than the one `-C` names (`git rev-parse --local-env-vars`, less the configuration
/// ones); the pathspec modes, which would change how a path is read; and those that
/// change the patch id's diff.
const REMOVED: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_LITERAL_PATHSPECS",
    "GIT_PAGER_IN_USE",
    "GIT_DIFF_OPTS",
    "GIT_EXTERNAL_DIFF",
    "GIT_ATTR_SOURCE",
];

/// A grafts file that cannot exist, since `/dev/null` is not a folder: Git reads no
/// grafts and prints no hint about them.
const NO_GRAFTS: &str = "/dev/null/grafts";

/// Git reads the repository `-C` names with its objects as stored (no replacement refs
/// or grafts) and checks the disk itself (no file-system monitor or untracked cache).
pub(crate) fn base_command(dir: &Path) -> Spec {
    let mut command = Spec::new("git");
    for name in REMOVED {
        command.env_remove(name);
    }
    command
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", NO_GRAFTS)
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ]);
    command
}

/// Keep an explicit SSH choice from the environment or Git's effective configuration.
/// On the default OpenSSH path, stop password, key passphrase and host-key questions.
pub fn command(dir: &Path) -> Result<Spec, Error> {
    let mut command = base_command(dir);
    if std::env::var_os("GIT_SSH_COMMAND").is_none() && std::env::var_os("GIT_SSH").is_none() {
        let args = ["config", "--get", "core.sshCommand"];
        let configured = command
            .clone()
            // GIT_CONFIG only overrides the config subcommand's file.
            .env_remove("GIT_CONFIG")
            .args(args)
            .start(&shown(dir, &args), Mode::run(Class::Local))?;
        match configured.status.code() {
            Some(0) => {}
            Some(1) if configured.stderr.is_empty() => {
                command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
            }
            _ => return Err(failed(dir, &args, stderr(&configured))),
        }
    }
    Ok(command)
}

/// Git reads the new destination's template configuration before opening the transport.
/// Leave its SSH choice to Git, since a lookup in the parent cannot see that config.
pub fn clone_command(parent: &Path) -> Spec {
    let mut command = base_command(parent);
    // Use Git's transport for local paths too, so attempts share no objects on disk.
    command.args(["clone", "--no-local", "--progress"]);
    command
}

fn shown(dir: &Path, args: &[&str]) -> String {
    format!("git -C {} {}", dir.display(), args.join(" "))
}

fn failed(dir: &Path, args: &[&str], why: String) -> Error {
    Error::Tool {
        command: shown(dir, args),
        why,
    }
}

fn run_class(dir: &Path, args: &[&str], class: Class) -> Result<Output, Error> {
    Ok(command(dir)?
        .args(args)
        .start(&shown(dir, args), Mode::run(class))?)
}

// Only origin fetches and clones request progress. Keep its vocabulary
// predictable, and apply the same filter even when Git never exits.
fn transfer(command: &mut Spec, shown: &str, mode: Mode<'_>) -> Result<Output, Error> {
    command
        .env("LC_ALL", "C")
        .start(shown, mode)
        .map_err(|failure| {
            if let Failure::TimedOut { stderr, .. } = &failure {
                let diagnostic = transfer_stderr(stderr);
                if !diagnostic.is_empty() {
                    return Error::Tool {
                        command: shown.to_owned(),
                        why: format!("{failure}\n{diagnostic}"),
                    };
                }
            }
            failure.into()
        })
}

pub fn run(dir: &Path, args: &[&str]) -> Result<Output, Error> {
    run_class(dir, args, Class::Local)
}

/// Git may print credentials supplied by a helper or an `insteadOf` rewrite, even
/// if the origin cm gave it had none. Keep the rest of the diagnostic intact.
pub(crate) fn stderr(out: &Output) -> String {
    let text = String::from_utf8_lossy(&out.stderr);
    redact_git_output(text.trim())
}

/// Git redraws a counter with CR. A diagnostic can start immediately after it,
/// before the next LF. Only strip complete progress records on transfers where
/// we requested them; hooks and servers can print arbitrary messages too.
fn transfer_stderr(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let kept = text
        .lines()
        .flat_map(|line| line.split('\r'))
        .filter(|line| !git_progress(line.trim_end()))
        .collect::<Vec<_>>()
        .join("\n");
    redact_git_output(kept.trim())
}

fn git_progress(line: &str) -> bool {
    let line = line.strip_prefix("remote: ").unwrap_or(line);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(mut total) = line.strip_prefix("Total ") {
        // Match the complete pack-objects summary, including its optional source count.
        for separator in [" (delta ", "), reused ", " (delta ", "), pack-reused "] {
            let Some((n, rest)) = total.split_once(separator) else {
                return false;
            };
            if !digits(n) {
                return false;
            }
            total = rest;
        }
        return digits(total)
            || total
                .strip_suffix(')')
                .and_then(|s| s.split_once(" (from "))
                .is_some_and(|(reused, sources)| digits(reused) && digits(sources));
    }
    let Some((stage, count)) = line.split_once(": ") else {
        return false;
    };
    if !matches!(
        stage,
        "Enumerating objects"
            | "Counting objects"
            | "Compressing objects"
            | "Receiving objects"
            | "Unpacking objects"
            | "Writing objects"
            | "Resolving deltas"
            | "Updating files"
            | "Checking out files"
            | "Filtering content"
            | "Checking connectivity"
            | "Checking objects"
            | "Updating the index"
    ) {
        return false;
    }
    let count = count.strip_suffix(", done.").unwrap_or(count).trim_start();
    let count = match count.split_once(", ") {
        Some((count, completion))
            if stage == "Resolving deltas"
                && let Some(local) = completion.strip_prefix("completed with ") =>
        {
            if local != "1 local object."
                && !local.strip_suffix(" local objects.").is_some_and(digits)
            {
                return false;
            }
            count
        }
        Some((count, rate)) => {
            let Some((size, speed)) = rate.split_once(" | ") else {
                return false;
            };
            let amount = |s: &str| {
                s.split_once(' ').is_some_and(|(value, unit)| {
                    value.split('.').all(digits)
                        && matches!(unit, "bytes" | "KiB" | "MiB" | "GiB" | "TiB")
                })
            };
            if !amount(size) || !speed.strip_suffix("/s").is_some_and(amount) {
                return false;
            }
            count
        }
        None => count,
    };
    if let Some((percent, fraction)) = count.split_once("% (") {
        return digits(percent)
            && fraction
                .strip_suffix(')')
                .and_then(|s| s.split_once('/'))
                .is_some_and(|(n, total)| digits(n) && digits(total));
    }
    digits(count.strip_suffix('%').unwrap_or(count))
}

fn redact_git_output(text: &str) -> String {
    let mut redacted = String::with_capacity(text.len());
    let mut copied = 0;
    for (separator, _) in text.match_indices("://") {
        let scheme = text[..separator]
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '-' | '.'))
            .next()
            .unwrap_or_default();
        let rest = &text[separator + "://".len()..];
        // Git can echo an HTTP URL whose extra slashes made the transport reject it.
        let rest = if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            rest.trim_start_matches('/')
        } else {
            rest
        };
        let authority = rest
            .split(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#'))
            .next()
            .unwrap_or_default();
        if let Some((userinfo, _)) = authority.rsplit_once('@') {
            let start = text.len() - rest.len();
            redacted.push_str(&text[copied..start]);
            copied = start + userinfo.len() + 1;
        }
    }
    redacted.push_str(&text[copied..]);
    redacted
}

/// A clone for one launch. Use Git's transport for local paths too, so attempts
/// share no objects on disk. The loop's Ctrl-C must let a confirmed start finish.
pub(crate) fn clone_into(dir: &Path, origin: &str) -> Result<(), Error> {
    let parent = dir
        .parent()
        .ok_or_else(|| Error::Input(format!("{} has no parent for a clone", dir.display())))?;
    std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    finish_clone(clone_command(parent).arg("--").arg(origin).arg(dir), dir)
}

pub(crate) fn finish_clone(command: &mut Spec, dir: &Path) -> Result<(), Error> {
    let shown = format!("git clone into {}", dir.display());
    let output = transfer(command, &shown, Mode::run(Class::Network))?;
    match output.status.success() {
        true => Ok(()),
        false => Err(Error::Tool {
            command: shown,
            why: format!("{}: {}", output.status, transfer_stderr(&output.stderr)),
        }),
    }
}

/// `git push origin` of `refspec` to `url`, a push URL cm read earlier, and to nowhere
/// else. For this push only, origin's push URLs are cleared and replaced by one random
/// placeholder, and one exact `insteadOf` maps the placeholder to `url`. Git rewrites by
/// the longest matching prefix, once, so the placeholder, which only a rule spelling it in
/// full could match, becomes `url` and `url` is not rewritten again. The remote stays
/// `origin`, so its hooks, `receivepack` and `proxy` apply.
///
/// The reset and the placeholder are the command's last `-c` options: Git applies those
/// after the caller's `GIT_CONFIG_COUNT` and `GIT_CONFIG_PARAMETERS` (a `git -c` above cm),
/// so no inherited `pushurl` comes after them. The placeholder is random and no secret.
/// The rule that names `url`, which may carry a credential, is in the environment and on no
/// command line. A failure prints `shown`, the URL without credentials.
pub(crate) fn push_to(
    dir: &Path,
    url: &str,
    shown: &str,
    branch: &str,
    head: &Oid,
    start: Option<&Oid>,
) -> Result<(), Error> {
    let name = crate::id::Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let placeholder = format!("cm-push-{name}");
    let first: usize = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let refspec = format!("{head}:refs/heads/{branch}");
    let reporting = if start.is_some() {
        "--porcelain"
    } else {
        "--quiet"
    };
    let said = ["push", reporting, "--no-follow-tags", shown, &refspec];
    let mut push = command(dir)?;
    let hooks = start
        .map(|start| guard_push(dir, &mut push, start))
        .transpose()?;
    let output = push
        .env("GIT_CONFIG_COUNT", (first + 1).to_string())
        .env(
            format!("GIT_CONFIG_KEY_{first}"),
            format!("url.{url}.insteadOf"),
        )
        .env(format!("GIT_CONFIG_VALUE_{first}"), &placeholder)
        .args(["-c", "remote.origin.pushurl=", "-c"])
        .arg(format!("remote.origin.pushurl={placeholder}"))
        .args(["push", reporting, "--no-follow-tags", "origin", &refspec])
        .start(&self::shown(dir, &said), Mode::run(Class::Push));
    if let Some(hooks) = hooks {
        let path = hooks.path().to_owned();
        if let Err(error) = hooks.close() {
            eprintln!("cm: could not remove {}: {error}", path.display());
        }
    }
    let out = output?;
    if !out.status.success() {
        let mut why = stderr(&out);
        if start.is_some()
            && let Some(status) = out.stdout.split(|b| *b == b'\n').find_map(|line| {
                let status = line.strip_prefix(b"!\t")?;
                let tab = status.iter().position(|b| *b == b'\t')?;
                Some(String::from_utf8_lossy(&status[tab + 1..]))
            })
        {
            why.push('\n');
            why.push_str(&redact_git_output(&status));
        }
        return Err(failed(dir, &said, why));
    }
    // Git omits up-to-date refs from the hook's input. A no-op is only
    // expected when the worker is reporting the same head it started with.
    if let Some(start) = start
        && start != head
        && out
            .stdout
            .split(|b| *b == b'\n')
            .any(|line| line.starts_with(b"=\t"))
    {
        return Err(Error::Input(format!(
            "origin's {branch} moved from {start} to {head} during the merge claim"
        )));
    }
    Ok(())
}

/// Check the ref advertised to this push and let Git enforce the fast-forward and
/// reject any move after the advertisement. Preserve the repository's own hook.
fn guard_push(dir: &Path, push: &mut Spec, start: &Oid) -> Result<tempfile::TempDir, Error> {
    let original = bytes(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "hooks/pre-push",
        ],
    )?;
    let original = OsStr::from_bytes(original.strip_suffix(b"\n").unwrap_or(&original));
    let hooks = tempfile::Builder::new()
        .prefix("cm-push-hooks-")
        .tempdir()
        .map_err(|e| Error::io(&std::env::temp_dir(), e))?;
    let hook = hooks.path().join("pre-push");
    std::fs::write(&hook, GUARD_PUSH).map_err(|e| Error::io(&hook, e))?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| Error::io(&hook, e))?;
    push.env("CM_PUSH_HOOKS", hooks.path())
        .env("CM_PUSH_ORIGINAL_HOOK", original)
        .env("CM_PUSH_EXPECTED", start.as_str())
        .arg("--config-env=core.hooksPath=CM_PUSH_HOOKS");
    Ok(hooks)
}

// This push has one explicit refspec and disables tag following. Git gives the hook
// that ref's proposed update, or empty input when there is no update to send.
const GUARD_PUSH: &str = r#"#!/bin/sh
set -eu
update=$(cat)
if [ -n "$update" ]; then
    read -r local_ref local_oid remote_ref remote_oid <<EOF
$update
EOF
    if [ "$remote_oid" != "$CM_PUSH_EXPECTED" ]; then
        printf "origin's %s moved from %s to %s during the merge claim\n" \
            "${remote_ref#refs/heads/}" "$CM_PUSH_EXPECTED" "$remote_oid" >&2
        exit 1
    fi
fi
if [ -x "$CM_PUSH_ORIGINAL_HOOK" ]; then
    if [ -n "$update" ]; then
        printf '%s\n' "$update" | "$CM_PUSH_ORIGINAL_HOOK" "$@"
    else
        exec "$CM_PUSH_ORIGINAL_HOOK" "$@" </dev/null
    fi
fi
"#;

/// How Git answered a push to main that it did not fail outright.
pub enum Pushed {
    Landed,
    /// Git refused it as no fast-forward of main (`[rejected]`): main moved, nothing was sent.
    Moved,
}

/// `git push origin <commit>:refs/heads/main`, without force or tags. Any failure but Git's
/// own `[rejected]` is an error, since the push may have landed.
pub fn push_main(dir: &Path, commit: &Oid) -> Result<Pushed, Error> {
    let to = format!("{commit}:refs/heads/main");
    let args = ["push", "--porcelain", "--no-follow-tags", "origin", &to];
    let out = run_class(dir, &args, Class::Push)?;
    let rejected = String::from_utf8_lossy(&out.stdout).lines().any(|line| {
        matches!(line.split('\t').collect::<Vec<_>>()[..],
            ["!", _, said] if said.starts_with("[rejected] "))
    });
    match (out.status.success(), rejected) {
        (true, _) => Ok(Pushed::Landed),
        (false, true) => Ok(Pushed::Moved),
        (false, false) => Err(failed(dir, &args, stderr(&out))),
    }
}

/// The oldest Git whose empty `remote.<name>.pushurl` clears the list before it, which
/// [`push_to`] relies on. Git 2.45 and older append it as one more URL, and push to every
/// earlier one first.
const RESETS_PUSH_URLS: (u32, u32) = (2, 46);

/// `major.minor` of `git --version`'s answer (`git version 2.46.0`, `git version 2.39.5
/// (Apple Git-154)`, `git version 2.46.0.windows.1`).
fn version(said: &str) -> Option<(u32, u32)> {
    let mut parts = said.strip_prefix("git version ")?.split(['.', ' ']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Refuses, before anything is written or pushed, when this Git is too old for
/// [`push_to`]'s reset.
pub fn resets_push_urls(dir: &Path) -> Result<(), Error> {
    new_enough(&git(dir, &["--version"])?)
}

/// Whether `said`, `git --version`'s answer, names a Git that [`push_to`] can use.
fn new_enough(said: &str) -> Result<(), Error> {
    let (major, minor) = RESETS_PUSH_URLS;
    match version(said) {
        Some(found) if found >= RESETS_PUSH_URLS => Ok(()),
        Some(_) => Err(Error::Input(format!(
            "a pull-request card's push needs Git {major}.{minor} or newer, and this is {said:?}: older Git keeps origin's other push URLs and pushes to them too"
        ))),
        None => Err(Error::Input(format!(
            "{said:?} names no Git version: a pull-request card's push needs Git {major}.{minor} or newer"
        ))),
    }
}

/// `git -C <dir> <args>`, its standard output's bytes when it exits 0.
pub fn bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
    checked_bytes(dir, args, run(dir, args)?)
}

fn checked_bytes(dir: &Path, args: &[&str], out: Output) -> Result<Vec<u8>, Error> {
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(failed(dir, args, stderr(&out))),
    }
}

/// `git -C <dir> <args>`, its standard output when it exits 0: UTF-8, or an error that
/// says it is not, and one final newline taken off.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, Error> {
    checked_text(dir, args, run(dir, args)?)
}

fn checked_text(dir: &Path, args: &[&str], out: Output) -> Result<String, Error> {
    let mut text = String::from_utf8(checked_bytes(dir, args, out)?)
        .map_err(|_| failed(dir, args, "its output is not UTF-8".to_owned()))?;
    if text.ends_with('\n') {
        text.pop();
    }
    Ok(text)
}

/// Whether `git -C <dir> <args>` exits 0; 1 is no; anything else is an error.
pub fn holds(dir: &Path, args: &[&str]) -> Result<bool, Error> {
    let out = run(dir, args)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(failed(dir, args, stderr(&out))),
    }
}

/// The one way a path is given to a command that reads a pathspec: as written, with no
/// magic and no glob.
pub fn literal(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
    let mut all = vec!["--literal-pathspecs"];
    all.extend_from_slice(args);
    bytes(dir, &all)
}

/// The one way cm asks whether Git ignores `path` as a folder. `check-ignore` takes no
/// literal pathspecs, so the path starts with `./`, which no magic does.
pub fn ignored(dir: &Path, path: &str) -> Result<bool, Error> {
    holds(dir, &["check-ignore", "-q", "--", &format!("./{path}/")])
}

/// `dir` is a checkout's top, its own or a linked worktree's: inside a work tree, and not a
/// folder inside one, where Git would act on the checkout above. A Git folder or a bare
/// repository is in no work tree, though its prefix is empty too.
pub fn top(dir: &Path) -> Result<(), Error> {
    let said = git(
        dir,
        &["rev-parse", "--is-inside-work-tree", "--show-prefix"],
    )?;
    match said.split_once('\n') {
        Some(("true", "")) => Ok(()),
        Some(("true", prefix)) => Err(Error::Input(format!(
            "{} is the folder {prefix} inside a checkout: give a checkout's top",
            dir.display()
        ))),
        Some(_) | None => Err(Error::Input(format!(
            "{} is in no work tree (a Git folder or a bare repository): give a checkout's top",
            dir.display()
        ))),
    }
}

/// The commit `at` names in `dir`, by its full id.
pub fn commit(dir: &Path, at: &str) -> Result<Oid, Error> {
    let none = || Error::Input(format!("{at} names no commit in {}", dir.display()));
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &format!("{at}^{{commit}}"),
    ];
    let out = run(dir, &args)?;
    let resolved = checked_text(dir, &args, out).map_err(|_| none())?;
    Oid::parse(&resolved).map_err(|_| none())
}

/// `HEAD`'s commit.
pub fn head(dir: &Path) -> Result<Oid, Error> {
    commit(dir, "HEAD")
}

fn run_fetch(dir: &Path, args: &[&str], class: Class) -> Result<Output, Error> {
    if class == Class::Network {
        transfer(
            command(dir)?.args(args),
            &shown(dir, args),
            Mode::run(class),
        )
    } else {
        run_class(dir, args, class)
    }
}

/// The one fetch cm makes: `what` from `origin`, with no tags and no submodules, a shallow
/// clone made whole. A clone still shallow after it is refused: its origin's history is
/// cut too, and every history answer must come from a complete clone.
pub fn fetch(dir: &Path, what: &str) -> Result<(), Error> {
    fetch_with(dir, what, &|args, class| run_fetch(dir, args, class))
}

fn fetch_with(
    dir: &Path,
    what: &str,
    run: &impl Fn(&[&str], Class) -> Result<Output, Error>,
) -> Result<(), Error> {
    let shallow = || -> Result<bool, Error> {
        let args = ["rev-parse", "--is-shallow-repository"];
        Ok(checked_text(dir, &args, run(&args, Class::Local)?)? == "true")
    };
    // index-pack reports bytes even in the middle of one large object.
    // unpack-objects, Git's default for small fetches, can stay silent.
    let mut args = vec![
        "-c",
        "fetch.unpackLimit=1",
        "fetch",
        "--progress",
        "--no-tags",
        "--no-recurse-submodules",
    ];
    if shallow()? {
        args.push("--unshallow");
    }
    args.extend(["origin", what]);
    let out = run(&args, Class::Network)?;
    if !out.status.success() {
        return Err(failed(dir, &args, transfer_stderr(&out.stderr)));
    }
    match shallow()? {
        false => Ok(()),
        true => Err(Error::Input(format!(
            "{} is still shallow after fetching from origin, whose own history is cut: cm reads history only from a complete clone",
            dir.display()
        ))),
    }
}

/// Fetch a branch of origin into a private ref. Read that exact ref and clean it up
/// even if Git failed after writing it. Keep the earliest failure.
pub fn remote_tip(dir: &Path, branch: &str) -> Result<Oid, Error> {
    remote_tip_with(dir, branch, |args, class| run_fetch(dir, args, class))
}

fn remote_tip_with(
    dir: &Path,
    branch: &str,
    run: impl Fn(&[&str], Class) -> Result<Output, Error>,
) -> Result<Oid, Error> {
    let name = crate::id::Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let own = format!("refs/cm/tip/{name}");
    let read = fetch_with(dir, &format!("+refs/heads/{branch}:{own}"), &run).and_then(|()| {
        let args = ["show-ref", "--verify", "--hash", &own];
        let out = run(&args, Class::Local)?;
        let none = || {
            Error::Input(format!(
                "the fetch of origin's {branch} brought no commit: origin may be a shallow repository this complete clone cannot take history from; clone origin afresh"
            ))
        };
        let text = checked_text(dir, &args, out).map_err(|_| none())?;
        Oid::parse(&text).map_err(|_| none())
    });
    let args = ["update-ref", "-d", &own];
    let removed = run(&args, Class::Local).and_then(|out| checked_bytes(dir, &args, out));
    match (read, removed) {
        (Err(first), Err(cleanup)) => {
            eprintln!("cm: could not remove private fetch ref: {cleanup}");
            Err(first)
        }
        (Err(error), Ok(_)) | (Ok(_), Err(error)) => Err(error),
        (Ok(commit), Ok(_)) => Ok(commit),
    }
}

/// The remote main's tip, by object id, fetched now. The only way cm learns it.
pub fn main_tip(dir: &Path) -> Result<Oid, Error> {
    remote_tip(dir, "main")
}

/// Whether `origin` has the branch: `ls-remote` read for that full name exactly.
pub fn remote_has(dir: &Path, branch: &str) -> Result<bool, Error> {
    let full = format!("refs/heads/{branch}");
    let args = ["ls-remote", "origin", &full];
    let listed = checked_text(dir, &args, run_class(dir, &args, Class::Network)?)?;
    Ok(listed
        .lines()
        .any(|line| line.split_once('\t').is_some_and(|(_, name)| name == full)))
}

/// Whether `older` is `newer` or one of its ancestors.
pub fn ancestor(dir: &Path, older: &Oid, newer: &Oid) -> Result<bool, Error> {
    holds(
        dir,
        &[
            "merge-base",
            "--is-ancestor",
            older.as_str(),
            newer.as_str(),
        ],
    )
}

/// The best common ancestor of two commits.
pub fn merge_base(dir: &Path, one: &Oid, other: &Oid) -> Result<Oid, Error> {
    let base = git(dir, &["merge-base", one.as_str(), other.as_str()])?;
    Oid::parse(&base).map_err(|why| failed(dir, &["merge-base"], why))
}

/// The commit `at` names, once the remote's main holds it: fetched first, then resolved,
/// then judged by two ids. The only way cm says "published".
pub fn published(dir: &Path, at: &str) -> Result<Oid, Error> {
    let tip = main_tip(dir)?;
    let commit = commit(dir, at)?;
    match ancestor(dir, &commit, &tip)? {
        true => Ok(commit),
        false => Err(Error::Input(format!(
            "{commit} is not on origin/main: push it first, and register only what main holds"
        ))),
    }
}

/// The checkout a file is in, and the file's path from its root.
pub fn locate(file: &Path) -> Result<(PathBuf, String), Error> {
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(Error::Input(format!(
            "{} names no UTF-8 file",
            file.display()
        )))?;
    let parent = match file.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        Some(_) | None => PathBuf::from("."),
    };
    let root = PathBuf::from(git(&parent, &["rev-parse", "--show-toplevel"])?);
    let prefix = git(&parent, &["rev-parse", "--show-prefix"])?;
    Ok((root, format!("{prefix}{name}")))
}

/// The SHA-256 of `bytes`, in lowercase hex.
pub fn sha256(bytes: &[u8]) -> String {
    crate::hex(&Sha256::digest(bytes))
}

/// The revision of `path` that `commit` holds in the checkout at `root`, as the API
/// registers it: one tree entry, a regular file, read by its id. A folder, a symlink or a
/// submodule there is refused. The caller has checked the commit is on `origin/main`.
pub fn revision(root: &Path, path: &str, commit: &Oid) -> Result<FileBody, Error> {
    let missing = || Error::Input(format!("{commit} holds no file {path}"));
    let listed = literal(
        root,
        &["ls-tree", "-z", "--full-tree", commit.as_str(), "--", path],
    )
    .map_err(|_| missing())?;
    let entries: Vec<&[u8]> = listed
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .collect();
    let id = match entries.as_slice() {
        [entry] => match std::str::from_utf8(entry)
            .ok()
            .and_then(|e| e.split_once('\t'))
        {
            Some((meta, name)) if name == path => match meta.split(' ').collect::<Vec<_>>()[..] {
                ["100644" | "100755", "blob", id] => id.to_owned(),
                _ => return Err(missing()),
            },
            Some(_) | None => return Err(missing()),
        },
        _ => return Err(missing()),
    };
    let blob = bytes(root, &["cat-file", "blob", &id]).map_err(|_| missing())?;
    let text = String::from_utf8(blob)
        .map_err(|_| Error::Input(format!("{path} at {commit} is not UTF-8")))?;
    Ok(FileBody {
        commit: commit.to_string(),
        hash: sha256(text.as_bytes()),
        path: path.to_owned(),
        text,
    })
}

/// The commit of `head`'s history that last changed `path`, by plumbing that reads no
/// `log.*` setting. The only way cm names it.
pub fn last_change(root: &Path, head: &Oid, path: &str) -> Result<Oid, Error> {
    let changed = literal(root, &["rev-list", "-1", head.as_str(), "--", path])?;
    let changed = String::from_utf8_lossy(&changed);
    match changed.trim_end_matches('\n') {
        "" => Err(Error::Input(format!("{path} was never committed"))),
        id => Oid::parse(id).map_err(|why| failed(root, &["rev-list"], why)),
    }
}

/// A file named on the command line, read at `at` once `origin/main` holds that commit.
pub fn registered(file: &Path, at: &str) -> Result<FileBody, Error> {
    let (root, path) = locate(file)?;
    let commit = published(&root, at)?;
    revision(&root, &path, &commit)
}

#[cfg(test)]
pub mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::{Command, ExitStatus, Output};

    use super::{Oid, commit, git, last_change, new_enough, registered, revision, stderr, version};

    #[test]
    fn git_stderr_strips_url_userinfo_and_keeps_paths_and_diagnostics() {
        let output = Output {
            status: ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: b"fatal: 'https://user:pass@[::1]/path@rev' refused; \
                'http://user%40name@host?arg=@value' unavailable\n\
                warning: 'file:///dir@rev' and 'http://host/#@ref' are unchanged\n\
                fatal: unable to access 'HTTP:////user@host/project.git/': URL rejected\n"
                .to_vec(),
        };
        assert_eq!(
            stderr(&output),
            "fatal: 'https://[::1]/path@rev' refused; 'http://host?arg=@value' unavailable\n\
             warning: 'file:///dir@rev' and 'http://host/#@ref' are unchanged\n\
             fatal: unable to access 'HTTP:////host/project.git/': URL rejected"
        );
    }

    mod bounded;

    /// A repository with a bare `origin`, one file committed and pushed, and one commit
    /// that is not pushed. Returns the checkout and the two commits.
    pub fn repository(dir: &Path) -> (std::path::PathBuf, String, String) {
        let origin = dir.join("origin.git");
        let work = dir.join("work");
        let sh = |cwd: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .current_dir(cwd)
                .args(args)
                .status()
                .unwrap();
            assert!(ok.success(), "git {args:?}");
        };
        std::fs::create_dir_all(&work).unwrap();
        sh(dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        sh(&work, &["init", "-q", "-b", "main"]);
        sh(&work, &["config", "user.email", "t@example.invalid"]);
        sh(&work, &["config", "user.name", "t"]);
        sh(
            &work,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        std::fs::create_dir_all(work.join("cards")).unwrap();
        std::fs::write(work.join("cards/card-1.md"), "one\n").unwrap();
        sh(&work, &["add", "."]);
        sh(&work, &["commit", "-q", "-m", "one"]);
        sh(&work, &["push", "-q", "origin", "main"]);
        let pushed = git(&work, &["rev-parse", "HEAD"]).unwrap();
        std::fs::write(work.join("cards/card-1.md"), "two\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "two"]);
        let local = git(&work, &["rev-parse", "HEAD"]).unwrap();
        (work, pushed, local)
    }

    #[test]
    fn only_a_regular_file_is_read_and_the_last_change_is_of_the_path_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let (work, _, _) = repository(dir.path());
        let sh = |args: &[&str]| git(&work, args).unwrap();
        std::fs::create_dir_all(work.join("rules")).unwrap();
        std::fs::write(work.join("rules/[a].md"), "bracketed\n").unwrap();
        std::os::unix::fs::symlink("card-1.md", work.join("cards/link")).unwrap();
        std::fs::create_dir_all(work.join("cards/sub")).unwrap();
        std::fs::write(work.join("cards/sub/x.md"), "x\n").unwrap();
        sh(&["add", "--all"]);
        sh(&["commit", "-q", "-m", "bracketed"]);
        let bracketed = sh(&["rev-parse", "HEAD"]);
        std::fs::write(work.join("rules/a.md"), "plain\n").unwrap();
        sh(&["add", "--all"]);
        sh(&["commit", "-q", "-m", "plain"]);
        let head = Oid::parse(&sh(&["rev-parse", "HEAD"])).unwrap();
        assert_eq!(
            last_change(&work, &head, "rules/[a].md").unwrap().as_str(),
            bracketed
        );
        for path in ["cards/sub", "cards/link", "cards", "cards/sub/"] {
            assert!(revision(&work, path, &head).is_err(), "{path}");
        }
        assert_eq!(
            revision(&work, "cards/sub/x.md", &head).unwrap().text,
            "x\n"
        );
    }

    #[test]
    fn a_file_is_read_at_a_commit_on_origin_main() {
        let dir = tempfile::tempdir().unwrap();
        let (work, pushed, local) = repository(dir.path());
        let body = registered(&work.join("cards/card-1.md"), &pushed).unwrap();
        assert_eq!(
            (body.path.as_str(), body.text.as_str()),
            ("cards/card-1.md", "one\n")
        );
        assert_eq!(body.commit, pushed);
        let refused = registered(&work.join("cards/card-1.md"), "--all").unwrap_err();
        assert!(refused.to_string().contains("names no commit"), "{refused}");
        assert_eq!(body.hash, super::sha256(b"one\n"));
        let refused = registered(&work.join("cards/card-1.md"), &local).unwrap_err();
        assert!(
            refused.to_string().contains("not on origin/main"),
            "{refused}"
        );
        assert!(registered(&work.join("cards/card-1.md"), "no-such-ref").is_err());
    }

    /// Cell Ar3: a path that starts with `:` is a file's name, not pathspec magic.
    #[test]
    fn a_registered_path_that_starts_with_a_colon_is_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let (work, _, _) = repository(dir.path());
        std::fs::write(work.join("Cargo.toml"), "plain\n").unwrap();
        std::fs::write(work.join(":Cargo.toml"), "colon\n").unwrap();
        git(&work, &["add", "--all"]).unwrap();
        git(&work, &["commit", "-q", "-m", "colon"]).unwrap();
        let head = Oid::parse(&git(&work, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        assert_eq!(
            revision(&work, ":Cargo.toml", &head).unwrap().text,
            "colon\n"
        );
    }

    /// Cell Ar6: revision syntax that is not one commit names none.
    #[test]
    fn a_negated_revision_names_no_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (work, _, _) = repository(dir.path());
        let refused = commit(&work, "^HEAD").unwrap_err().to_string();
        assert!(refused.contains("names no commit"), "{refused}");
    }

    #[test]
    fn only_a_full_lowercase_id_is_an_oid() {
        for bad in [
            "",
            "-x",
            "^0123456789abcdef0123456789abcdef01234567",
            "ABCDEF0123456789abcdef0123456789abcdef01",
            "0123456789abcdef",
        ] {
            assert!(Oid::parse(bad).is_err(), "{bad:?}");
        }
        assert!(Oid::parse("0123456789abcdef0123456789abcdef01234567").is_ok());
        assert!(Oid::parse(&"a".repeat(64)).is_ok());
    }

    #[test]
    fn git_versions_read_as_major_and_minor() {
        for (said, want) in [
            ("git version 2.46.0", Some((2, 46))),
            ("git version 2.45.2", Some((2, 45))),
            ("git version 2.39.5 (Apple Git-154)", Some((2, 39))),
            ("git version 2.46.0.windows.1", Some((2, 46))),
            ("git version 3.0", Some((3, 0))),
            ("git version 2", None),
            ("hub version 2.46.0", None),
        ] {
            assert_eq!(version(said), want, "{said}");
        }
        for (said, ok) in [
            ("git version 2.46.0", true),
            ("git version 2.56.1", true),
            ("git version 3.0.0", true),
            ("git version 2.45.2", false),
            ("git version 2.39.5 (Apple Git-154)", false),
            ("git version 1.99.0", false),
            ("not git", false),
        ] {
            assert_eq!(new_enough(said).is_ok(), ok, "{said}");
        }
    }
}
