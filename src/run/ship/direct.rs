//! A direct landing, for a repository whose main grants it: the reviewed head's changes put
//! on main as one commit and pushed without force, then the named workflows' runs on that
//! commit waited for. A red run lands a revert as a new commit and ends in a conflict, as a
//! queue's failed checks do: the card goes to its merge worker, and no review round is spent.
//! Each push goes on a main that grants it: the file is read again on the commit's own parent.
//! Before each push a note names the commit, so a pass after a crash finds what landed and
//! never lands it twice. Once the runs pass, ship closes the pull request only if its head and
//! base still match the review. After a revert it stays open for the merge that follows.

mod paths;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use self::paths::Paths;
use super::Step;
use super::forge::{Forge, Listed, Pull, State};
use super::{BROKEN, CLOSED, CONFLICT, End, Halt, MOVED, Mark, Pass};
use crate::error::{DIRECT_GRANT, Error};
use crate::git::{self, Oid, Pushed};
use crate::work::direct_grant;

/// What `[lanes.ship]` says of a landing. Whether a repository is landed directly, and which
/// runs that waits for, its own main says.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Landings {
    /// How many minutes a direct landing waits for its runs.
    pub wait_minutes: u32,
    /// Failed checks whose underlying jobs ship inspects on the queue, by `owner/name` in
    /// lowercase.
    pub summaries: BTreeMap<String, String>,
}

impl Default for Landings {
    fn default() -> Self {
        Self {
            wait_minutes: 45,
            summaries: BTreeMap::new(),
        }
    }
}

/// Minutes to allow a run to appear unless its paths exclude the push.
const GRACE: u32 = 5;

/// The one branch a direct landing writes, whatever the pull request's base says.
const MAIN: &str = "main";

/// Before the landing's push: `landing <R> on main as <C> after <tip>`.
const LANDING: &str = "landing ";
/// Before the revert's push: `reverting <C> as <V>: <why>`.
const REVERTING: &str = "reverting ";
/// The receipt, once the runs passed.
const LANDED: &str = "landed ";

/// A landing note, read back.
struct Landing {
    head: String,
    branch: String,
    landed: Oid,
    after: Oid,
}

fn landing(text: &str) -> Option<Landing> {
    let (head, rest) = text.strip_prefix(LANDING)?.split_once(" on ")?;
    let (branch, rest) = rest.split_once(" as ")?;
    let (landed, after) = rest.split_once(" after ")?;
    Some(Landing {
        head: head.to_owned(),
        branch: branch.to_owned(),
        landed: Oid::parse(landed).ok()?,
        after: Oid::parse(after).ok()?,
    })
}

/// A reverting note, read back: the landed commit, its revert and why.
fn reverting(text: &str) -> Option<(&str, Oid, &str)> {
    let (landed, rest) = text.strip_prefix(REVERTING)?.split_once(" as ")?;
    let (revert, why) = rest.split_once(": ")?;
    Some((landed, Oid::parse(revert).ok()?, why))
}

/// How a landing main no longer holds ends: the run that failed and the revert.
fn broken(why: &str, revert: &Oid) -> End {
    End::Conflict(format!("{BROKEN}{why}; reverted as {revert}"))
}

/// A merge made in memory.
pub(crate) struct Merged {
    /// On a conflict, the files in it hold their conflict markers.
    pub tree: String,
    /// The files in conflict, or `None` for a clean merge. Git can report a conflict that is
    /// in no one file, so an empty list is still a conflict.
    pub conflict: Option<Vec<String>>,
}

/// `git merge-tree --write-tree` with `args`.
pub(in crate::run) fn merged(dir: &std::path::Path, args: &[&str]) -> Result<Merged, Error> {
    merged_with(dir, &[], args)
}

/// [`merged`] with `config`, Git's own `-c` options, for this one command.
pub(crate) fn merged_with(
    dir: &std::path::Path,
    config: &[&str],
    args: &[&str],
) -> Result<Merged, Error> {
    let mut all = config.to_vec();
    all.extend(["merge-tree", "--write-tree", "--name-only", "--no-messages"]);
    all.extend_from_slice(args);
    let out = git::run(dir, &all)?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines().map(str::to_owned);
    match (out.status.code(), lines.next()) {
        (Some(code @ (0 | 1)), Some(tree)) => Ok(Merged {
            tree,
            conflict: (code == 1).then(|| lines.collect()),
        }),
        _ => Err(Error::Tool {
            command: format!("git merge-tree --write-tree {}", args.join(" ")),
            why: git::stderr(&out),
        }),
    }
}

/// The merged tree, or `None` for a conflict.
fn merge_tree(dir: &std::path::Path, args: &[&str]) -> Result<Option<String>, Error> {
    let Merged { tree, conflict } = merged(dir, args)?;
    Ok(conflict.is_none().then_some(tree))
}

fn tree_of(dir: &std::path::Path, commit: &Oid) -> Result<String, Error> {
    git::git(dir, &["rev-parse", &format!("{commit}^{{tree}}")])
}

/// Whether `tip`, just fetched, holds `commit`. A commit the clone lacks is one it does not:
/// `rev-parse --verify` exits 1 for it, where `merge-base` would fail.
fn holds(dir: &std::path::Path, commit: &Oid, tip: &Oid) -> Result<bool, Error> {
    let object = format!("{commit}^{{commit}}");
    Ok(
        git::holds(dir, &["rev-parse", "--verify", "--quiet", &object])?
            && git::ancestor(dir, commit, tip)?,
    )
}

/// One commit of `tree` on `parents`.
pub(crate) fn commit_tree(
    dir: &std::path::Path,
    tree: &str,
    parents: &[&Oid],
    message: &str,
) -> Result<Oid, Error> {
    let mut args = vec!["commit-tree", tree, "-m", message];
    for parent in parents {
        args.extend(["-p", parent.as_str()]);
    }
    let made = git::git(dir, &args)?;
    Oid::parse(&made).map_err(|why| Error::Tool {
        command: "git commit-tree".to_owned(),
        why,
    })
}

/// How a completed run ended, as far as the landing goes.
enum Ended {
    Passed,
    /// The run's checks failed. Only a landing of our own is reverted.
    Red,
    /// Neither passed nor failed, such as a run cancelled by a later push: a person decides.
    Unsettled,
}

fn ended(conclusion: &str) -> Ended {
    match conclusion {
        "success" | "neutral" | "skipped" => Ended::Passed,
        "failure" | "timed_out" | "startup_failure" => Ended::Red,
        _ => Ended::Unsettled,
    }
}

/// What the runs on the landed commit show.
enum Runs {
    /// Run results for the receipt. Path exclusions are noted on the first listing.
    Passed(Vec<String>),
    /// The first red run, naming the workflow and commit.
    Red(String),
}

pub(super) enum Exposure {
    NoPush,
    OffMain,
    Landed(Oid),
}

/// A later revert settles only its own landing. Use the same test for
/// ship's fetched main and for comparisons made without a checkout.
pub(super) fn exposure(
    gate: &super::Queue<'_>,
    mut on_main: impl FnMut(&Oid) -> Result<bool, Error>,
) -> Result<Exposure, Error> {
    let mut result = Exposure::NoPush;
    for landing in landings(gate.notes, gate.head) {
        result = Exposure::OffMain;
        if on_main(&landing.landed)? {
            if let Some((revert, _)) = reverted(gate.notes, &landing.landed)
                && on_main(&revert)?
            {
                continue;
            }
            return Ok(Exposure::Landed(landing.landed));
        }
    }
    Ok(result)
}

fn landings<'a>(notes: &'a [String], head: &'a str) -> impl Iterator<Item = Landing> + 'a {
    notes
        .iter()
        .rev()
        .filter_map(|text| landing(text))
        .filter(move |l| l.head == head && l.branch == MAIN)
}

/// The newest revert noted for `landed`: the revert and why.
fn reverted(notes: &[String], landed: &Oid) -> Option<(Oid, String)> {
    notes.iter().rev().find_map(|note| {
        let (of, revert, why) = reverting(note)?;
        (of == landed.as_str()).then(|| (revert, why.to_owned()))
    })
}

impl Pass<'_> {
    /// The direct landing's pass, ended as the queue's is.
    pub(super) async fn direct(mut self, workflows: Vec<String>, wait: u32) -> Result<End, Error> {
        let end = self.land(workflows, wait).await;
        Self::ended(end)
    }

    /// The landing on main a landing note names that main holds, if any. Every note counts:
    /// an ask closes none of them. A note naming another branch is not this script's.
    fn landed(&self, tip: &Oid) -> Result<Option<Landing>, Error> {
        for landing in landings(&self.notes, self.head()) {
            if holds(self.forge.dir, &landing.landed, tip)? {
                return Ok(Some(landing));
            }
        }
        Ok(None)
    }

    /// Reuse one freshly fetched main for every submission in a clear.
    pub(super) fn check_direct(
        &self,
        gate: &super::Queue<'_>,
        main: &mut Option<Oid>,
    ) -> Result<bool, Halt> {
        let dir = self.forge.dir;
        let exposure = exposure(gate, |commit| {
            let tip = match main {
                Some(tip) => tip,
                None => main.insert(git::main_tip(dir)?),
            };
            holds(dir, commit, tip)
        })?;
        match exposure {
            Exposure::NoPush => Ok(false),
            Exposure::OffMain => Ok(true),
            Exposure::Landed(commit) => Err(Halt::Out(format!(
                "The change landed as {commit}. Check its runs before retrying."
            ))),
        }
    }

    async fn after_revert(&self, why: &str, revert: &Oid) -> Result<End, Halt> {
        let pull = self.patient(Step::Pull, Forge::pull).await?;
        if !self.queue().settled(&pull, false) {
            return Err(Halt::Out(format!(
                "Reverted as {revert}. Check the pull request before retrying. {}",
                pull.described()
            )));
        }
        self.clear_queue(&pull, false).await?;
        Ok(broken(why, revert))
    }

    /// `R` in the clone, from the pull request's ref or by its id.
    fn fetch_reviewed(&self) -> Result<(), Error> {
        let dir = self.forge.dir;
        git::fetch(dir, &format!("refs/pull/{}/head", self.forge.number))?;
        let object = format!("{}^{{commit}}", self.reviewed);
        if !git::holds(dir, &["rev-parse", "--verify", "--quiet", &object])? {
            git::fetch(dir, self.head())?;
        }
        Ok(())
    }

    /// Recover the workflow list the push used, even if main has since
    /// changed the grant. An unproved range keeps the current list and grace.
    async fn land(&mut self, workflows: Vec<String>, wait: u32) -> Result<End, Halt> {
        let mut pull = self.patient(Step::Pull, Forge::pull).await?;
        let tip = git::remote_tip(self.forge.dir, MAIN)?;
        let (landing, pushed) = match self.landed(&tip)? {
            Some(landing) => (landing, None),
            None => match self.put(&mut pull, &workflows, wait).await? {
                Ok((landing, names)) => (landing, Some(names)),
                Err(end) => {
                    if matches!(end, End::Fix(_) | End::Conflict(_)) {
                        self.clear_queue(&pull, false).await?;
                    }
                    return Ok(end);
                }
            },
        };
        if let Some((revert, why)) = reverted(&self.notes, &landing.landed) {
            let tip = git::remote_tip(self.forge.dir, MAIN)?;
            if holds(self.forge.dir, &revert, &tip)? {
                return self.after_revert(&why, &revert).await;
            }
            return self.revert(&landing, why).await;
        }
        let (workflows, after) = match pushed {
            Some(names) => (names, Some(&landing.after)),
            None if paths::verified_parent(self.forge.dir, &landing.landed, &landing.after)
                && let Some(grant) = self.grant(&landing.after)? =>
            {
                (grant.workflows, Some(&landing.after))
            }
            None => (workflows, None),
        };
        match self.runs(&landing.landed, after, &workflows, wait).await? {
            Runs::Red(why) => self.revert(&landing, why).await,
            Runs::Passed(runs) => self.shipped(&landing, &runs).await,
        }
    }

    /// Only the open, reviewed pull request can still be landed.
    async fn before_landing(
        &mut self,
        pull: &Pull,
        workflows: &[String],
        wait: u32,
    ) -> Result<Option<End>, Halt> {
        match pull.state {
            State::Merged => {
                // A maintainer's merge has no landing note and is never ours to revert.
                let end = self
                    .patient(Step::VerifyMerge, |_| {
                        self.verified_merge(pull).map_err(super::Failed::Other)
                    })
                    .await?;
                if let End::Accept(merge) = &end
                    && let Runs::Red(why) = self.runs(merge, None, workflows, wait).await?
                {
                    return Ok(Some(End::Ask(format!(
                        "{why}. The maintainer merged this pull request and decides whether to revert it."
                    ))));
                }
                return Ok(Some(end));
            }
            State::Closed => return Ok(Some(End::Fix(CLOSED.to_owned()))),
            State::Open => {}
        }
        if pull.head_ref_oid != self.head() {
            return Ok(Some(End::Fix(MOVED.to_owned())));
        }
        // The review read the diff against the pull request's base, and the landing goes only
        // to main: a retargeted pull request lands nothing.
        if pull.base_ref_name != MAIN {
            return Err(Halt::Out(format!(
                "the pull request's base is {}, and a direct landing goes only to {MAIN}: nothing landed",
                pull.base_ref_name
            )));
        }
        Ok(None)
    }

    /// The reviewed head's changes on main's tip as one commit, noted, then pushed without
    /// force; once more if main moved. With it, the workflows its parent names.
    async fn put(
        &mut self,
        pull: &mut Pull,
        workflows: &[String],
        wait: u32,
    ) -> Result<Result<(Landing, Vec<String>), End>, Halt> {
        if let Some(end) = self.before_landing(pull, workflows, wait).await? {
            return Ok(Err(end));
        }
        self.fetch_reviewed()?;
        let dir = self.forge.dir;
        let subject = (pull.title.as_deref())
            .filter(|t| !t.trim().is_empty())
            .map_or_else(
                || format!("Land pull request #{}", self.forge.number),
                str::to_owned,
            );
        let message = format!(
            "{subject}\n\nCard: {}\nPull request: {}#{}\nReviewed head: {}",
            self.card, self.forge.repo, self.forge.number, self.reviewed
        );
        for _ in 0..2 {
            let tip = git::remote_tip(dir, MAIN)?;
            let Some(grant) = self.grant(&tip)? else {
                return Ok(Err(End::Release(format!(
                    "{MAIN} at {tip} no longer holds {DIRECT_GRANT}, so nothing landed: given back to ship through the merge queue"
                ))));
            };
            let Some(tree) = merge_tree(dir, &[tip.as_str(), self.head()])? else {
                return Ok(Err(End::Conflict(CONFLICT.to_owned())));
            };
            if let Some(paths) = grant.by_hand(dir, &tip, &self.reviewed)? {
                *pull = self.patient(Step::Pull, Forge::pull).await?;
                if let Some(end) = self.before_landing(pull, &grant.workflows, wait).await? {
                    return Ok(Err(end));
                }
                return Ok(Err(
                    self.by_hand(format!("{}{paths}", super::reserved_paths()))
                ));
            }
            if tree == tree_of(dir, &tip)? {
                return Err(Halt::Out(format!(
                    "{MAIN} at {tip} already holds every change of {}: nothing to land",
                    self.reviewed
                )));
            }
            if grant.one_at_a_time
                && !grant.workflows.is_empty()
                && self.wait_turn(&grant.workflows, wait).await?
            {
                *pull = self.patient(Step::Pull, Forge::pull).await?;
                if let Some(end) = self.before_landing(pull, &grant.workflows, wait).await? {
                    return Ok(Err(end));
                }
            }
            let landed = commit_tree(dir, &tree, &[&tip], &message)?;
            self.note(format!(
                "{LANDING}{} on {MAIN} as {landed} after {tip}",
                self.reviewed
            ))
            .await?;
            self.mark(Mark::Set).await?;
            if self.push(&landed, &tip)? {
                let landing = Landing {
                    head: self.head().to_owned(),
                    branch: MAIN.to_owned(),
                    landed,
                    after: tip,
                };
                return Ok(Ok((landing, grant.workflows)));
            }
        }
        Ok(Err(End::Release(format!(
            "{MAIN} moved on both pushes of the landing, so nothing landed: given back to land again"
        ))))
    }

    /// Pushes `commit`, made on `parent`, to main without force: whether it landed, or false
    /// when main moved first. Git refuses that itself, or the remote does when main moved
    /// after it was advertised; a push that fails any other way may still have landed, and
    /// main read back says which.
    fn push(&self, commit: &Oid, parent: &Oid) -> Result<bool, Halt> {
        self.check_cancelled()?;
        let dir = self.forge.dir;
        // Main is read back from origin's one fetch URL, so the push goes there too.
        crate::worktree::direct_destination(dir).map_err(|error| Halt::Out(error.to_string()))?;
        let error = match git::push_main(dir, commit) {
            Ok(Pushed::Landed) => return Ok(true),
            Ok(Pushed::Moved) => return Ok(false),
            Err(error) => error,
        };
        let read = git::remote_tip(dir, MAIN).and_then(|tip| Ok((holds(dir, commit, &tip)?, tip)));
        match read {
            Ok((true, _)) => Ok(true),
            Ok((false, tip)) if tip != *parent => Ok(false),
            Ok((false, _)) => Err(Halt::Out(format!(
                "the push of {commit} to {MAIN} failed, and {MAIN} does not hold it: {error}"
            ))),
            Err(read) => Err(Halt::Out(format!(
                "the push of {commit} to {MAIN} failed: {error}; {MAIN} could not be read back: {read}"
            ))),
        }
    }

    /// An older run can still be active after a newer one finishes. Its
    /// conclusion belongs to whoever pushed it, even when it fails. Return
    /// whether we waited long enough to need a fresh pull request read.
    async fn wait_turn(&mut self, workflows: &[String], wait: u32) -> Result<bool, Halt> {
        let start = self.now();
        self.deadline = start + self.minute.saturating_mul(wait);
        let mut noted = None;
        loop {
            let Some(run) = self
                .patient(Step::BlockingRun, |f| f.blocking_run(MAIN, workflows))
                .await?
            else {
                return Ok(noted.is_some() || self.now().duration_since(start) >= self.minute);
            };
            let blocking = format!("run {} of {} on {MAIN}", run.database_id, run.workflow_name);
            if self.now() >= self.deadline {
                return Err(Halt::Out(format!(
                    "{blocking} did not finish in {wait} minutes. Check the run before retrying the landing."
                )));
            }
            if noted != Some(run.database_id) {
                self.note(format!("waiting for {blocking} before landing"))
                    .await?;
                noted = Some(run.database_id);
            }
            self.wait().await;
        }
    }

    /// Only our own push has a known starting point. A listed run takes
    /// precedence over its paths even if a later listing omits it.
    async fn runs(
        &mut self,
        landed: &Oid,
        mut after: Option<&Oid>,
        workflows: &[String],
        wait: u32,
    ) -> Result<Runs, Halt> {
        if workflows.is_empty() {
            return Ok(Runs::Passed(vec![
                "no workflow named to wait for".to_owned(),
            ]));
        }
        let start = self.now();
        self.deadline = start + self.minute.saturating_mul(wait);
        let grace = self.minute.saturating_mul(GRACE);
        let mut paths = BTreeMap::new();
        let mut newest = BTreeMap::<_, Listed>::new();
        loop {
            let last = self.now() >= self.deadline;
            let listed = self.patient(Step::Workflows, |f| f.runs(landed)).await?;
            for run in listed {
                let name = &run.workflow_name;
                if workflows.contains(name)
                    && newest
                        .get(name)
                        .is_none_or(|old| run.database_id >= old.database_id)
                {
                    newest.insert(name.clone(), run);
                }
            }
            if let Some(parent) = after.take()
                && newest.len() < workflows.len()
            {
                paths = paths::for_push(self.forge.dir, landed, parent);
                let excluded: Vec<_> = workflows
                    .iter()
                    .filter(|name| {
                        !newest.contains_key(*name)
                            && matches!(paths.get(*name), Some(Paths::Excluded))
                    })
                    .map(|name| format!("{name}: excluded by paths"))
                    .collect();
                if !excluded.is_empty() {
                    let note = format!("runs on {landed}: {}", excluded.join("; "));
                    if !self.notes.contains(&note) {
                        self.note(note).await?;
                    }
                }
            }
            let mut passed = Vec::new();
            let mut pending = Vec::new();
            let mut missing = Vec::new();
            for name in workflows {
                let Some(run) = newest.get(name) else {
                    match paths.get(name).copied().unwrap_or(Paths::Unknown) {
                        Paths::Excluded => {}
                        _ if self.now().duration_since(start) < grace => pending.push(name.clone()),
                        Paths::Matched => missing.push(name.as_str()),
                        Paths::Unknown => passed.push(format!(
                            "{name}: no run after {GRACE} minutes, counted as passed"
                        )),
                    }
                    continue;
                };
                if run.status != "completed" {
                    pending.push(name.clone());
                    continue;
                }
                let (id, conclusion) = (run.database_id, &run.conclusion);
                match ended(conclusion) {
                    Ended::Passed => passed.push(format!("{name}: run {id} {conclusion}")),
                    Ended::Red => {
                        return Ok(Runs::Red(format!(
                            "run {id} of {name} on {landed} ended {conclusion}"
                        )));
                    }
                    Ended::Unsettled => {
                        return Err(Halt::Out(format!(
                            "landed as {landed}, and run {id} of {name} on it ended {conclusion}, neither passed nor failed: nothing was reverted"
                        )));
                    }
                }
            }
            if pending.is_empty() {
                if !missing.is_empty() {
                    return Err(Halt::Out(format!(
                        "landed as {landed}, but no run appeared for {} after {GRACE} minutes. The changed paths match. Check the workflows before retrying ship.",
                        missing.join(", ")
                    )));
                }
                if passed.is_empty() {
                    passed.push("no runs required by paths".to_owned());
                }
                return Ok(Runs::Passed(passed));
            }
            if last {
                return Err(Halt::Out(format!(
                    "landed as {landed}, and the runs of {} on it did not finish in {wait} minutes",
                    pending.join(", ")
                )));
            }
            self.wait().await;
        }
    }

    /// The landing's revert, as a new commit on main's tip, noted, then pushed without force;
    /// once more if main moved. The gate ends in a conflict with `why`.
    async fn revert(&mut self, landing: &Landing, why: String) -> Result<End, Halt> {
        let (dir, landed) = (self.forge.dir, &landing.landed);
        let message = format!("Revert {landed}\n\nThis reverts commit {landed}: {why}.");
        for _ in 0..2 {
            let tip = git::remote_tip(dir, MAIN)?;
            // A pass started again without the grant would take the queue and leave main broken,
            // so a person decides.
            direct_grant(dir, &self.forge.repo, &tip).map_err(|error| {
                Halt::Out(format!(
                    "{why}, and nothing was reverted: {error}. Revert {landed} through a pull request, or put a {DIRECT_GRANT} that grants it back on {MAIN} and ship reverts it"
                ))
            })?;
            let args = [
                "--merge-base",
                landed.as_str(),
                tip.as_str(),
                landing.after.as_str(),
            ];
            let Some(tree) = merge_tree(dir, &args)? else {
                return Err(Halt::Out(format!(
                    "{why}, and its revert conflicts with {MAIN} at {tip}: nothing was reverted"
                )));
            };
            let revert = commit_tree(dir, &tree, &[&tip], &message)?;
            self.note(format!("{REVERTING}{landed} as {revert}: {why}"))
                .await?;
            if self.push(&revert, &tip)? {
                let read = git::remote_tip(dir, MAIN)?;
                if !holds(dir, &revert, &read)? {
                    return Err(Halt::Out(format!(
                        "{why}. Main at {read} does not show revert {revert}. Check the push before retrying."
                    )));
                }
                return self.after_revert(&why, &revert).await;
            }
        }
        Ok(End::Release(format!(
            "{why}, and {MAIN} moved on both pushes of its revert: given back to revert again"
        )))
    }

    /// Once the runs pass, prove the tree and the forge's main, close the unchanged pull
    /// request with a comment naming the commit, and note the receipt.
    async fn shipped(&mut self, landing: &Landing, runs: &[String]) -> Result<End, Halt> {
        let (dir, landed, after) = (self.forge.dir, &landing.landed, &landing.after);
        let parent = git::commit(dir, &format!("{landed}^"))?;
        let tree = tree_of(dir, landed)?;
        self.fetch_reviewed()?;
        let put = merge_tree(dir, &[after.as_str(), self.head()])?;
        if parent != *after || put.as_deref() != Some(tree.as_str()) {
            return Err(Halt::Out(format!(
                "landed as {landed}, whose tree is not the reviewed head {} put on {after}",
                self.reviewed
            )));
        }
        // Origin may be a mirror of the repository: the forge's own main must hold it.
        let confirmed = self
            .patient(Step::VerifyLanding, |f| match f.holds(MAIN, landed) {
                Err(super::Failed::Other(why)) if why.contains("HTTP 404") => {
                    eprintln!("cm run: ship: {why}");
                    Ok(false)
                }
                result => result,
            })
            .await?;
        if !confirmed {
            return Err(Halt::Out(format!(
                "landed as {landed} through origin, and {}'s {MAIN} does not hold it",
                self.forge.repo
            )));
        }
        let pull = self.patient(Step::Pull, Forge::pull).await?;
        let closed = match pull.state {
            State::Open => {
                if pull.head_ref_oid != self.head() || pull.base_ref_name != MAIN {
                    return Err(Halt::Out(format!(
                        "The reviewed head {} landed on {MAIN} as {landed} and its runs passed. \
                         Pull request #{} remains open with head {} and base {}. \
                         Review the changes before closing it.",
                        self.reviewed, self.forge.number, pull.head_ref_oid, pull.base_ref_name
                    )));
                }
                let comment = format!("Landed on {MAIN} as {landed}, and the runs on it passed.");
                if let Err(why) = self.write(|f| f.close(&comment))? {
                    return Err(Halt::Out(format!(
                        "landed as {landed} and its runs passed, but the pull request could not be closed: {why}"
                    )));
                }
                "the pull request closed"
            }
            State::Closed | State::Merged => "the pull request was already closed",
        };
        self.note(format!(
            "{LANDED}{} on {MAIN} as {landed}, its changes on {after}; {}; {closed}",
            self.reviewed,
            runs.join("; ")
        ))
        .await?;
        Ok(End::Accept(landed.clone()))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_landing_note_reads_back_as_written() {
        let (r, c, m) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let note = format!("landing {r} on main as {c} after {m}");
        let read = super::landing(&note).unwrap();
        assert_eq!(
            (read.head.as_str(), read.branch.as_str()),
            (r.as_str(), "main")
        );
        assert_eq!(
            (read.landed.as_str(), read.after.as_str()),
            (c.as_str(), m.as_str())
        );
        let note = format!("reverting {c} as {m}: run 9 of cm API on {c} ended failure");
        let (of, revert, why) = super::reverting(&note).unwrap();
        assert_eq!((of, revert.as_str()), (c.as_str(), m.as_str()));
        assert_eq!(why, format!("run 9 of cm API on {c} ended failure"));
    }
}
