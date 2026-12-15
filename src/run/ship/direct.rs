//! A direct landing, for a repository the settings name direct: the reviewed head's changes put
//! on the base branch as one commit and pushed without force, then the named workflows' runs on
//! that commit waited for. A red run lands a revert as a new commit and sends the card back to
//! its builder. Before each push a note names the commit, so a pass after a crash finds what
//! landed and never lands it twice. The pull request only carried the review: it is closed once
//! the runs pass, and stays open after a revert for the builder's next submission.

use std::collections::BTreeMap;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::forge::{Forge, Pull, State};
use super::{CLOSED, CONFLICT, End, Halt, MOVED, Pass};
use crate::error::Error;
use crate::git::{self, Oid, Pushed};

/// The repositories ship lands directly, by `owner/name` in lowercase, each with the names of
/// the workflows whose runs it waits for, and how many minutes it waits.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Directs {
    pub wait_minutes: u32,
    pub repositories: BTreeMap<String, Vec<String>>,
}

impl Directs {
    pub fn is_empty(&self) -> bool {
        self.repositories.is_empty()
    }

    /// The workflows to wait for, when `repo` is landed directly.
    pub(super) fn workflows(&self, repo: &str) -> Option<&[String]> {
        (self.repositories.get(&repo.to_ascii_lowercase())).map(Vec::as_slice)
    }
}

/// How many minutes a named workflow may show no run on the landed commit before it counts as
/// passed: its path filters matched nothing, so it starts none.
const GRACE: u32 = 5;

/// Before the landing's push: `landing <R> on <branch> as <C> after <tip>`.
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

/// `git merge-tree --write-tree` with `args`: the tree, or `None` for a conflict.
fn merge_tree(dir: &std::path::Path, args: &[&str]) -> Result<Option<String>, Error> {
    let mut all = vec!["merge-tree", "--write-tree"];
    all.extend_from_slice(args);
    let out = git::run(dir, &all)?;
    let first = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(str::to_owned);
    match (out.status.code(), first) {
        (Some(0), Some(tree)) => Ok(Some(tree)),
        (Some(1), _) => Ok(None),
        _ => Err(Error::Tool {
            command: format!("git merge-tree --write-tree {}", args.join(" ")),
            why: git::stderr(&out),
        }),
    }
}

fn tree_of(dir: &std::path::Path, commit: &Oid) -> Result<String, Error> {
    git::git(dir, &["rev-parse", &format!("{commit}^{{tree}}")])
}

/// One commit of `tree` on `parent`.
fn commit_tree(
    dir: &std::path::Path,
    tree: &str,
    parent: &Oid,
    message: &str,
) -> Result<Oid, Error> {
    let made = git::git(
        dir,
        &["commit-tree", tree, "-p", parent.as_str(), "-m", message],
    )?;
    Oid::parse(&made).map_err(|why| Error::Tool {
        command: "git commit-tree".to_owned(),
        why,
    })
}

/// What the runs on the landed commit show.
enum Runs {
    /// Each workflow's line for the receipt.
    Passed(Vec<String>),
    Pending(Vec<String>),
    /// The first red run: its workflow, its id and how it ended.
    Red {
        workflow: String,
        run: u64,
        conclusion: String,
    },
}

impl Pass<'_> {
    /// The direct landing's pass, ended as the queue's is.
    pub(super) async fn direct(mut self, workflows: &[String], wait: u32) -> Result<End, Error> {
        let end = self.land(workflows, wait).await;
        Self::ended(end)
    }

    /// The landing on the branch a landing note names that the branch holds, if any. Every
    /// note counts: an ask closes none of them.
    fn landed(&self, tip: &Oid) -> Result<Option<Landing>, Error> {
        for note in self.notes.iter().rev() {
            let Some(landing) = landing(note).filter(|l| l.head == self.head()) else {
                continue;
            };
            // `rev-parse --verify` exits 1 for a commit the clone lacks, which the tip does not hold.
            let object = format!("{}^{{commit}}", landing.landed);
            let dir = self.forge.dir;
            if git::holds(dir, &["rev-parse", "--verify", "--quiet", &object])?
                && git::ancestor(dir, &landing.landed, tip)?
            {
                return Ok(Some(landing));
            }
        }
        Ok(None)
    }

    /// The newest revert noted for `landed`: the revert and why.
    fn reverted(&self, landed: &Oid) -> Option<(Oid, String)> {
        self.notes.iter().rev().find_map(|note| {
            let (of, revert, why) = reverting(note)?;
            (of == landed.as_str()).then(|| (revert, why.to_owned()))
        })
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

    async fn land(&mut self, workflows: &[String], wait: u32) -> Result<End, Halt> {
        let pull = self.patient(Forge::pull).await?;
        let branch = pull.base_ref_name.clone();
        let tip = git::remote_tip(self.forge.dir, &branch)?;
        let landing = match self.landed(&tip)? {
            Some(landing) => landing,
            None => match self.put(&pull, &branch).await? {
                Ok(landing) => landing,
                Err(end) => return Ok(end),
            },
        };
        if let Some((revert, why)) = self.reverted(&landing.landed) {
            let tip = git::remote_tip(self.forge.dir, &landing.branch)?;
            if git::ancestor(self.forge.dir, &revert, &tip)? {
                return Ok(End::Fix(format!("{why}; reverted as {revert}")));
            }
            return self.revert(&landing, why).await;
        }
        match self.runs(&landing.landed, workflows, wait).await? {
            Runs::Red {
                workflow,
                run,
                conclusion,
            } => {
                let why = format!(
                    "run {run} of {workflow} on {} ended {conclusion}",
                    landing.landed
                );
                self.revert(&landing, why).await
            }
            Runs::Passed(runs) => self.shipped(&landing, &runs).await,
            Runs::Pending(pending) => Err(Halt::Out(format!(
                "landed as {}, and the runs of {} on it did not finish in {wait} minutes",
                landing.landed,
                pending.join(", ")
            ))),
        }
    }

    /// The reviewed head's changes on the branch's tip as one commit, noted, then pushed
    /// without force; once more if the branch moved.
    async fn put(&mut self, pull: &Pull, branch: &str) -> Result<Result<Landing, End>, Halt> {
        match pull.state {
            State::Merged => {
                return Ok(Err(End::Ask(format!(
                    "the pull request was merged, and this script lands {} only by a commit of its own",
                    pull.base_ref_name
                ))));
            }
            State::Closed => return Ok(Err(End::Fix(CLOSED.to_owned()))),
            State::Open => {}
        }
        if pull.head_ref_oid != self.head() {
            return Ok(Err(End::Fix(MOVED.to_owned())));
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
            let tip = git::remote_tip(dir, branch)?;
            let Some(tree) = merge_tree(dir, &[tip.as_str(), self.head()])? else {
                return Ok(Err(End::Conflict(CONFLICT.to_owned())));
            };
            if tree == tree_of(dir, &tip)? {
                return Err(Halt::Out(format!(
                    "{branch} at {tip} already holds every change of {}: nothing to land",
                    self.reviewed
                )));
            }
            let landed = commit_tree(dir, &tree, &tip, &message)?;
            self.note(format!(
                "{LANDING}{} on {branch} as {landed} after {tip}",
                self.reviewed
            ))
            .await?;
            if self.push(branch, &landed)? {
                return Ok(Ok(Landing {
                    head: self.head().to_owned(),
                    branch: branch.to_owned(),
                    landed,
                    after: tip,
                }));
            }
        }
        Ok(Err(End::Release(format!(
            "{branch} moved on both pushes of the landing, so nothing landed: given back to land again"
        ))))
    }

    /// Pushes `commit` without force: whether it landed, or false when the branch moved first.
    /// A push that fails another way may still have landed, and the branch read back says.
    fn push(&self, branch: &str, commit: &Oid) -> Result<bool, Halt> {
        self.check_cancelled()?;
        let dir = self.forge.dir;
        let error = match git::push_branch(dir, commit, branch) {
            Ok(Pushed::Landed) => return Ok(true),
            Ok(Pushed::Moved) => return Ok(false),
            Err(error) => error,
        };
        match git::remote_tip(dir, branch).and_then(|tip| git::ancestor(dir, commit, &tip)) {
            Ok(true) => Ok(true),
            Ok(false) => Err(Halt::Out(format!(
                "the push of {commit} to {branch} failed, and {branch} does not hold it: {error}"
            ))),
            Err(read) => Err(Halt::Out(format!(
                "the push of {commit} to {branch} failed: {error}; {branch} could not be read back: {read}"
            ))),
        }
    }

    /// Each named workflow's newest run on `landed`, read each minute until all passed, one is
    /// red, or `wait` minutes run out. A workflow with no run after the grace minutes passed.
    async fn runs(&mut self, landed: &Oid, workflows: &[String], wait: u32) -> Result<Runs, Halt> {
        let start = Instant::now();
        let limit = self.minute.saturating_mul(wait);
        let grace = self.minute.saturating_mul(GRACE);
        loop {
            let listed = self.patient(|f| f.runs(landed)).await?;
            let mut passed = Vec::new();
            let mut pending = Vec::new();
            for name in workflows {
                let newest = (listed.iter())
                    .filter(|run| run.workflow_name == *name)
                    .max_by_key(|run| run.database_id);
                match newest {
                    None if start.elapsed() >= grace => passed.push(format!(
                        "{name}: no run after {GRACE} minutes, counted as passed"
                    )),
                    None => pending.push(name.clone()),
                    Some(run) if run.status != "completed" => pending.push(name.clone()),
                    Some(run)
                        if matches!(run.conclusion.as_str(), "success" | "neutral" | "skipped") =>
                    {
                        passed.push(format!(
                            "{name}: run {} {}",
                            run.database_id, run.conclusion
                        ));
                    }
                    Some(run) => {
                        return Ok(Runs::Red {
                            workflow: name.clone(),
                            run: run.database_id,
                            conclusion: run.conclusion.clone(),
                        });
                    }
                }
            }
            if pending.is_empty() {
                return Ok(Runs::Passed(passed));
            }
            let left = limit.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Ok(Runs::Pending(pending));
            }
            tokio::time::sleep(left.min(self.minute)).await;
        }
    }

    /// The landing's revert, as a new commit on the branch's tip, noted, then pushed without
    /// force; once more if the branch moved. The card goes back to its builder with `why`.
    async fn revert(&mut self, landing: &Landing, why: String) -> Result<End, Halt> {
        let (dir, branch, landed) = (self.forge.dir, &landing.branch, &landing.landed);
        let message = format!("Revert {landed}\n\nThis reverts commit {landed}: {why}.");
        for _ in 0..2 {
            let tip = git::remote_tip(dir, branch)?;
            let args = [
                "--merge-base",
                landed.as_str(),
                tip.as_str(),
                landing.after.as_str(),
            ];
            let Some(tree) = merge_tree(dir, &args)? else {
                return Err(Halt::Out(format!(
                    "{why}, and its revert conflicts with {branch} at {tip}: nothing was reverted"
                )));
            };
            let revert = commit_tree(dir, &tree, &tip, &message)?;
            self.note(format!("{REVERTING}{landed} as {revert}: {why}"))
                .await?;
            if self.push(branch, &revert)? {
                return Ok(End::Fix(format!("{why}; reverted as {revert}")));
            }
        }
        Ok(End::Release(format!(
            "{why}, and {branch} moved on both pushes of its revert: given back to revert again"
        )))
    }

    /// The runs passed: the tree proved, the pull request closed with a comment naming the
    /// commit, and the receipt noted.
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
        let pull = self.patient(Forge::pull).await?;
        let closed = match pull.state {
            State::Open => {
                let comment = format!(
                    "Landed on {} as {landed}, and the runs on it passed.",
                    landing.branch
                );
                match self.write(|f| f.close(&comment))? {
                    Ok(()) => "the pull request closed".to_owned(),
                    Err(why) => format!("the pull request could not be closed: {why}"),
                }
            }
            State::Closed | State::Merged => "the pull request was already closed".to_owned(),
        };
        self.note(format!(
            "{LANDED}{} on {} as {landed}, its changes on {after}; {}; {closed}",
            self.reviewed,
            landing.branch,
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

    #[test]
    fn only_a_named_repository_is_direct() {
        let directs = super::Directs {
            wait_minutes: 45,
            repositories: [("o/r".to_owned(), vec!["cm API".to_owned()])].into(),
        };
        assert_eq!(directs.workflows("O/R"), Some(&["cm API".to_owned()][..]));
        assert_eq!(directs.workflows("o/other"), None);
    }
}
