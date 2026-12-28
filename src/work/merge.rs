//! The merge lane's first try at a conflict: cm merges main into the accepted head itself, with
//! Mergiraf as Git's merge driver for that one command, and waits for the pull request's
//! required checks on it. Whatever that leaves goes to the lane's agent, in the same claim and
//! from the accepted head.
//!
//! The branch then holds cm's own merge, which the agent's does not descend from, and cm never
//! forces a push. So the agent's submission is one commit more: its merge first, cm's second.

use std::fmt;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use super::{Bounds, Held, Pushing, Ready, SubmitArgs, prepared};
use crate::api::types::{CardView, EventView, RevisionBody, Target, VerdictWord};
use crate::api::{self, types};
use crate::error::Error;
use crate::git::{self, Oid, git};
use crate::plan::{call, with};
use crate::run::forge::{Failed, Forge, Mergeable, State, number};
use crate::run::{CONFLICT, MINUTES, Merged, commit_tree, merged_with, minute};
use crate::setup;
use crate::spawn::{Class, Mode, Spec};
use crate::worktree::{self, ClaimFile, Place};
use std::collections::BTreeSet;

const MERGIRAF: &str = "mergiraf";
const DRIVER: &str =
    "merge.mergiraf.driver=mergiraf merge --git %O %A %B -s %S -x %X -y %Y -p %P -l %L";
/// Git's own message names the card's branch.
const MESSAGE: &str = "Merge main into this branch";
/// Before the push: `pushing cm's merge <M>: …`. A later claim that finds the branch at `M`
/// with no submission of it knows that no agent made it.
const PUSHING: &str = "pushing cm's merge ";
const SECTION: &str = "## Merge with main";
/// How many minutes the reads before the push are tried again: the agent needs the rest.
const READS: u32 = 2;

/// What a push does with cm's own merge.
#[derive(Clone, Copy)]
pub(super) enum Own<'a> {
    /// Submits that commit itself, whatever the checkout holds.
    Submits(&'a Oid),
    /// The agent's merge is submitted, over this one if the branch holds it.
    Behind(&'a Oid),
}

pub(super) enum Tried {
    /// cm's merge passed its checks: what to submit, and the loop's line once that is sent.
    Submits(Box<Ready>, SubmitArgs, String),
    Agent(Agent),
    Cancelled,
}

/// What the lane's agent starts with after a try. After none, nothing.
#[derive(Default)]
pub(super) struct Agent {
    /// cm's own merge, which may be on the branch.
    pub(super) merge: Option<Oid>,
    /// What the agent reads after its packet.
    pub(super) told: Option<String>,
}

/// cm's merge of main into the accepted head.
struct Merge {
    commit: Oid,
    main: Oid,
    /// Mergiraf's name and version, as it prints them.
    by: String,
    /// The files Git alone leaves in conflict.
    conflicted: Vec<String>,
}

impl fmt::Display for Merge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { main, by, .. } = self;
        write!(f, "main's {main} with {by}; ")?;
        match self.conflicted.as_slice() {
            [] => f.write_str("Git alone finds no conflict any more"),
            files => write!(f, "Git alone conflicts in {}", files.join(", ")),
        }
    }
}

/// Why the lane's agent merges the card.
enum Left {
    Missing(Error),
    Conflict {
        by: String,
        merged: Vec<String>,
        left: Vec<String>,
    },
    Checks(Merge, Unpassed),
    /// The merge could not be made, pushed or read.
    Failed(Option<Merge>, Error),
    /// cm's merge from an earlier claim, which never submitted it.
    Earlier(Oid),
}

/// What the pull request shows instead of required checks that passed.
enum Unpassed {
    Failed(Vec<String>),
    /// What it still waited for.
    Late(String),
    /// It conflicts again, and GitHub started nothing on it.
    Unrunnable,
    /// It is closed, or at another head.
    Moved(String),
}

impl fmt::Display for Unpassed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(checks) => write!(f, "required checks failed: {}", checks.join(", ")),
            Self::Late(waiting) => write!(f, "its required checks did not finish: {waiting}"),
            Self::Unrunnable => f.write_str("it conflicts with main again, so no check can run"),
            Self::Moved(now) => write!(f, "the branch moved: {now}"),
        }
    }
}

impl fmt::Display for Left {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let files = |files: &[String]| match files {
            [] => "no file".to_owned(),
            files => files.join(", "),
        };
        match self {
            Self::Missing(error) => write!(f, "cm cannot run {MERGIRAF}: {error}"),
            Self::Conflict { by, merged, left } => write!(
                f,
                "{by} merged {} and left a conflict in {}",
                files(merged),
                files(left)
            ),
            Self::Checks(merge, why) => {
                write!(f, "cm's merge {} of {merge}; {why}", merge.commit)
            }
            Self::Failed(Some(merge), error) => {
                write!(f, "cm's merge {} of {merge}; {error}", merge.commit)
            }
            Self::Failed(None, error) => write!(f, "cm could not try {MERGIRAF}: {error}"),
            Self::Earlier(merge) => write!(
                f,
                "an earlier claim left cm's own merge {merge} on the branch, and its checks failed or were never read"
            ),
        }
    }
}

impl Left {
    fn merge(&self) -> Option<&Oid> {
        match self {
            Self::Checks(merge, _) | Self::Failed(Some(merge), _) => Some(&merge.commit),
            Self::Earlier(merge) => Some(merge),
            Self::Missing(_) | Self::Conflict { .. } | Self::Failed(None, _) => None,
        }
    }

    /// What the agent reads: nothing when there was no try.
    fn told(&self) -> Option<String> {
        if let Self::Missing(_) = self {
            return None;
        }
        let ending = match self.merge() {
            Some(merge) => format!(
                "Merge main yourself, from the accepted head, and don't build on {merge}: read it with `git show {merge}` if it helps. When you report, cm puts one commit on top of yours that ties {merge} in behind it, with your files unchanged."
            ),
            None => "Merge main as usual.".to_owned(),
        };
        Some(format!(
            "\n\n# What cm tried first\n\n{self}.\n\nThis checkout is at the accepted head and holds nothing of that try. {ending}\n"
        ))
    }
}

/// How cm's own try ended short of a submission.
enum Ended {
    Cancelled,
    Left(Box<Left>),
}

impl From<Left> for Ended {
    fn from(left: Left) -> Self {
        Self::Left(Box::new(left))
    }
}

/// `error` as a try's end, `merge` made by then.
fn failed(merge: Option<Merge>) -> impl FnOnce(Pushing) -> Ended {
    |stopped| match stopped {
        Pushing::Cancelled => Ended::Cancelled,
        Pushing::Stop(error) | Pushing::Unsure { said: error, .. } => {
            Left::Failed(merge, error).into()
        }
    }
}

/// Tries a merge claim's conflict before its agent starts. An error leaves the checkout at a
/// merge nobody could say is the agent's to go on from, so the claim is given back.
pub(super) async fn tried(
    held: &Held,
    bounds: Bounds<'_>,
    status: Option<&Path>,
) -> Result<Tried, Error> {
    let Held::Worktree { dir, file } = held else {
        return Ok(Tried::Agent(Agent::default()));
    };
    let (Place::Merge(target, accepted), Some(tip)) = (file.place()?, bounds.merge_tip) else {
        return Ok(Tried::Agent(Agent::default()));
    };
    let read = || {
        let (client, epoch, card) = (with(&file.epoch, "read")?, &file.epoch, &file.card);
        Ok(async move { call!(client, get_card, epoch.as_str(), card) })
    };
    let ended = match api::patiently(read).await {
        Ok(view) if *tip != accepted => match unsubmitted(&view, tip) {
            true => Left::Earlier(tip.clone()).into(),
            // An agent's earlier resolution, which this claim goes on from.
            false => return Ok(Tried::Agent(Agent::default())),
        },
        Ok(view) if !conflicts(&view) => return Ok(Tried::Agent(Agent::default())),
        Ok(_) => match own(held, (dir, file), target, &accepted, bounds).await {
            Ok((merge, ready, args)) => {
                let line = format!("merged by cm as {}, with no agent: {merge}", merge.commit);
                noted(held, file, &line).await;
                return Ok(Tried::Submits(Box::new(ready), args, line));
            }
            Err(ended) => ended,
        },
        // The branch's tip may be cm's own unproved merge.
        Err(error) if *tip != accepted => return Err(error),
        Err(error) => {
            eprintln!(
                "cm work: {}: cannot read why it conflicts: {error}",
                file.card
            );
            return Ok(Tried::Agent(Agent::default()));
        }
    };
    let left = match ended {
        Ended::Cancelled => return Ok(Tried::Cancelled),
        Ended::Left(left) => left,
    };
    if let Left::Earlier(_) = *left {
        let to = ["checkout", "--quiet", "-B", &target.branch];
        git(dir, &[&to[..], &[accepted.as_str()]].concat())?;
    }
    let line = format!("goes to an agent: {left}");
    logged(&file.card, status, &line);
    if !matches!(*left, Left::Missing(_)) {
        noted(held, file, &line).await;
    }
    Ok(Tried::Agent(Agent {
        merge: left.merge().cloned(),
        told: left.told(),
    }))
}

/// One line on who merges the card, for the loop's log. It cannot stop the merge.
pub(super) fn logged(card: &str, status: Option<&Path>, line: &str) {
    eprintln!("cm work: {card} {line}");
    if let Some(status) = status {
        let path = setup::merge_line(status);
        if let Err(error) = setup::write(&path, &format!("{card} {line}")) {
            eprintln!("cm work: {card}: cannot leave the loop its line: {error}");
        }
    }
}

/// The same line for the card's history, which cannot stop the merge either.
async fn noted(held: &Held, file: &ClaimFile, line: &str) {
    if let Err(error) = held.add_note(line.to_owned()).await {
        let card = &file.card;
        eprintln!("cm work: {card}: could not leave the merge's note: {error}");
    }
}

/// Whether the card came to the lane for a conflict: the newest verdict that sent it back is
/// ship's, for that. Failed checks and a review's fix are an agent's.
fn conflicts(view: &CardView) -> bool {
    (view.history.iter())
        .filter_map(|row| match &row.event {
            Some(EventView::VerdictView(v)) if v.verdict != VerdictWord::Accept => {
                Some((row.seq, v))
            }
            _ => None,
        })
        .max_by_key(|(seq, _)| *seq)
        .is_some_and(|(_, v)| {
            v.verdict == VerdictWord::Conflict && v.findings.iter().any(|f| f.text == CONFLICT)
        })
}

/// Whether `tip` is a merge cm pushed itself and never submitted.
fn unsubmitted(view: &CardView, tip: &Oid) -> bool {
    let pushed = (view.detail.notes.iter())
        .filter_map(|n| n.note.strip_prefix(PUSHING))
        .any(|rest| rest.starts_with(tip.as_str()));
    pushed
        && !view.history.iter().any(|row| {
            matches!(&row.event, Some(EventView::SubmitView(s))
                if matches!(&s.revision, RevisionBody::PullBody(p) if p.head == tip.as_str()))
        })
}

/// cm's own merge: made, pushed, and passed by the pull request's required checks. The
/// checkout stays at the accepted head.
async fn own(
    held: &Held,
    (dir, file): (&Path, &ClaimFile),
    target: &Target,
    accepted: &Oid,
    bounds: Bounds<'_>,
) -> Result<(Merge, Ready, SubmitArgs), Ended> {
    let by = version().map_err(Left::Missing)?;
    let unmade = |error| Ended::from(Left::Failed(None, error));
    let (alone, Merged { tree, conflict }) = merge(dir, accepted, &file.tip).map_err(unmade)?;
    if let Some(left) = conflict {
        let merged = alone.into_iter().filter(|f| !left.contains(f)).collect();
        return Err(Left::Conflict { by, merged, left }.into());
    }
    let (tree, formatting) = formatted(dir, tree, &alone);
    let soon = crate::tokens::now() + (minute() * READS).as_secs();
    let brief = Bounds {
        until: Some(bounds.until.map_or(soon, |end| end.min(soon))),
        ..bounds
    };
    let (title, body) = brief
        .reread(|| worktree::described(dir, target))
        .await
        .map_err(failed(None))?;
    let commit = commit_tree(dir, &tree, &[accepted, &file.tip], MESSAGE).map_err(unmade)?;
    let merge = Merge {
        commit,
        main: file.tip.clone(),
        by,
        conflicted: alone,
    };
    let args = SubmitArgs {
        holder: super::Holder::default(),
        summary: Some(summary(&title, &body, &merge)),
        adopt: Vec::new(),
        commit: None,
        usage: None,
    };
    // Without the note, a later claim would take this merge for an agent's: no note, no push.
    let note = format!("{PUSHING}{}: {merge}{formatting}", merge.commit);
    if let Err(error) = held.add_note(note).await {
        return Err(unmade(error));
    }
    let brief = Bounds {
        own: Some(Own::Submits(&merge.commit)),
        ..brief
    };
    let ready = match prepared(held, &args, None, brief).await {
        Ok(ready) => ready,
        Err(stopped) => return Err(failed(Some(merge))(stopped)),
    };
    match checked(dir, target, &ready, &merge.commit, bounds).await {
        Ok(None) => Ok((merge, ready, args)),
        Ok(Some(why)) => Err(Left::Checks(merge, why).into()),
        Err(stopped) => Err(failed(Some(merge))(stopped)),
    }
}

fn version() -> Result<String, Error> {
    let said = mergiraf(&["--version"])?;
    let said = String::from_utf8_lossy(&said);
    Ok(said.lines().next().unwrap_or_default().trim().to_owned())
}

fn mergiraf(args: &[&str]) -> Result<Vec<u8>, Error> {
    let shown = format!("{MERGIRAF} {}", args.join(" "));
    let out = Spec::new(MERGIRAF)
        .args(args)
        .start(&shown, Mode::run(Class::Probe))?;
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(Error::Tool {
            command: shown,
            why: format!("{}: {}", out.status, git::stderr(&out)),
        }),
    }
}

/// The files Git alone leaves in conflict, then the merge with Mergiraf, both in memory.
/// Mergiraf is given on the command line, so no machine's or repository's setting changes.
fn merge(dir: &Path, accepted: &Oid, main: &Oid) -> Result<(Vec<String>, Merged), Error> {
    let sides = [accepted.as_str(), main.as_str()];
    let alone = merged_with(dir, &[], &sides)?.conflict.unwrap_or_default();
    let listed = mergiraf(&["languages", "--gitattributes"])?;
    let attributes =
        tempfile::NamedTempFile::new().map_err(|e| Error::io(&std::env::temp_dir(), e))?;
    let io = |e| Error::io(attributes.path(), e);
    attributes.as_file().write_all(&listed).map_err(io)?;
    let file = format!("core.attributesFile={}", attributes.path().display());
    let merged = merged_with(dir, &["-c", DRIVER, "-c", &file], &sides)?;
    Ok((alone, merged))
}

/// A structural merge can leave imports wrapped differently than rustfmt would.
/// Keep each failure local to its file and its diagnostic in the push note, off the PR.
fn formatted(dir: &Path, mut tree: String, alone: &[String]) -> (String, String) {
    let mut note = String::new();
    for path in alone.iter().filter(|path| path.ends_with(".rs")) {
        match rustfmt(dir, &tree, path) {
            Ok(Some(updated)) => {
                tree = updated;
                note.push_str(&format!("; rustfmt formatted {path}"));
            }
            Ok(None) => note.push_str(&format!("; rustfmt left {path} unchanged")),
            Err(error) => note.push_str(&format!("; kept Mergiraf's {path} ({error})")),
        }
    }
    (tree, note)
}

fn rustfmt(dir: &Path, tree: &str, path: &str) -> Result<Option<String>, Error> {
    let (mode, source) = git::regular(dir, path, tree)?;
    let edition = edition(dir, tree, path)?;
    let settings = settings(dir, tree, path)?;
    let mut command = Spec::new("rustfmt");
    command
        .current_dir(settings.path())
        .env_remove("RUSTUP_TOOLCHAIN")
        .args(["--emit", "stdout"]);
    if let Some(edition) = edition {
        command.arg("--edition").arg(edition);
    }
    let out = command.start(
        "rustfmt",
        Mode::Run {
            class: Class::Probe,
            shorter: None,
            stdin: Some(&source),
        },
    )?;
    if !out.status.success() {
        // Skip rustup progress and source excerpts. Keep just the diagnostic heading.
        let stderr = git::stderr(&out);
        let heading = stderr.lines().find(|line| line.starts_with("error"));
        return Err(Error::Tool {
            command: "rustfmt".to_owned(),
            why: match heading {
                Some(line) => format!("{}: {line}", out.status),
                None => out.status.to_string(),
            },
        });
    }
    if out.stdout == source {
        return Ok(None);
    }
    let blob = git::blob(dir, &out.stdout)?;
    let entry = format!("{mode},{blob},{path}");
    git::edited_tree(dir, tree, &[&entry], &[]).map(Some)
}

/// Let rustup and rustfmt discover the nearest merged settings without following checkout links.
fn settings(dir: &Path, tree: &str, path: &str) -> Result<tempfile::TempDir, Error> {
    use std::os::unix::fs::PermissionsExt;

    let settings = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|e| Error::io(&std::env::temp_dir(), e))?;
    for names in [
        ["rust-toolchain", "rust-toolchain.toml"],
        [".rustfmt.toml", "rustfmt.toml"],
    ] {
        'nearest: for parent in Path::new(path).ancestors().skip(1) {
            for name in names {
                let file = parent.join(name);
                if let Some((_, bytes)) =
                    git::regular_if_present(dir, &file.to_string_lossy(), tree)?
                {
                    std::fs::write(settings.path().join(name), bytes)
                        .map_err(|e| Error::io(&file, e))?;
                    break 'nearest;
                }
            }
        }
    }
    Ok(settings)
}

/// stdin has no Cargo edition. Follow an inherited edition up to the workspace.
fn edition(dir: &Path, tree: &str, path: &str) -> Result<Option<String>, Error> {
    let mut inherited = false;
    for parent in Path::new(path).ancestors().skip(1) {
        let manifest = parent.join("Cargo.toml");
        let Some((_, bytes)) = git::regular_if_present(dir, &manifest.to_string_lossy(), tree)?
        else {
            continue;
        };
        // Display includes the offending source line, which does not belong in a claim note.
        let cargo: toml::Table = toml::from_slice(&bytes).map_err(|e| {
            Error::Input(format!(
                "{}: invalid TOML: {}",
                manifest.display(),
                e.message()
            ))
        })?;
        if !inherited && let Some(package) = cargo.get("package") {
            match package.get("edition") {
                Some(toml::Value::String(value)) => return Ok(Some(value.clone())),
                Some(_) => inherited = true,
                None => return Ok(None),
            }
        }
        if let Some(workspace) = cargo.get("workspace") {
            return Ok(workspace
                .get("package")
                .and_then(|p| p.get("edition"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned));
        }
    }
    Ok(None)
}

/// Waits for the required checks on `head`, read as ship reads them and for as long, or to the
/// lease's end. `None` once they have passed.
async fn checked(
    dir: &Path,
    target: &Target,
    (body, ..): &Ready,
    head: &Oid,
    bounds: Bounds<'_>,
) -> Result<Option<Unpassed>, Pushing> {
    let repo = &target.repository;
    let types::ResultBody::Submission(types::ResultBodySubmission {
        revision: RevisionBody::PullBody(pull),
        ..
    }) = body
    else {
        return Err(Error::Input("cm's merge has no pull request".to_owned()).into());
    };
    let number = number(&pull.pull, repo).ok_or_else(|| {
        Error::Input(format!(
            "the pull request {} is not one of {repo}",
            pull.pull
        ))
    })?;
    let forge = Forge {
        dir,
        repo: repo.clone(),
        number,
    };
    let minute = minute();
    let deadline = Instant::now() + minute * MINUTES;
    let mut stuck = false;
    loop {
        let look = look(&forge, head);
        bounds.uncancelled()?;
        // Just after the push, GitHub can still show the conflict the push ended.
        let again = std::mem::replace(&mut stuck, matches!(look, Ok(Look::Unrunnable)));
        let waiting = match look {
            Ok(Look::Unrunnable) if again => return Ok(Some(Unpassed::Unrunnable)),
            Ok(Look::Unrunnable) => Unpassed::Unrunnable.to_string(),
            Ok(Look::Passed) => return Ok(None),
            Ok(Look::Unpassed(why)) => return Ok(Some(why)),
            Ok(Look::Waiting(names)) => {
                let names: Vec<_> = names.into_iter().collect();
                format!("waiting for {}", names.join(", "))
            }
            Err(Failed::Other(why)) => why,
            Err(auth @ Failed::Auth(_)) => return Err(Error::Input(auth.to_string()).into()),
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || bounds.until.is_some_and(|end| crate::tokens::now() >= end) {
            return Ok(Some(Unpassed::Late(waiting)));
        }
        tokio::time::sleep(left.min(minute)).await;
        bounds.uncancelled()?;
    }
}

enum Look {
    Passed,
    /// The required checks that are running or have yet to report.
    Waiting(BTreeSet<String>),
    /// It conflicts, and GitHub has started nothing on it.
    Unrunnable,
    Unpassed(Unpassed),
}

/// One read of the pull request and its required checks. The checks are read by the pull
/// request's number, so what they decide counts only if it is still at `head` after them.
fn look(forge: &Forge<'_>, head: &Oid) -> Result<Look, Failed> {
    let at_head = || {
        let pull = forge.pull()?;
        let moved = pull.state != State::Open || pull.head_ref_oid != head.as_str();
        Ok::<_, Failed>(match moved {
            true => Err(Look::Unpassed(Unpassed::Moved(pull.described()))),
            false => Ok(pull),
        })
    };
    let pull = match at_head()? {
        Ok(pull) => pull,
        Err(moved) => return Ok(moved),
    };
    // The rules name a check before it reports: a head just pushed shows none.
    let rules = forge.rules(&pull)?;
    let checks = forge.checks(&rules)?;
    let unreported = checks.is_empty();
    let mut missing = rules.required();
    // Two jobs can share a name, so one that passed says nothing of one still running.
    let mut pending = BTreeSet::new();
    let mut failed = Vec::new();
    for check in checks {
        missing.remove(&check.name);
        match check.bucket.as_str() {
            "pending" => {
                pending.insert(check.name);
            }
            "fail" | "cancel" => failed.push(match check.link.as_str() {
                "" => format!("{} {}", check.name, check.state),
                link => format!("{} {} at {link}", check.name, check.state),
            }),
            _ => {}
        }
    }
    missing.append(&mut pending);
    if failed.is_empty() && !missing.is_empty() {
        // GitHub starts no run on a pull request that conflicts. One already started goes on.
        let stuck = unreported && pull.mergeable == Mergeable::Conflicting;
        return Ok(match stuck && forge.runs(head)?.is_empty() {
            true => Look::Unrunnable,
            false => Look::Waiting(missing),
        });
    }
    let pull = match at_head()? {
        Ok(pull) => pull,
        Err(moved) => return Ok(moved),
    };
    if !failed.is_empty() {
        return Ok(Look::Unpassed(Unpassed::Failed(failed)));
    }
    let now = forge.rules(&pull)?;
    Ok(match now == rules {
        true => Look::Passed,
        false => Look::Waiting(now.required()),
    })
}

/// The agent's merge at `HEAD` with cm's own behind it as a second parent, its files unchanged,
/// so that the branch fast-forwards. `HEAD` moves to it.
pub(super) fn joined(dir: &Path, head: &Oid, tried: &Oid) -> Result<Oid, Error> {
    if git::ancestor(dir, tried, head)? {
        return Ok(head.clone());
    }
    let tree = git(dir, &["rev-parse", &format!("{head}^{{tree}}")])?;
    let joined = commit_tree(dir, &tree, &[head, tried], MESSAGE)?;
    git(dir, &["merge", "--quiet", "--ff-only", joined.as_str()])?;
    Ok(joined)
}

/// The pull request's own title and body, with the merge's section in place of an earlier one
/// and before any `Changelog:` lines.
fn summary(title: &str, body: &str, merge: &Merge) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut earlier = false;
    let own = |(at, line): &(usize, &str)| *at > 0 || *line != title;
    for (_, line) in body.lines().enumerate().filter(own) {
        if line.starts_with("## ") || line.starts_with("Changelog:") {
            earlier = line.trim_end() == SECTION;
        }
        if !earlier {
            kept.push(line);
        }
    }
    let end = (kept.iter().position(|l| l.starts_with("Changelog:"))).unwrap_or(kept.len());
    let (before, after) = kept.split_at(end);
    let section = format!(
        "{SECTION}\n\n`cm` made this merge itself, with no agent: {merge}. The pull request's required checks judge it."
    );
    [title, &before.join("\n"), &section, &after.join("\n")]
        .map(str::trim)
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::{Merge, summary};
    use crate::git::Oid;

    #[test]
    fn the_section_replaces_an_earlier_one_and_stays_before_the_changelog() {
        let merge = Merge {
            commit: Oid::parse(&"a".repeat(40)).unwrap(),
            main: Oid::parse(&"b".repeat(40)).unwrap(),
            by: "mergiraf 0.20.0".to_owned(),
            conflicted: vec!["src/lib.rs".to_owned(), "src/main.rs".to_owned()],
        };
        let section = format!(
            "## Merge with main\n\n`cm` made this merge itself, with no agent: main's {} with mergiraf 0.20.0; Git alone conflicts in src/lib.rs, src/main.rs. The pull request's required checks judge it.",
            "b".repeat(40)
        );
        for (body, want) in [
            ("", format!("Title\n\n{section}")),
            ("Title\n\nWhy.", format!("Title\n\nWhy.\n\n{section}")),
            (
                "Title\n\nWhy.\n\n## Merge with main\n\nold\n\n## Validation\n\nran\n\nChangelog: Fixed: x\nChangelog: Added: y",
                format!(
                    "Title\n\nWhy.\n\n## Validation\n\nran\n\n{section}\n\nChangelog: Fixed: x\nChangelog: Added: y"
                ),
            ),
            (
                "Why.\n\n## Merge with main\n\nold\n\nChangelog: Fixed: x",
                format!("Title\n\nWhy.\n\n{section}\n\nChangelog: Fixed: x"),
            ),
        ] {
            assert_eq!(summary("Title", body, &merge), want, "{body}");
        }
    }
}
