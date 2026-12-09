//! The ship script, the only code that merges. It ships `R`, the head of the submission both
//! reviews accepted, through the merge queue, and accepts only a merge whose tree is `R` put on
//! the base it landed on. Each minute of the pass it reads the pull request and its own notes
//! and takes the one step they call for, so a pass that takes over from a killed one carries
//! on from what the killed one wrote.

use std::path::Path;
use std::time::{Duration, Instant};

use super::forge::{self, Entry, Failed, Forge, Mergeable, Pull, State};
use crate::api::{self, types};
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::Id;
use crate::plan::{call, with};
use crate::work::Held;

/// How a pass ends: its report, or a give-back that fails the pass.
pub enum End {
    Accept(Oid),
    Fix(String),
    Ask(String),
    Release(String),
    /// The base branch has no merge queue: given back, and a fault filed on the lane.
    NoQueue(String),
}

/// Why the steps stopped short of a report: the forge refused `gh`'s login, the script cannot
/// tell what happened or ran out of time (step 8), or the API failed a note.
enum Halt {
    Auth(String),
    Out(String),
    Api(Error),
}

impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        Self::Api(error)
    }
}

impl From<Failed> for Halt {
    fn from(failed: Failed) -> Self {
        match failed {
            Failed::Auth(why) => Self::Auth(why),
            Failed::Other(why) => Self::Out(why),
        }
    }
}

const CONFLICTS: &str = "conflicts with the base";
const MOVED: &str = "the branch changed after review";
const CLOSED: &str = "the pull request was closed without a merge";

/// What the claim names: the repository, the pull request's number and `R`.
pub struct Named {
    repo: String,
    number: u64,
    reviewed: Oid,
}

impl Named {
    pub fn read(claimed: &types::ClaimReplyClaimed) -> Result<Self, String> {
        let target = claimed
            .target
            .as_ref()
            .ok_or("the claim names no repository")?;
        let Some(types::RevisionBody::PullBody(pull)) = &claimed.judges else {
            return Err("the claim judges no pull request".to_owned());
        };
        let reviewed = Oid::parse(&pull.head).map_err(|why| format!("the judged head: {why}"))?;
        let repo = target.repository.clone();
        let number = pull
            .pull
            .rsplit_once("/pull/")
            .filter(|(at, _)| {
                at.to_ascii_lowercase()
                    .ends_with(&format!("/{}", repo.to_ascii_lowercase()))
            })
            .and_then(|(_, n)| n.parse::<u64>().ok())
            .ok_or(format!(
                "the judged pull request {} is not one of {repo}",
                pull.pull
            ))?;
        Ok(Self {
            repo,
            number,
            reviewed,
        })
    }
}

/// The owner and name a remote's URL ends in: `https://host/o/r.git`, `git@host:o/r`, a path.
fn repository_of(url: &str) -> String {
    let url = url.trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let mut parts = url.rsplit(['/', ':']);
    let name = parts.next().unwrap_or_default();
    format!("{}/{name}", parts.next().unwrap_or_default())
}

/// One note the script writes, read back.
enum Note<'a> {
    Arming { head: &'a str, at: u64 },
    Armed { head: &'a str, entry: &'a str },
    Retry { head: &'a str },
    Other,
}

const ARMING: &str = "arming the merge queue for ";
const ARMED: &str = "armed the merge queue for ";
const RETRY: &str = "retry used for ";

fn note(text: &str) -> Note<'_> {
    if let Some(rest) = text.strip_prefix(ARMING) {
        let at = rest
            .split_once(" at ")
            .and_then(|(h, at)| Some((h, forge::seconds(at)?)));
        if let Some((head, at)) = at {
            return Note::Arming { head, at };
        }
    }
    if let Some((head, entry)) = text
        .strip_prefix(ARMED)
        .and_then(|r| r.split_once(", entry "))
    {
        return Note::Armed { head, entry };
    }
    match text.strip_prefix(RETRY) {
        Some(head) => Note::Retry { head },
        None => Note::Other,
    }
}

/// How long a minute of the pass is. Only a debug build, which the tests run, reads
/// `CM_SHIP_MINUTE_MS`, so a test reaches the end of two hours.
fn minute() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CM_SHIP_MINUTE_MS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(60)
}

enum Checks {
    Passed,
    Pending,
    /// Timed out or cancelled, with the runs to re-run.
    Late(String, Vec<String>),
    Failed(String),
}

/// Whether the entry the queue holds is this script's: named by an "armed" note, or made
/// after the newest note, an "arming" for `R`, by the account `gh` is signed in as.
enum Whose {
    Noted,
    Unnoted,
    Other,
}

pub struct Pass<'a> {
    epoch: &'a Id,
    held: &'a Held,
    forge: Forge<'a>,
    reviewed: Oid,
    notes: Vec<String>,
    deadline: Instant,
    minute: Duration,
}

impl<'a> Pass<'a> {
    /// Reads the gate card's own notes from earlier passes. The two hours start here, on a
    /// clock that does not jump when the machine sleeps.
    pub async fn start(
        epoch: &'a Id,
        held: &'a Held,
        card: &str,
        named: Named,
        dir: &'a Path,
    ) -> Result<Self, Error> {
        let minute = minute();
        let deadline = Instant::now() + minute * 120;
        let view = call!(with(epoch, "read")?, get_card, epoch.as_str(), card)?;
        Ok(Self {
            epoch,
            held,
            forge: Forge {
                dir,
                repo: named.repo,
                number: named.number,
            },
            reviewed: named.reviewed,
            notes: view.detail.notes.into_iter().map(|n| n.note).collect(),
            deadline,
            minute,
        })
    }

    pub async fn run(mut self) -> Result<End, Error> {
        let origin = git::git(self.forge.dir, &["remote", "get-url", "origin"])?;
        let origin = repository_of(&origin);
        if !origin.eq_ignore_ascii_case(&self.forge.repo) {
            return Ok(End::Release(format!(
                "the checkout's origin is {origin}, not the claim's repository {}: the caller named the wrong folder",
                self.forge.repo
            )));
        }
        match self.steps().await {
            Ok(end) => Ok(end),
            Err(Halt::Auth(why)) => Ok(End::Release(format!(
                "the forge refused gh's login, so the ship script stopped: {why}"
            ))),
            Err(Halt::Out(why)) => self.out(why).await,
            Err(Halt::Api(error)) => Err(error),
        }
    }

    fn head(&self) -> &str {
        self.reviewed.as_str()
    }

    /// The time of the newest "arming" note for `R`.
    fn arming(&self) -> Option<u64> {
        self.notes.iter().rev().find_map(|n| match note(n) {
            Note::Arming { head, at } if head == self.head() => Some(at),
            _ => None,
        })
    }

    /// The entry the newest "armed" note for `R` names.
    fn armed(&self) -> Option<&str> {
        self.notes.iter().rev().find_map(|n| match note(n) {
            Note::Armed { head, entry } if head == self.head() => Some(entry),
            _ => None,
        })
    }

    fn retried(&self) -> bool {
        let head = self.head();
        let used = |n: &String| matches!(note(n), Note::Retry { head: h } if h == head);
        self.notes.iter().any(used)
    }

    async fn note(&mut self, text: String) -> Result<(), Error> {
        let (epoch, claim) = (self.epoch.to_string(), self.held.claim().to_owned());
        api::patiently(|| {
            let (ship, epoch, claim) = (with(self.epoch, "ship")?, epoch.clone(), claim.clone());
            let body = types::NoteBody { note: text.clone() };
            Ok(async move { call!(ship, add_note, &epoch, &claim, &body) })
        })
        .await?;
        self.notes.push(text);
        Ok(())
    }

    /// Waits a minute, or what is left of the two hours; false once they have run out.
    async fn wait(&self) -> bool {
        let left = self.deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(left.min(self.minute)).await;
        Instant::now() < self.deadline
    }

    /// A forge read, or the status post, which is the same each time: made again each minute
    /// while the forge fails to answer, until the two hours run out.
    async fn patient<T>(&self, call: impl Fn(&Forge<'a>) -> Result<T, Failed>) -> Result<T, Halt> {
        loop {
            match call(&self.forge) {
                Ok(answer) => return Ok(answer),
                Err(Failed::Other(why)) if !self.wait().await => return Err(Halt::Out(why)),
                Err(Failed::Other(_)) => {}
                Err(auth @ Failed::Auth(_)) => return Err(auth.into()),
            }
        }
    }

    async fn steps(&mut self) -> Result<End, Halt> {
        loop {
            let pull = self.patient(Forge::pull).await?;
            if let Some(end) = self.step(&pull).await? {
                return Ok(end);
            }
            if !self.wait().await {
                return Err(Halt::Out("two hours ran out".to_owned()));
            }
        }
    }

    /// The step the pull request and the notes call for this minute, and the report if it
    /// ends the pass.
    async fn step(&mut self, pull: &Pull) -> Result<Option<End>, Halt> {
        match pull.state {
            State::Merged => return Ok(Some(self.accept(pull))),
            State::Closed => return Ok(Some(End::Fix(CLOSED.to_owned()))),
            State::Open => {}
        }
        if pull.head_ref_oid != self.head() {
            let took = self.take_out(pull);
            return Ok(Some(End::Fix(format!("{MOVED}{took}"))));
        }
        if let Some(entry) = &pull.merge_queue_entry {
            return match self.whose(entry, &pull.viewer) {
                Whose::Noted => Ok(None),
                Whose::Unnoted => {
                    let armed = format!("{ARMED}{}, entry {}", self.reviewed, entry.id);
                    self.note(armed).await?;
                    Ok(None)
                }
                Whose::Other => Ok(Some(End::Ask(format!(
                    "the pull request is in the merge queue as entry {} by {}, which this script did not make, so it touched nothing",
                    entry.id, entry.enqueuer.login
                )))),
            };
        }
        let drop = self
            .arming()
            .and_then(|since| Some((since, pull.removed_after(since)?)));
        if let Some((since, removed)) = drop {
            let reason = removed.reason.as_deref().unwrap_or("no reason given");
            if pull.mergeable == Mergeable::Conflicting {
                return Ok(Some(End::Fix(CONFLICTS.to_owned())));
            }
            let required = self.patient(Forge::checks).await?;
            let required: Vec<String> = required.into_iter().map(|c| c.name).collect();
            let base = &pull.base_ref_name;
            let jobs = self.patient(|f| f.queue_jobs(base, since)).await?;
            let jobs: Vec<_> = jobs
                .iter()
                .filter(|j| required.is_empty() || required.contains(&j.name))
                .collect();
            let ended = |how: &[&str]| {
                jobs.iter()
                    .find(|j| how.contains(&j.conclusion.as_deref().unwrap_or_default()))
            };
            match (ended(&["failure"]), ended(&["timed_out", "cancelled"])) {
                (None, Some(_)) if !self.retried() => {
                    self.note(format!("{RETRY}{}", self.reviewed)).await?;
                }
                (failed, late) => {
                    let check = failed.or(late).map_or(
                        "no required check of its run ended so".to_owned(),
                        |j| {
                            format!(
                                "{} {}",
                                j.name,
                                j.conclusion.as_deref().unwrap_or("unknown")
                            )
                        },
                    );
                    return Ok(Some(End::Ask(format!(
                        "the merge queue dropped the pull request ({reason}): {check}{}",
                        if self.retried() {
                            "; the retry for this head is used"
                        } else {
                            ""
                        }
                    ))));
                }
            }
        } else if pull.mergeable == Mergeable::Conflicting {
            return Ok(Some(End::Fix(CONFLICTS.to_owned())));
        }
        match classify(&self.patient(Forge::checks).await?) {
            Checks::Passed => self.arm(pull).await,
            Checks::Pending => Ok(None),
            Checks::Late(_, runs) if !self.retried() && !runs.is_empty() => {
                for run in &runs {
                    self.forge.rerun(run)?;
                }
                self.note(format!("{RETRY}{}", self.reviewed)).await?;
                Ok(None)
            }
            Checks::Late(name, _) => Ok(Some(End::Ask(format!(
                "the required check {name} on {} timed out or was cancelled, and the retry for this head is used or cannot be made",
                self.reviewed
            )))),
            Checks::Failed(name) => Ok(Some(End::Ask(format!(
                "the required check {name} on {} failed",
                self.reviewed
            )))),
        }
    }

    fn whose(&self, entry: &Entry, viewer: &str) -> Whose {
        if self.armed() == Some(entry.id.as_str()) {
            return Whose::Noted;
        }
        let newest = self.notes.last().map(|n| note(n));
        let after = |at: u64| forge::seconds(&entry.enqueued_at).is_some_and(|e| e > at);
        match newest {
            Some(Note::Arming { head, at })
                if head == self.head() && after(at) && entry.enqueuer.login == viewer =>
            {
                Whose::Unnoted
            }
            _ => Whose::Other,
        }
    }
    /// Step 5: a note first, then `cm/ship` on `R`, then the one call that enqueues only
    /// while the head is `R`, then a note naming the entry.
    async fn arm(&mut self, pull: &Pull) -> Result<Option<End>, Halt> {
        let at = forge::stamp(crate::tokens::now());
        self.note(format!("{ARMING}{} at {at}", self.reviewed))
            .await?;
        let reviewed = &self.reviewed;
        self.patient(|f| f.status(reviewed)).await?;
        match self.forge.enqueue(&pull.id, &self.reviewed) {
            Ok(entry) => {
                self.note(format!("{ARMED}{}, entry {entry}", self.reviewed))
                    .await?;
                Ok(None)
            }
            Err(Failed::Other(why)) => match self.forge.pull()? {
                now if !now.is_merge_queue_enabled => Ok(Some(End::NoQueue(format!(
                    "the base branch {} has no merge queue, and 0.1.0 ships only through one: {why}",
                    now.base_ref_name
                )))),
                _ => Err(Halt::Out(format!("the enqueue failed: {why}"))),
            },
            Err(auth @ Failed::Auth(_)) => Err(auth.into()),
        }
    }

    /// Takes out the queue's entry only when it is the one this script's "armed" note names,
    /// and says what it did.
    fn take_out(&self, pull: &Pull) -> String {
        let (Some(entry), Some(mine)) = (&pull.merge_queue_entry, self.armed()) else {
            return String::new();
        };
        if entry.id != mine {
            return String::new();
        }
        match self.forge.dequeue(&pull.id) {
            Ok(()) => format!("; took its entry {mine} out of the queue"),
            Err(why) => format!("; could not take its entry {mine} out of the queue: {why}"),
        }
    }

    /// Step 7: the merge is accepted only when the newest arming note names `R`, its first
    /// parent is on the base branch, and its tree is `R` put on that parent.
    fn accept(&self, pull: &Pull) -> End {
        let merge = pull.merge_commit.as_ref().map(|c| c.oid.as_str());
        match self.reviewed_merge(pull, merge) {
            Ok(merge) => End::Accept(merge),
            Err(why) => End::Ask(format!(
                "merged as {}, reviewed at {}: {why}",
                merge.unwrap_or("no merge commit"),
                self.reviewed
            )),
        }
    }

    fn reviewed_merge(&self, pull: &Pull, merge: Option<&str>) -> Result<Oid, String> {
        let newest = self.notes.iter().rev().find_map(|n| match note(n) {
            Note::Arming { head, .. } | Note::Armed { head, .. } => Some(head),
            Note::Retry { .. } | Note::Other => None,
        });
        if newest != Some(self.head()) {
            return Err("no arming note of this script names the reviewed head".to_owned());
        }
        let merge = Oid::parse(merge.ok_or("the forge names no merge commit")?)?;
        let dir = self.forge.dir;
        let base = git::remote_tip(dir, &pull.base_ref_name).map_err(|e| e.to_string())?;
        git::fetch(dir, &format!("refs/pull/{}/head", self.forge.number))
            .map_err(|e| e.to_string())?;
        let object = format!("{}^{{commit}}", self.reviewed);
        if !git::holds(dir, &["cat-file", "-e", &object]).map_err(|e| e.to_string())? {
            git::fetch(dir, self.head()).map_err(|e| e.to_string())?;
        }
        let parent = git::commit(dir, &format!("{merge}^")).map_err(|e| e.to_string())?;
        if !git::ancestor(dir, &parent, &base).map_err(|e| e.to_string())? {
            return Err(format!("its first parent is not on {}", pull.base_ref_name));
        }
        let tree = git::git(dir, &["rev-parse", &format!("{merge}^{{tree}}")]);
        let put = git::git(
            dir,
            &["merge-tree", "--write-tree", parent.as_str(), self.head()],
        );
        match (tree, put) {
            (Ok(tree), Ok(put)) if put.lines().next() == Some(tree.as_str()) => Ok(merge),
            (Ok(_), Ok(_)) => {
                Err("its tree is not the reviewed head put on its first parent".to_owned())
            }
            (Err(e), _) | (_, Err(e)) => Err(e.to_string()),
        }
    }

    /// Step 8: takes out only this script's own entry, reads the pull request and the queue
    /// back, writes a note and asks.
    async fn out(&mut self, why: String) -> Result<End, Error> {
        let mut said = vec![why];
        match self.forge.pull() {
            Ok(pull) => {
                said.push(self.take_out(&pull).trim_start_matches("; ").to_owned());
                said.push(match self.forge.pull() {
                    Ok(back) => back.described(),
                    Err(why) => format!("the pull request could not be read back: {why}"),
                });
            }
            Err(why) => said.push(format!("the pull request could not be read: {why}")),
        }
        said.retain(|s| !s.is_empty());
        let text = said.join("; ");
        self.note(text.clone()).await?;
        Ok(End::Ask(text))
    }
}

/// Step 4's reading of the required checks: a failure first, then one that timed out or was
/// cancelled, then one still running.
fn classify(checks: &[forge::Check]) -> Checks {
    let named = |c: &forge::Check| c.name.clone();
    let late = |c: &&forge::Check| c.bucket == "cancel" || c.state == "TIMED_OUT";
    if let Some(failed) = checks.iter().find(|c| c.bucket == "fail" && !late(c)) {
        return Checks::Failed(named(failed));
    }
    let lates: Vec<&forge::Check> = checks.iter().filter(late).collect();
    if let Some(first) = lates.first() {
        let mut runs: Vec<String> = Vec::new();
        for run in lates.iter().map(|c| c.run()) {
            match run {
                Some(run) if !runs.iter().any(|r| r == run) => runs.push(run.to_owned()),
                Some(_) => {}
                None => return Checks::Late(named(first), Vec::new()),
            }
        }
        return Checks::Late(named(first), runs);
    }
    match checks.iter().any(|c| c.bucket == "pending") {
        true => Checks::Pending,
        false => Checks::Passed,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_remote_names_its_repository_in_every_form() {
        for url in [
            "https://github.com/o/r.git",
            "https://github.com/o/r",
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r/",
            "/tmp/forge/o/r.git",
        ] {
            assert_eq!(super::repository_of(url), "o/r", "{url}");
        }
    }
}
