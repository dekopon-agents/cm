//! The Git checks every registration makes: a file's bytes come from `git show
//! <commit>:<path>`, and only a commit the remote's main holds, fetched by its full name
//! and compared by id, is read.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::{Deserialize, Serialize};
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
/// Only a `Class::Network` command opens a connection, so only it asks Git for the choice.
pub(crate) fn command(dir: &Path, class: Class) -> Result<Spec, Error> {
    let mut command = base_command(dir);
    if class == Class::Network
        && std::env::var_os("GIT_SSH_COMMAND").is_none()
        && std::env::var_os("GIT_SSH").is_none()
    {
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
pub fn clone_command(parent: &Path, reference: Option<&Path>) -> Spec {
    let mut command = base_command(parent);
    // Use Git's transport for local paths too, so attempts share no objects on disk.
    command.args(["clone", "--no-local"]);
    borrow(&mut command, reference);
    command.arg("--");
    command
}

/// Take the objects `reference` holds from there instead of the origin, then copy them in,
/// so the clone does not need it afterwards. Git clones plainly if it cannot use that path.
pub(crate) fn borrow(clone: &mut Spec, reference: Option<&Path>) {
    if let Some(reference) = reference {
        clone
            .arg("--reference-if-able")
            .arg(reference)
            .arg("--dissociate");
    }
}

/// The settings' `[references]`: by origin, a repository on this machine that a clone of
/// that origin can borrow objects from.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct References(BTreeMap<String, PathBuf>);

impl References {
    pub(crate) fn insert(&mut self, origin: &str, path: &Path) {
        self.0.insert(origin.to_owned(), path.to_owned());
    }

    pub(crate) fn of(&self, origin: &str) -> Option<&Path> {
        self.0.get(origin).map(PathBuf::as_path)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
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
    Ok(command(dir, class)?
        .args(args)
        .start(&shown(dir, args), Mode::run(class))?)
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

/// `text` with no user, query or fragment in its URLs, and no query in its paths. `gh` prints
/// the whole address of a download that broke off, and with `DEBUG` set the path it asked for:
/// the query is signed, and whoever has it can fetch the file.
pub(crate) fn unsigned(text: &str) -> String {
    let text = redact_git_output(text);
    // Only what no URL holds ends one: a bracket or a quote after a query goes with it.
    let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>' | '`');
    let mut kept = String::with_capacity(text.len());
    for word in text.split_inclusive(ends) {
        let bare = word.trim_end_matches(ends);
        kept.push_str(&bare[..signed_from(bare).unwrap_or(bare.len())]);
        kept.push_str(&word[bare.len()..]);
    }
    kept
}

/// Where the query of the URL or path in `word` begins, or a URL's fragment. A `#` with no
/// `://` before it stays: `acme/widget#12` names a pull request.
fn signed_from(word: &str) -> Option<usize> {
    let after = |start: &str, end: char| {
        let from = word.find(start)?;
        Some(from + word[from..].find(end)?)
    };
    after("/", '?').into_iter().chain(after("://", '#')).min()
}

/// A clone for one launch. Use Git's transport for local paths too, so attempts
/// share no objects on disk. The loop's Ctrl-C must let a confirmed start finish.
pub(crate) fn clone_into(dir: &Path, origin: &str, reference: Option<&Path>) -> Result<(), Error> {
    let parent = dir
        .parent()
        .ok_or_else(|| Error::Input(format!("{} has no parent for a clone", dir.display())))?;
    std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    let shown = format!("git clone into {}", dir.display());
    let output = clone_command(parent, reference)
        .arg(origin)
        .arg(dir)
        .start(
            &shown,
            Mode::Run {
                class: Class::Network,
                shorter: clone_limit(),
                stdin: None,
            },
        )?;
    match output.status.success() {
        true => Ok(()),
        false => Err(Error::Tool {
            command: shown,
            why: format!("{}: {}", output.status, stderr(&output)),
        }),
    }
}

/// A clone for a claim already held: a failed first try costs the claim, so it gets a second,
/// plain one at the same path. `clear` removes what the first left there, or says why it
/// must not, which leaves the first failure standing.
pub(crate) fn clone_twice(
    dir: &Path,
    origin: &str,
    reference: Option<&Path>,
    clear: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    let Err(first) = clone_into(dir, origin, reference) else {
        return Ok(());
    };
    if let Err(error) = clear() {
        eprintln!("cm: not cloning again: {error}");
        return Err(first);
    }
    eprintln!("cm: {first}\ncm: cloning into {} once more", dir.display());
    clone_into(dir, origin, None)
}

/// Tests cannot wait out the network limit.
fn clone_limit() -> Option<Duration> {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CM_TEST_CLONE_LIMIT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Some(Duration::from_millis(ms));
    }
    None
}

/// The tip of `origin`'s default branch in a bare clone at `dir`, made on the first call and
/// fetched on every one. Each step can be run again, so a clone a stopped run left half made
/// is finished by the next.
pub(crate) fn bare_tip(dir: &Path, origin: &str) -> Result<Oid, Error> {
    const TIP: &str = "refs/cm/default";
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    git(dir, &["init", "--quiet", "--bare"])?;
    git(dir, &["config", "remote.origin.url", origin])?;
    fetch(dir, &format!("+HEAD:{TIP}"))?;
    commit(dir, TIP)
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
    let mut push = command(dir, Class::Network)?;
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
        .start(&self::shown(dir, &said), Mode::run(Class::Network));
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
    let out = run_class(dir, &args, Class::Network)?;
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

/// Query all the folders in one index walk. Without --exclude-standard,
/// --others includes ignored files, even below an ignored directory.
pub(crate) fn files_below(
    dir: &Path,
    selection: &str,
    folders: &[PathBuf],
) -> Result<Vec<PathBuf>, Error> {
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["ls-files", "-z", selection, "--"];
    for folder in folders {
        args.push(
            folder
                .strip_prefix(dir)
                .map_err(|e| Error::Input(e.to_string()))?
                .to_str()
                .ok_or_else(|| Error::Input(format!("{} is not UTF-8", folder.display())))?,
        );
    }
    Ok(literal(dir, &args)?
        .split(|byte| *byte == 0)
        .filter(|file| !file.is_empty())
        .map(|file| dir.join(OsStr::from_bytes(file)))
        .collect())
}

pub(crate) enum CleanError {
    /// The final clean ran out of time and its process group was stopped.
    Interrupted(Error),
    Other(Error),
}

impl From<Error> for CleanError {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

impl From<Failure> for CleanError {
    fn from(error: Failure) -> Self {
        match &error {
            Failure::TimedOut { cleanup, .. } if cleanup.is_empty() => {
                Self::Interrupted(error.into())
            }
            _ => Self::Other(error.into()),
        }
    }
}

/// A single -f protects a whole untracked checkout, but Git still visits
/// its contents if the outer index tracks a file there. Negate the checkout
/// and everything below it, including checkouts with a broken .git pointer.
/// The same protection covers nested records after their checkout is gone.
/// `rules` are the folders that hold a .gitignore, which stays too.
pub(crate) fn clean_ignored(
    dir: &Path,
    nested: &[PathBuf],
    records: &[PathBuf],
    rules: &[PathBuf],
    tracked: &BTreeSet<PathBuf>,
) -> Result<(), CleanError> {
    let mut paths = std::collections::BTreeSet::new();
    // Leave the top-level .cm open for ignored scratch files.
    let top = dir.join(".cm");
    let records = records.iter().filter(|path| **path != top);
    // A scratch checkout's index knows nothing about edits tracked above it.
    let files = tracked.iter().filter(|file| file.starts_with(dir));
    let trees = nested
        .iter()
        .chain(records)
        .chain(files)
        .map(|path| (path, true));
    let rules = rules.iter().map(|dir| (dir, false));
    for (kept, whole) in trees.chain(rules) {
        let relative = kept
            .strip_prefix(dir)
            .map_err(|e| Error::Input(e.to_string()))?;
        for path in relative.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            // Apply whole-directory exclusions last. Opening a descendant
            // for its .gitignore would otherwise expose records beside it.
            paths.insert((whole && path == relative, path));
        }
    }
    let mut patterns = Vec::new();
    let mut opened = std::collections::BTreeSet::new();
    for (whole, path) in paths {
        let name = path
            .to_str()
            .ok_or_else(|| Error::Input(format!("kept path {} is not UTF-8", path.display())))?;
        let literal = name
            .replace('\\', "\\\\")
            .replace('*', "\\*")
            .replace('?', "\\?")
            .replace('[', "\\[");
        // A trailing slash would leave ancestor-tracked files unprotected.
        patterns.push(format!("!/{literal}"));
        if whole {
            patterns.push(format!("!/{literal}/**"));
        } else if !path
            .iter()
            .next()
            .is_some_and(|root| root.eq_ignore_ascii_case(".cm"))
            // Parents come first, and an opened one ignores all its children.
            && (path.parent().is_some_and(|parent| opened.contains(parent))
                || holds(
                    dir,
                    &[
                        "check-ignore",
                        "-q",
                        "--no-index",
                        "--",
                        &format!("./{name}"),
                    ],
                )?)
        {
            opened.insert(path);
            // Git cannot re-include a child of an ignored directory. Open
            // that directory but keep its other children ignored. No trailing
            // slash on the probe: "dir/*" need not ignore dir itself.
            patterns.push(format!("/{literal}/*"));
        }
    }
    let mut args = vec!["clean", "-dfqX", "-e", "!/.cm/", "-e", "!/.cm/*"];
    for pattern in &patterns {
        args.extend(["-e", pattern]);
    }
    // An ignored .gitignore can be all that makes untracked work visible to
    // the next sweep and to a retry. Last, so no pattern above overrides it.
    // Below an ignored folder it needs the folder opened, as `rules` are above.
    args.extend(["-e", "!.gitignore"]);
    let out = command(dir, Class::Local)?.args(&args).start(
        &shown(dir, &args),
        Mode::Run {
            class: Class::Local,
            shorter: clean_limit(),
            stdin: None,
        },
    )?;
    checked_bytes(dir, &args, out)?;
    Ok(())
}

/// Only the debug build lets the cleanup tests shorten the final clean.
fn clean_limit() -> Option<Duration> {
    #[cfg(debug_assertions)]
    if std::env::var_os("CM_TEST_SHORT_CLEAN").is_some() {
        return Some(Duration::from_secs(1));
    }
    None
}

/// Whether Git ignores a folder. `check-ignore` takes no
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

enum Fetch {
    Ordinary,
    /// Leave the shared checkout's tracking refs and FETCH_HEAD alone.
    Cards,
    /// A comparison reads just one tree and must not deepen a shallow checkout.
    Compare,
}

/// The one fetch cm makes: `what` from `origin`, with no tags and no submodules, a shallow
/// clone made whole. A clone still shallow after it is refused: its origin's history is
/// cut too, and every history answer must come from a complete clone.
pub fn fetch(dir: &Path, what: &str) -> Result<(), Error> {
    fetch_with(dir, what, Fetch::Ordinary, &|args, class| {
        run_class(dir, args, class)
    })
}

fn fetch_with(
    dir: &Path,
    what: &str,
    fetch: Fetch,
    run: &impl Fn(&[&str], Class) -> Result<Output, Error>,
) -> Result<(), Error> {
    let shallow = || -> Result<bool, Error> {
        let args = ["rev-parse", "--is-shallow-repository"];
        Ok(checked_text(dir, &args, run(&args, Class::Local)?)? == "true")
    };
    let mut args = vec!["fetch", "--quiet", "--no-tags", "--no-recurse-submodules"];
    if !matches!(fetch, Fetch::Ordinary) {
        args.extend([
            "--no-auto-maintenance",
            "--no-write-fetch-head",
            "--refmap=",
            "--no-prune",
        ]);
    }
    let history = !matches!(fetch, Fetch::Compare);
    if history && shallow()? {
        args.push("--unshallow");
    }
    args.extend(["origin", what]);
    checked_bytes(dir, &args, run(&args, Class::Network)?)?;
    match history && shallow()? {
        false => Ok(()),
        true => Err(Error::Input(format!(
            "{} is still shallow after fetching from origin, whose own history is cut: cm reads history only from a complete clone",
            dir.display()
        ))),
    }
}

/// The URL the checkout at `root` gives its origin, as written there, if it has one. Of
/// several, a fetch uses the first.
pub(crate) fn origin(root: &Path) -> Result<Option<String>, Error> {
    let args = ["config", "--get-all", "remote.origin.url"];
    let out = run(root, &args)?;
    if out.status.code() == Some(1) {
        return Ok(None);
    }
    let urls = checked_text(root, &args, out)?;
    Ok(urls.lines().next().map(str::to_owned))
}

/// Fetch the commit `pin` names from origin if the checkout at `root` lacks it. People and other
/// workers use that checkout, so no ref, file or `FETCH_HEAD` changes and no maintenance starts.
pub(crate) fn fetch_pinned(root: &Path, pin: &crate::api::types::Pin) -> Result<(), Error> {
    let commit = pin_commit(pin)?;
    if holds(root, &["cat-file", "-e", commit.as_str()])? {
        return Ok(());
    }
    let args = [
        "fetch",
        "--quiet",
        "--no-auto-maintenance",
        "--no-tags",
        "--no-recurse-submodules",
        "--no-write-fetch-head",
        "--refmap=",
        "origin",
        commit.as_str(),
    ];
    checked_bytes(root, &args, run_class(root, &args, Class::Network)?).map(drop)
}

/// Fetch a branch of origin into a private ref. Read that exact ref and clean it up
/// even if Git failed after writing it. Keep the earliest failure.
pub fn remote_tip(dir: &Path, branch: &str) -> Result<Oid, Error> {
    remote_tip_with(dir, branch, Fetch::Ordinary, |args, class| {
        run_class(dir, args, class)
    })
}

/// As `main_tip` in the shared card checkout. Leave tracking refs and FETCH_HEAD
/// to the people and workers using it.
pub(crate) fn card_tip(dir: &Path) -> Result<Oid, Error> {
    card_tip_within(dir, None)
}

pub(crate) fn card_tip_within(dir: &Path, shorter: Option<Duration>) -> Result<Oid, Error> {
    remote_tip_with(dir, "main", Fetch::Cards, |args, class| {
        let mode = Mode::Run {
            class,
            shorter,
            stdin: None,
        };
        Ok(command(dir, class)?
            .args(args)
            .start(&shown(dir, args), mode)?)
    })
}

/// For comparisons only. No history answers can be inferred from this read.
pub(crate) fn card_snapshot(dir: &Path) -> Result<Oid, Error> {
    remote_tip_with(dir, "main", Fetch::Compare, |args, class| {
        run_class(dir, args, class)
    })
}

fn remote_tip_with(
    dir: &Path,
    branch: &str,
    fetch: Fetch,
    run: impl Fn(&[&str], Class) -> Result<Output, Error>,
) -> Result<Oid, Error> {
    let name = crate::id::Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let own = format!("refs/cm/tip/{name}");
    let spec = format!("+refs/heads/{branch}:{own}");
    let read = fetch_with(dir, &spec, fetch, &run).and_then(|()| {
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

/// Cancel only the network fetch. Even an interrupted fetch may have written
/// its private ref, so the local update-ref must still run.
pub(crate) fn main_tip_until(dir: &Path, cancelled: &AtomicBool) -> Result<Oid, Error> {
    remote_tip_with(dir, "main", Fetch::Ordinary, |args, class| {
        if class != Class::Network {
            return run_class(dir, args, class);
        }
        Ok(command(dir, class)?.args(args).start_until(
            &shown(dir, args),
            Mode::run(class),
            cancelled,
        )?)
    })
}

pub(crate) enum PublicationSource {
    Origin,
    Direct,
    /// List tips outside the remote-free checkout, away from its Git configuration.
    Registered {
        root: PathBuf,
        url: String,
    },
}

/// Prove reachability from current origin tips, never stale tracking refs.
pub(crate) fn publication(dir: &Path, source: &PublicationSource) -> Result<Publication, Error> {
    let (root, origin) = match source {
        PublicationSource::Origin | PublicationSource::Direct => (dir, "origin"),
        PublicationSource::Registered { root, url } => (root.as_path(), url.as_str()),
    };
    let args = [
        "ls-remote",
        "--refs",
        "--",
        origin,
        "refs/heads/*",
        "refs/tags/*",
        "refs/pull/*/head",
    ];
    let listed = checked_text(root, &args, run_class(root, &args, Class::Network)?)?;
    let mut main = None;
    let mut tips = String::new();
    let mut branches = std::collections::BTreeSet::new();
    for line in listed.lines() {
        let (id, name) = line
            .split_once('\t')
            .ok_or_else(|| failed(root, &args, "missing ref name".into()))?;
        let tip = Oid::parse(id).map_err(|why| failed(root, &args, why))?;
        tips.push_str(&format!("{tip}\n"));
        if name.starts_with("refs/heads/") {
            branches.insert(tip.to_string());
        }
        if matches!(source, PublicationSource::Direct) && name == "refs/heads/main" {
            main = Some(tip);
        }
    }

    let mut proof = Publication(String::new());
    // A pull request may be the only ref left after a squash merge. First
    // try the advertised tips already here, to avoid downloading the whole
    // pull request history into every disposable clone. In a partial clone Git
    // would download each absent tip on its own: ask only what is on disk.
    let probe = ["--no-lazy-fetch", "cat-file", "--batch-check=%(objectname)"];
    let mut missing = [String::new(), String::new()];
    for line in with_input(dir, &probe, Class::Local, tips.as_bytes())?.lines() {
        if let Some(id) = line.strip_suffix(" missing") {
            let id = Oid::parse(id).map_err(Error::Input)?;
            let branch = branches.contains(id.as_str());
            missing[usize::from(!branch)].push_str(&format!("{id}\n"));
        } else {
            let id = Oid::parse(line).map_err(Error::Input)?;
            proof.0.push_str(&format!("^{id}\n"));
        }
    }
    // Branches first: they settle most clones, and every pull request's history is a far
    // bigger download.
    let [branches, others] = missing;
    for (missing, fetched_main) in [(branches, None), (others, main)] {
        if let Some(main) = fetched_main {
            for old in crate::worktree::rebased(dir, &main)? {
                proof.0.push_str(&format!("^{old}\n"));
            }
        }
        if missing.is_empty() {
            continue;
        }
        if proof.unpublished(dir)?.is_none() {
            break;
        }
        // Fetch without moving refs in a clone we may need to keep, and without the
        // maintenance Git leaves running after a fetch: the clone may be deleted next.
        let fetch = [
            "fetch",
            "--quiet",
            "--no-auto-maintenance",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--refmap=",
            "--stdin",
            "--",
            origin,
        ];
        with_input(dir, &fetch, Class::Network, missing.as_bytes())?;
        for id in missing.lines() {
            proof.0.push_str(&format!("^{id}\n"));
        }
    }
    Ok(proof)
}

/// Origin tips checked on this pass. Read the local refs and reflogs last,
/// after every checkout has finished talking to its origin.
pub(crate) struct Publication(String);

impl Publication {
    pub(crate) fn check(&self, dir: &Path) -> Result<(), Error> {
        if let Some(commit) = self.unpublished(dir)? {
            return Err(Error::Input(format!("commit {commit} is not on origin")));
        }
        Ok(())
    }

    fn unpublished(&self, dir: &Path) -> Result<Option<Oid>, Error> {
        // rev-list --reflog includes tracking logs even with --exclude. Walk
        // local reflogs explicitly so an unrelated deleted branch cannot pin us.
        let exclude = "--exclude=refs/remotes/*";
        let logs = git(dir, &["reflog", "show", "--format=%H", exclude, "--all"])?;
        let mut revisions = self.0.clone();
        for line in logs.lines() {
            let id = Oid::parse(line).map_err(Error::Input)?;
            revisions.push_str(&format!("{id}\n"));
        }
        let revs = ["rev-list", "-1", "HEAD", exclude, "--all", "--stdin", "--"];

        let commit = with_input(dir, &revs, Class::Local, revisions.as_bytes())?;
        match commit.is_empty() {
            true => Ok(None),
            false => Oid::parse(&commit).map(Some).map_err(Error::Input),
        }
    }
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

/// Whether `tip`'s history holds `commit`, which this clone may not have at all.
pub(crate) fn reaches(dir: &Path, tip: &Oid, commit: &Oid) -> Result<bool, Error> {
    let (tip_id, id) = (tip.as_str(), commit.as_str());
    let known = git(
        dir,
        &["rev-list", "--no-walk", "--ignore-missing", tip_id, id],
    )?;
    Ok(known.lines().any(|line| line == id) && ancestor(dir, commit, tip)?)
}

/// The best common ancestor of two commits.
pub fn merge_base(dir: &Path, one: &Oid, other: &Oid) -> Result<Oid, Error> {
    let base = git(dir, &["merge-base", one.as_str(), other.as_str()])?;
    Oid::parse(&base).map_err(|why| failed(dir, &["merge-base"], why))
}

/// A commit the remote's main holds, and the tip main had when that was judged.
pub struct Published {
    pub commit: Oid,
    pub tip: Oid,
}

/// The commit `at` names, once the remote's main holds it.
pub fn published(dir: &Path, at: &str) -> Result<Oid, Error> {
    published_at_tip(dir, at).map(|on_main| on_main.commit)
}

/// The commit `at` names and main's tip, once the remote's main holds the commit: fetched
/// first, then resolved, then judged by two ids. The only way cm says "published".
pub fn published_at_tip(dir: &Path, at: &str) -> Result<Published, Error> {
    let tip = main_tip(dir)?;
    let commit = commit(dir, at)?;
    match ancestor(dir, &commit, &tip)? {
        true => Ok(Published { commit, tip }),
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
    let (root, prefix) = folder(&parent)?;
    Ok((root, format!("{prefix}{name}")))
}

/// A checkout's root and the Git path prefix for files in this folder.
pub(crate) fn folder(dir: &Path) -> Result<(PathBuf, String), Error> {
    let root = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?);
    let prefix = git(dir, &["rev-parse", "--show-prefix"])?;
    Ok((root, prefix))
}

/// The SHA-256 of `bytes`, in lowercase hex.
pub fn sha256(bytes: &[u8]) -> String {
    crate::hex(&Sha256::digest(bytes))
}

/// The revision of `path` that `commit` holds in the checkout at `root`, as the API
/// registers it: one tree entry, a regular file, read by its id. A folder, a symlink or a
/// submodule there is refused. The caller has checked the commit is on `origin/main`.
pub fn revision(root: &Path, path: &str, commit: &Oid) -> Result<FileBody, Error> {
    let (_, blob) = regular(root, path, commit.as_str())?;
    let text = String::from_utf8(blob)
        .map_err(|_| Error::Input(format!("{path} at {commit} is not UTF-8")))?;
    Ok(file_body(path.to_owned(), commit, text))
}

/// A regular file's mode and contents, from a tree or commit.
pub(crate) fn regular(root: &Path, path: &str, tree: &str) -> Result<(String, Vec<u8>), Error> {
    regular_if_present(root, path, tree)?
        .ok_or_else(|| Error::Input(format!("{tree} holds no file {path}")))
}

/// Only an absent entry is optional. Refuse a link even when its target exists.
pub(crate) fn regular_if_present(
    root: &Path,
    path: &str,
    tree: &str,
) -> Result<Option<(String, Vec<u8>)>, Error> {
    let invalid = || Error::Input(format!("{path} at {tree} is not a regular file"));
    let listed = literal(root, &["ls-tree", "-z", "--full-tree", tree, "--", path])?;
    let entries: Vec<&[u8]> = listed
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .collect();
    let (mode, id) = match entries.as_slice() {
        [] => return Ok(None),
        [entry] => match std::str::from_utf8(entry)
            .ok()
            .and_then(|e| e.split_once('\t'))
        {
            Some((meta, name)) if name == path => match meta.split(' ').collect::<Vec<_>>()[..] {
                [mode @ ("100644" | "100755"), "blob", id] => (mode, id),
                _ => return Err(invalid()),
            },
            Some(_) | None => return Err(invalid()),
        },
        _ => return Err(invalid()),
    };
    Ok(Some((
        mode.to_owned(),
        bytes(root, &["cat-file", "blob", id])?,
    )))
}

/// The path of every regular file `commit` holds under `prefix`, a folder's path as
/// [`folder`] gives it.
pub(crate) fn files(root: &Path, commit: &Oid, prefix: &str) -> Result<BTreeSet<String>, Error> {
    let mut args = vec!["ls-tree", "-r", "-z", "--full-tree", commit.as_str()];
    if !prefix.is_empty() {
        args.extend(["--", prefix]);
    }
    let listed = literal(root, &args)?;
    Ok(regular_entries(&listed)
        .map(|(path, _)| path.to_owned())
        .collect())
}

/// Paths and blob ids from ls-tree -z.
pub(crate) fn regular_entries(listed: &[u8]) -> impl Iterator<Item = (&str, &str)> {
    // A path that is not UTF-8 holds no id cm could ask for.
    listed.split(|b| *b == 0).filter_map(|entry| {
        let (meta, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
        let (mode, id) = meta.split_once(" blob ")?;
        matches!(mode, "100644" | "100755").then_some((path, id))
    })
}

/// A partial clone must not contact a remote or fill the object store during a
/// local inspection. For Git without GIT_NO_LAZY_FETCH, deny every transport.
pub(crate) fn offline(root: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>, Error> {
    let out = base_command(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .args(args)
        .start(
            &shown(root, args),
            Mode::Run {
                class: Class::Local,
                shorter: None,
                stdin,
            },
        )?;
    checked_bytes(root, args, out)
}

/// Read a batch of local text blobs without filters, including their final newlines.
pub(crate) fn texts(root: &Path, ids: &[&str]) -> Result<Vec<String>, Error> {
    let input = ids.join("\n") + "\n";
    let args = ["cat-file", "--batch=%(objectsize)"];
    let output = offline(root, &args, Some(input.as_bytes()))?;
    let mut rest = output.as_slice();
    let mut texts = Vec::with_capacity(ids.len());
    for id in ids {
        let invalid = || Error::Input(format!("could not read local blob {id} from git cat-file"));
        let mut fields = rest.splitn(2, |&b| b == b'\n');
        let size = fields.next().ok_or_else(invalid)?;
        let size = std::str::from_utf8(size)
            .map_err(|e| Error::Input(format!("git cat-file for {id}: {e}")))?;
        if size.ends_with(" missing") {
            return Err(Error::Input(format!(
                "local blob {id} is missing. Run from a complete checkout."
            )));
        }
        let len = size
            .parse::<usize>()
            .map_err(|e| Error::Input(format!("git cat-file for {id}: {size}: {e}")))?;
        let (text, tail) = fields
            .next()
            .and_then(|body| body.split_at_checked(len))
            .ok_or_else(invalid)?;
        let text =
            std::str::from_utf8(text).map_err(|e| Error::Input(format!("blob {id}: {e}")))?;
        texts.push(text.to_owned());
        rest = tail.strip_prefix(b"\n").ok_or_else(invalid)?;
    }
    Ok(texts)
}

pub(crate) fn file_body(path: String, commit: &Oid, text: String) -> FileBody {
    FileBody {
        commit: commit.to_string(),
        hash: sha256(text.as_bytes()),
        path,
        text,
    }
}

/// The commit a pin's reference (`…@<commit>`) names.
fn pin_commit(pin: &crate::api::types::Pin) -> Result<Oid, Error> {
    let reference = &pin.reference;
    reference
        .rsplit_once('@')
        .ok_or_else(|| format!("its file reference {reference} pins no commit"))
        .and_then(|(_, commit)| {
            Oid::parse(commit)
                .map_err(|why| format!("its file reference {reference} pins no commit: {why}"))
        })
        .map_err(Error::Input)
}

/// Read a registered card's file from its commit, in whichever folder it is there: the one
/// called `file`, else one that holds `name`, the name its header gives, since a card can be
/// registered from a file called something else.
pub(crate) fn pinned_card(
    root: &Path,
    pin: &crate::api::types::Pin,
    file: &str,
    name: &str,
) -> Result<FileBody, Error> {
    let commit = pin_commit(pin)?;
    let tree = ["ls-tree", "-r", "-z", "--name-only", "--full-tree"];
    let listed = literal(root, &[&tree[..], &[commit.as_str()]].concat())?;
    let called: Vec<String> = paths(&listed)
        .filter(|path| {
            let last = path.rsplit_once('/').map_or(*path, |(_, last)| last);
            last.eq_ignore_ascii_case(file)
        })
        .map(str::to_owned)
        .collect();
    let called = match called.is_empty() {
        true => None,
        false => Some(pinned(root, pin, called)),
    };
    if let Some(Ok((_, body))) = called {
        return Ok(body);
    }
    let naming = naming(root, &commit, name, None)?;
    match (naming.is_empty(), called) {
        (false, _) => pinned(root, pin, naming).map(|(_, body)| body),
        (true, Some(Err(why))) => Err(why),
        (true, _) => Err(Error::Input(format!(
            "{commit} holds no file {file}, and none that names {name}"
        ))),
    }
}

/// The NUL-ended paths Git listed. One that is not UTF-8 is none the API could have been given.
fn paths(listed: &[u8]) -> impl Iterator<Item = &str> {
    listed
        .split(|b| *b == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
}

/// The files of `commit` that hold the words `name`, in any case.
pub(crate) fn naming(
    root: &Path,
    commit: &Oid,
    name: &str,
    prefix: Option<&str>,
) -> Result<Vec<String>, Error> {
    let mut args = vec![
        "grep",
        "--no-color",
        "--no-recurse-submodules",
        "-aFilz",
        "-e",
        name,
        commit.as_str(),
    ];
    if let Some(prefix) = prefix {
        args.extend(["--", prefix]);
    }
    let out = run(root, &args)?;
    match out.status.code() {
        Some(0) => {
            let at = format!("{commit}:");
            Ok(paths(&out.stdout)
                .filter_map(|line| line.strip_prefix(&at))
                .map(str::to_owned)
                .collect())
        }
        Some(1) => Ok(Vec::new()),
        _ => Err(failed(root, &args, stderr(&out))),
    }
}

/// Read a registered file from its commit, accepting only the bytes the pin names.
pub(crate) fn pinned(
    root: &Path,
    pin: &crate::api::types::Pin,
    paths: Vec<String>,
) -> Result<(String, FileBody), Error> {
    let commit = pin_commit(pin)?;
    let mut misses = Vec::new();
    for path in paths {
        match revision(root, &path, &commit) {
            Ok(body) if body.hash.eq_ignore_ascii_case(&pin.hash) => return Ok((path, body)),
            Ok(body) => misses.push(format!("{path} hashes to {}", body.hash)),
            Err(why) => misses.push(why.to_string()),
        }
    }
    Err(Error::Input(format!(
        "no file at {commit} hashes to its registered hash {}: {}",
        pin.hash,
        misses.join("; ")
    )))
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

/// A check names the supplied commit but judges the bytes on disk, even on a draft branch.
pub(crate) fn draft_body(file: &Path, at: &Oid) -> Result<FileBody, Error> {
    let (_, path) = locate(file)?;
    let (_, text) = read_draft(file)?;
    Ok(file_body(path, at, text))
}

/// `path` in the checkout at `root` as the disk has it, committed or not. In a commit's place
/// it carries the blob id of its bytes, which changes with them, so an edited file never goes
/// under a commit that holds other bytes. Nothing is written to the checkout.
pub(crate) fn on_disk(root: &Path, path: &str) -> Result<FileBody, Error> {
    let (_, text) = read_draft(&root.join(path))?;
    let id = blob_id(root, text.as_bytes())?;
    Ok(file_body(path.to_owned(), &id, text))
}

fn blob_id(root: &Path, bytes: &[u8]) -> Result<Oid, Error> {
    let args = ["hash-object", "--no-filters", "--stdin"];
    let id = with_input(root, &args, Class::Local, bytes)?;
    Oid::parse(&id).map_err(|why| failed(root, &args, why))
}

/// A blob in the object store alone might be an unpushed edit. Find a change in its
/// occurrence count in this history, including introductions at the root or in a merge.
pub(crate) fn held_bytes(root: &Path, tip: &Oid, bytes: &[u8]) -> Result<bool, Error> {
    let id = blob_id(root, bytes)?;
    // Most edits can skip the history walk on every pass.
    if !holds(root, &["cat-file", "-e", id.as_str()])? {
        return Ok(false);
    }
    let found = git(
        root,
        &[
            "log",
            "--root",
            "--diff-merges=separate",
            "--no-renames",
            "--no-patch",
            "--format=%H",
            "-1",
            &format!("--find-object={id}"),
            tip.as_str(),
            "--",
        ],
    )?;
    Ok(!found.is_empty())
}

/// `on_disk` for a path that a file's text names, not the caller. It is read only where a commit
/// could hold it: inside the checkout at `root`, by its own path, through no symlink and not in
/// Git's own folder. So a table can't have a file from elsewhere on the machine read and sent.
pub(crate) fn named_on_disk(root: &Path, path: &str) -> Result<FileBody, Error> {
    let file = root.join(path);
    let real = file.canonicalize().map_err(|e| Error::io(&file, e))?;
    let top = root.canonicalize().map_err(|e| Error::io(root, e))?;
    let own = Path::new(path).is_relative() && real == top.join(path);
    if !own || real.starts_with(top.join(".git")) {
        return Err(Error::Input(format!(
            "{path} is not a file's own path in the checkout at {}: name it from the root, with no \
             `..`, symlink or .git",
            root.display()
        )));
    }
    on_disk(root, path)
}

fn read_draft(file: &Path) -> Result<(&'static str, String), Error> {
    let shown = file.display();
    let meta = std::fs::symlink_metadata(file).map_err(|e| Error::io(file, e))?;
    if !meta.is_file() {
        return Err(Error::Input(format!("{shown} is not a regular file")));
    }
    let bytes = std::fs::read(file).map_err(|e| Error::io(file, e))?;
    let text =
        String::from_utf8(bytes).map_err(|e| Error::Input(format!("{shown} is not UTF-8: {e}")))?;
    let mode = match meta.permissions().mode() & 0o111 {
        0 => "100644",
        _ => "100755",
    };
    Ok((mode, text))
}

/// A card file named on the command line, read once and checked, for `publish` or
/// `publish_child`: the checkout it is in, its path from the root, and its bytes as read. The
/// file must be a regular UTF-8 file.
pub struct Draft {
    root: PathBuf,
    path: String,
    mode: &'static str,
    text: String,
}

impl Draft {
    /// A draft in any checkout. Only publishing a root card needs main checked out.
    pub fn read(file: &Path) -> Result<Self, Error> {
        let (root, path) = locate(file)?;
        let (mode, text) = read_draft(file)?;
        Ok(Self {
            root,
            path,
            mode,
            text,
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether origin's main, fetched now, holds the folder the draft is in.
    pub fn folder_on_main(&self) -> Result<bool, Error> {
        holds_folder(&self.root, &main_tip(&self.root)?, &self.path)
    }
}

/// Whether `commit` holds the folder `path` is in, as a folder. The root is none.
fn holds_folder(root: &Path, commit: &Oid, path: &str) -> Result<bool, Error> {
    let Some((folder, _)) = path.rsplit_once('/') else {
        return Ok(false);
    };
    let args = ["ls-tree", "--full-tree", commit.as_str(), "--", folder];
    Ok(literal(root, &args)?.starts_with(b"040000 tree "))
}

/// The command pushing a card owns its registration, even after an interrupted push.
/// A trailer keeps that choice with the bytes without changing the file or its hash.
pub(crate) const EXPLICIT: &str = "Cm-Registration: explicit";

/// Shared by the commands that can register a file after a separate push.
pub(crate) fn filing_help() -> String {
    format!(
        "When pushing a file yourself for --at, mark the first commit and every correction\n\
         with git commit --trailer '{EXPLICIT}'. Otherwise the loop can register\n\
         the file before this command runs. Keep automatic filings in a separate commit."
    )
}

pub(crate) fn explicitly_filed(root: &Path, tip: &Oid, path: &str) -> Result<bool, Error> {
    let changed = last_change(root, tip, path)?;
    let trailers = git(
        root,
        &["show", "-s", "--format=%(trailers:only)", changed.as_str()],
    )?;
    Ok(trailers.lines().any(|line| line == EXPLICIT))
}

/// A draft not yet on `origin/main`, put there and read at the commit that did it: the bytes
/// read once, committed alone on main's fetched tip, pushed without force, and pushed once
/// more on main's new tip if Git refuses the push because main moved. A file main already
/// holds as written is read at the commit that last changed it, so a registration run again
/// sends the commit it sent before; one main holds with other bytes is refused. The checkout
/// must hold nothing origin's main lacks. Its `main` moves only by fast-forward: to the new
/// tip before the retry, and to the pushed commit once that lands. The commit's subject is
/// `Add <path>`.
pub fn publish(draft: &Draft) -> Result<FileBody, Error> {
    let Draft {
        root,
        path,
        mode,
        text,
    } = draft;
    on_main(root)?;
    land(
        root,
        path,
        text.as_bytes(),
        mode,
        Checkout::Follows,
        Filing::Explicit(None),
    )
}

/// As [`publish`], for a child's card file, without moving the checkout, which may be detached
/// or on any branch. Each tip it commits on must already hold the file's folder.
pub fn publish_child(draft: &Draft) -> Result<FileBody, Error> {
    let bytes = draft.text.as_bytes();
    land(
        &draft.root,
        &draft.path,
        bytes,
        draft.mode,
        Checkout::StaysInFolder,
        Filing::Explicit(None),
    )
}

/// What a commit put on origin's main does to the checkout it was made from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Checkout {
    /// Its `main`, checked out, follows: to the new tip before the retry, and to the pushed
    /// commit once that lands.
    Follows,
    /// Nothing moves: a detached worktree, or one on another branch, can file too.
    Stays,
    /// As `Stays`, and nothing is committed on a tip that lacks the file's folder.
    StaysInFolder,
}

/// `text` as `path` alone on origin's main, as [`publish`] puts a card file there, without
/// moving the checkout at `root`, which may be detached or on any branch.
pub fn put_on_main(root: &Path, path: &str, text: &str) -> Result<FileBody, Error> {
    land(
        root,
        path,
        text.as_bytes(),
        "100644",
        Checkout::Stays,
        Filing::Explicit(None),
    )
}

/// Automatic questions must remain discoverable if registration is interrupted.
pub(crate) fn queue_question(root: &Path, path: &str, text: &str) -> Result<FileBody, Error> {
    land(
        root,
        path,
        text.as_bytes(),
        "100644",
        Checkout::Stays,
        Filing::Scan { remove: &[] },
    )
}

/// The configured draft folder can differ from the scanner's folder. In that
/// case leave the local checkout alone, as for a question from a child.
pub(crate) fn queue_draft(draft: &Draft, path: &str) -> Result<FileBody, Error> {
    on_main(&draft.root)?;
    if draft.path != path {
        return queue_question(&draft.root, path, &draft.text);
    }
    land(
        &draft.root,
        &draft.path,
        draft.text.as_bytes(),
        draft.mode,
        Checkout::Follows,
        Filing::Scan { remove: &[] },
    )
}

/// The one-file commit on main's fetched tip, pushed, and pushed once more on the new tip
/// if Git refuses the push because main moved.
fn land(
    root: &Path,
    path: &str,
    bytes: &[u8],
    mode: &str,
    checkout: Checkout,
    filing: Filing<'_>,
) -> Result<FileBody, Error> {
    for retry in [false, true] {
        let tip = main_tip(root)?;
        if !literal(root, &["ls-tree", "--full-tree", tip.as_str(), "--", path])?.is_empty() {
            let held = revision(root, path, &tip)?;
            return match held.hash == sha256(bytes) {
                true => revision(root, path, &last_change(root, &tip, path)?),
                false => Err(Error::Input(match checkout {
                    Checkout::Follows | Checkout::Stays => format!(
                        "main already holds this path with other content. If no card was registered from it, commit your version with --trailer '{EXPLICIT}', push and register it with `--at`"
                    ),
                    Checkout::StaysInFolder => format!(
                        "origin's main already holds {path} with other content, and a file on main is never edited: nothing was pushed or registered. Write this card under a new id"
                    ),
                })),
            };
        }
        if checkout == Checkout::StaysInFolder && !holds_folder(root, &tip, path)? {
            return Err(Error::Input(format!(
                "origin's main no longer holds the folder of {path}: nothing was pushed or registered. Put the file in a folder main holds and run this again"
            )));
        }
        if checkout == Checkout::Follows {
            can_follow(root, &tip)?;
            if retry {
                fast_forward(root, &tip)?;
            }
        }
        let blob = blob(root, bytes)?;
        let entry = format!("{mode},{blob},{path}");
        let commit = commit_files(root, &tip, &format!("Add {path}"), &[&entry], filing)?;
        match push_main(root, &commit) {
            Ok(Pushed::Landed) => {
                if checkout == Checkout::Follows {
                    follow(root, &entry, &commit);
                }
                return revision(root, path, &commit);
            }
            Ok(Pushed::Moved) => {}
            Err(error) => {
                return Err(Error::Input(format!(
                    "{error}\nthe push of {commit}, which adds {path} alone, may have landed: if origin's main holds it, register it with --at {commit}"
                )));
            }
        }
    }
    Err(Error::Input(format!(
        "origin's main moved during both pushes of {path}: nothing was registered; run it again"
    )))
}

fn can_follow(root: &Path, tip: &Oid) -> Result<(), Error> {
    let local = head(root)?;
    if !ancestor(root, &local, tip)? {
        return Err(Error::Input(format!(
            "this checkout's main {local} holds commits origin's main {tip} lacks: push or drop them, then register"
        )));
    }
    Ok(())
}

pub(crate) struct MovedFile {
    pub path: String,
    pub text: String,
    pub from: String,
}

/// A move may have pushed its files before the API refused a stale source pin.
/// Only replace a file last written by the same move, and never a local edit.
pub(crate) fn publish_move(root: &Path, mut tip: Oid, files: &[MovedFile]) -> Result<Oid, Error> {
    let marks: Vec<_> = files
        .iter()
        .map(|f| format!("Move {} to {}", f.from, f.path))
        .collect();
    for retry in [false, true] {
        if retry {
            tip = main_tip(root)?;
        }
        on_main(root)?;
        can_follow(root, &tip)?;
        let mut conflicts = Vec::new();
        for (file, mark) in files.iter().zip(&marks) {
            let path = &file.path;
            if !literal(
                root,
                &["status", "--porcelain", "--ignored", "-uall", "--", path],
            )?
            .is_empty()
            {
                conflicts.push(format!("{path} has local changes"));
            }
            if !literal(root, &["ls-tree", "--full-tree", tip.as_str(), "--", path])?.is_empty() {
                let changed = last_change(root, &tip, path)?;
                let message = git(root, &["show", "-s", "--format=%B", changed.as_str()])?;
                if !message.starts_with("Move planned cards\n\n")
                    || !message.lines().any(|line| line == mark)
                {
                    conflicts.push(format!("origin's main already holds {path} at {changed}"));
                }
            }
        }
        if !conflicts.is_empty() {
            return Err(Error::Input(conflicts.join("\n")));
        }
        let mut entries = Vec::new();
        for file in files {
            let blob = blob(root, file.text.as_bytes())?;
            entries.push(format!("100644,{blob},{}", file.path));
        }
        let entries: Vec<_> = entries.iter().map(String::as_str).collect();
        let commit = commit_files(
            root,
            &tip,
            "Move planned cards",
            &entries,
            Filing::Explicit(Some(&marks.join("\n"))),
        )?;
        match push_main(root, &commit) {
            Ok(Pushed::Landed) => {
                if let Err(error) = fast_forward(root, &commit) {
                    eprintln!(
                        "cm: origin's main holds {commit}, but this checkout's main did not follow it: {error}"
                    );
                }
                return Ok(commit);
            }
            Ok(Pushed::Moved) => {}
            Err(error) => {
                return Err(Error::Input(format!(
                    "{error}\nthe push of {commit} may have landed. No move was sent"
                )));
            }
        }
    }
    Err(Error::Input(
        "origin's main moved during both pushes. No move was sent".into(),
    ))
}

/// The checkout's `main` fast-forwards to `to`. A file Git ignores is not in Git, so it is
/// kept, and the merge refused, rather than overwritten by one the commits add.
fn fast_forward(root: &Path, to: &Oid) -> Result<String, Error> {
    let args = ["merge", "--quiet", "--ff-only", "--no-overwrite-ignore"];
    git(root, &[&args[..], &[to.as_str()]].concat())
}

/// `bytes` written as a blob, as they are: the bytes that were read and checked, not the
/// file again, and with no `.gitattributes` filter.
pub(crate) fn blob(root: &Path, bytes: &[u8]) -> Result<String, Error> {
    let args = ["hash-object", "-w", "--no-filters", "--stdin"];
    with_input(root, &args, Class::Local, bytes)
}

fn with_input(root: &Path, args: &[&str], class: Class, bytes: &[u8]) -> Result<String, Error> {
    let out = command(root, class)?.args(args).start(
        &shown(root, args),
        Mode::Run {
            class,
            shorter: None,
            stdin: Some(bytes),
        },
    )?;
    checked_text(root, args, out)
}

/// The checkout at `root` has `main` checked out.
fn on_main(root: &Path) -> Result<(), Error> {
    let args = ["symbolic-ref", "--quiet", "HEAD"];
    let out = run(root, &args)?;
    let on = String::from_utf8_lossy(&out.stdout);
    match (out.status.code(), on.trim_end()) {
        (Some(0), "refs/heads/main") => Ok(()),
        (Some(0), other) => Err(Error::Input(format!(
            "{} has {} checked out, not main: register a new file from main",
            root.display(),
            other.strip_prefix("refs/heads/").unwrap_or(other)
        ))),
        (Some(1), _) => Err(Error::Input(format!(
            "{} has a detached HEAD, not main: register a new file from main",
            root.display()
        ))),
        _ => Err(failed(root, &args, stderr(&out))),
    }
}

#[derive(Clone, Copy)]
enum Filing<'a> {
    Explicit(Option<&'a str>),
    Scan { remove: &'a [String] },
}

/// Add or withdraw a wish, or exchange wishes for their briefs. Never replay a decision
/// on a newer tree: a withdrawal or a competing pass may have won the push.
pub(crate) fn change_wishes(
    root: &Path,
    tip: &Oid,
    remove: &[String],
    cards: &[(String, String)],
) -> Result<Oid, Error> {
    let mut entries = Vec::new();
    for (path, text) in cards {
        if !literal(root, &["ls-tree", "--full-tree", tip.as_str(), "--", path])?.is_empty() {
            return Err(Error::Input(format!(
                "main already holds {path}. Check the pending request"
            )));
        }
        let blob = blob(root, text.as_bytes())?;
        entries.push(format!("100644,{blob},{path}"));
    }
    let entries: Vec<_> = entries.iter().map(String::as_str).collect();
    let subject = if remove.is_empty() {
        "Request a study rerun"
    } else if cards.is_empty() {
        "Withdraw study request"
    } else {
        "Queue study reruns"
    };
    let commit = commit_files(root, tip, subject, &entries, Filing::Scan { remove })?;
    match push_main(root, &commit) {
        Ok(Pushed::Landed) => Ok(commit),
        Ok(Pushed::Moved) => Err(Error::Input(
            "main moved. Check cm study list and try again".into(),
        )),
        Err(why) => Err(Error::Input(format!(
            "{why}. The push of {commit} may have landed. Check cm study list and main"
        ))),
    }
}

/// Set `entries` (`<mode>,<blob>,<path>`) and drop `remove` in a private index.
pub(crate) fn edited_tree(
    root: &Path,
    tree: &str,
    entries: &[&str],
    remove: &[String],
) -> Result<String, Error> {
    let scratch = tempfile::Builder::new()
        .prefix("cm-publish-")
        .tempdir()
        .map_err(|e| Error::io(&std::env::temp_dir(), e))?;
    let index = scratch.path().join("index");
    let indexed = |args: &[&str]| -> Result<String, Error> {
        let out = base_command(root)
            .env("GIT_INDEX_FILE", &index)
            .args(args)
            .start(&shown(root, args), Mode::run(Class::Local))?;
        checked_text(root, args, out)
    };
    indexed(&["read-tree", tree])?;
    for entry in entries {
        indexed(&["update-index", "--add", "--cacheinfo", entry])?;
    }
    for path in remove {
        indexed(&["update-index", "--force-remove", "--", path])?;
    }
    indexed(&["write-tree"])
}

/// A commit on `tip` with just the edits above. Neither the checkout's index nor its `main` moves.
fn commit_files(
    root: &Path,
    tip: &Oid,
    subject: &str,
    entries: &[&str],
    filing: Filing<'_>,
) -> Result<Oid, Error> {
    let remove = match filing {
        Filing::Explicit(_) => &[][..],
        Filing::Scan { remove } => remove,
    };
    let tree = edited_tree(root, tip.as_str(), entries, remove)?;
    let mut args = vec!["commit-tree", &tree, "-p", tip.as_str(), "-m", subject];
    if let Filing::Explicit(body) = filing {
        if let Some(body) = body {
            args.extend(["-m", body]);
        }
        args.extend(["-m", EXPLICIT]);
    }
    let made = git(root, &args)?;
    Oid::parse(&made).map_err(|why| failed(root, &["commit-tree"], why))
}

/// The checkout's `main` fast-forwards to `commit`, which origin's main now holds, with the
/// file staged as committed so Git does not refuse to overwrite it. The registration stands
/// on origin's main either way, so a failure here is said and not returned.
fn follow(root: &Path, entry: &str, commit: &Oid) {
    let followed = git(root, &["update-index", "--add", "--cacheinfo", entry])
        .and_then(|_| fast_forward(root, commit));
    if let Err(error) = followed {
        eprintln!(
            "cm: origin's main holds {commit}, but this checkout's main did not follow it: {error}"
        );
    }
}

#[cfg(test)]
pub mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::{Command, ExitStatus, Output};

    use super::{
        Oid, commit, git, last_change, new_enough, registered, revision, stderr, unsigned, version,
    };

    #[test]
    fn a_clean_timeout_with_a_group_error_keeps_the_cause_and_stops() {
        use crate::spawn::{Class, CleanupError, Failure, Limit};

        let failure = Failure::TimedOut {
            command: "git -C sample clean -dfqX".into(),
            limit: Limit::Run {
                class: Class::Local,
                effective: std::time::Duration::from_secs(60),
            },
            status: None,
            stderr: Vec::new(),
            cleanup: vec![CleanupError::Reaping(std::io::Error::other("lost child"))],
        };
        let super::CleanError::Other(error) = failure.into() else {
            panic!("a failed group shutdown must not be retried");
        };
        assert!(error.to_string().contains("reaping child: lost child"));
    }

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

    #[test]
    fn unsigned_text_keeps_each_url_up_to_its_query() {
        for (text, kept) in [
            (
                "Get \"https://files.example.test/a.zip?se=1&sig=s%2Bx\": EOF",
                "Get \"https://files.example.test/a.zip\": EOF",
            ),
            (
                "HTTP 403 (HTTPS://me:pw@files.example.test/a?sig=(s)'x#y) and http://b/#sig=s",
                "HTTP 403 (HTTPS://files.example.test/a and http://b/",
            ),
            (
                "https://a/?to=https://b/?sig=s\nis it? https://a/b.",
                "https://a/\nis it? https://a/b.",
            ),
            (
                "> GET /a.zip?se=1&sig=s%2Bx HTTP/1.1\n> Host: files.example.test",
                "> GET /a.zip HTTP/1.1\n> Host: files.example.test",
            ),
            (
                "Get \"/a.zip?sig=s#x\": EOF, /a?sig=s&to=https://b/",
                "Get \"/a.zip\": EOF, /a",
            ),
            (
                "is it acme/widget#12? 3 of 6; why? #4",
                "is it acme/widget#12 3 of 6; why? #4",
            ),
            ("why? acme/widget#12 waits", "why? acme/widget#12 waits"),
        ] {
            assert_eq!(unsigned(text), kept);
        }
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
