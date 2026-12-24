//! The ship script, the only code that merges. It ships the accepted head `R` through the
//! merge queue, and accepts only a merge whose tree is `R` put on the base it landed on.
//! Each minute of the pass, one function decides from its own notes in
//! order and one read of the pull request: a takeover, the read after a forge write that failed
//! or went unanswered, and the deadline's last read all go through it. Before each forge write
//! that is not harmless to repeat, a note names the forge's own ids, and a step goes forward
//! only on evidence under those ids. Ownership comes from those ids, never from a clock.
//! A repository the settings name direct has no queue: `direct` lands it by a commit of its own.
//! A check gate, which comes before any review, is judged here too: the same required checks at
//! the submitted head, the same one re-run and the same wait, and nothing armed or merged.

mod direct;
mod machine;

pub(crate) use direct::Directs;
pub(super) use direct::merged;
pub(crate) use direct::{Merged, commit_tree, merged_with};
pub(crate) use machine::machine_wait;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use super::forge::{self, Cause, Ended, Entry, Failed, Forge, Mergeable, Pull, Removal, State};
use crate::api::{self, types};
use crate::error::Error;
use crate::git::{self, Oid, References};
use crate::id::Id;
use crate::plan::{call, with};
use crate::setup::{self, Outcome, Stage};
use crate::work::Held;
use crate::worktree;

/// How a pass ends: its report, a give-back, or cancellation without a report.
pub enum End {
    Cancelled,
    /// A ship gate's accept, with the merge it saw.
    Accept(Oid),
    /// A check gate's accept: the required checks passed, and nothing merged.
    Passed,
    Fix(String),
    Conflict(String),
    Ask(String),
    Release(String),
    SetupFailed(String),
    Waiting(String),
    /// The base branch has no merge queue: only an epoch-wide run files a fault.
    NoQueue(String),
}

/// Why the steps stopped short of a report. Only an uncertain outcome
/// or timeout (`Out`) calls for the final queue read in step 8.
enum Halt {
    Cancelled,
    Auth(String),
    Out(String),
    Failed(Error),
}

impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        Self::Failed(error)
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

const MOVED: &str = "the branch changed after review";
const CLOSED: &str = "the pull request was closed without a merge";
pub(crate) const CONFLICT: &str = "conflicts with the base";
/// Why a check gate sends back a head whose checks have not all passed: GitHub starts no
/// `pull_request` run while the pull request conflicts.
const UNRUNNABLE: &str = "conflicts with the base, so its checks can't run";
/// The merge with the base was made, and checks on it failed: which ones follow.
const BROKEN: &str = "the merge with the base fails checks: ";

fn broken(checks: &[Ended]) -> End {
    let names: Vec<&str> = checks.iter().map(|c| c.name.as_str()).collect();
    End::Conflict(format!("{BROKEN}{}", names.join(", ")))
}

/// The gate the claim judges.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    Ship,
    /// Before any review: it reads the required checks, and re-runs them, and that is all.
    Check,
}

/// What the claim names: the gate, the repository, the pull request's number and `R`.
struct Named {
    gate: Gate,
    repo: String,
    number: u64,
    reviewed: Oid,
}

impl Named {
    fn read(gate: Gate, claimed: &types::ClaimReplyClaimed, repo: &str) -> Result<Self, String> {
        let Some(types::RevisionBody::PullBody(pull)) = &claimed.judges else {
            return Err("the claim judges no pull request".to_owned());
        };
        let reviewed = Oid::parse(&pull.head).map_err(|why| format!("the judged head: {why}"))?;
        let number = forge::number(&pull.pull, repo).ok_or(format!(
            "the judged pull request {} is not one of {repo}",
            pull.pull
        ))?;
        Ok(Self {
            gate,
            repo: repo.to_owned(),
            number,
            reviewed,
        })
    }
}

/// The owner and name a remote's URL ends in: `https://host/o/r.git`, `git@host:o/r`, a path.
pub(super) fn repository_of(url: &str) -> String {
    let url = url.trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let mut parts = url.rsplit(['/', ':']);
    let name = parts.next().unwrap_or_default();
    format!("{}/{name}", parts.next().unwrap_or_default())
}

/// One note the script writes, read back. Each names the forge's own ids.
enum Note<'a> {
    /// Before the enqueue: the newest removal the read before it showed, so only another
    /// removal is this entry's.
    Arming {
        head: &'a str,
        after: &'a str,
    },
    Armed {
        head: &'a str,
        entry: &'a str,
    },
    /// Before a head's one more entry: the removal that calls for it, and that drop in words.
    /// It is bought once: a pass that reads this note goes on for the same removal only.
    Again {
        head: &'a str,
        removal: &'a str,
        drop: &'a str,
    },
    /// Step 4's one re-run for a head, before the forge write: the runs and jobs it re-runs,
    /// then each check it re-runs, its failed jobs and its first run's address.
    Retry {
        head: &'a str,
        what: &'a str,
    },
    /// The re-run for a head is over: whether it passed, and what it re-ran.
    Over {
        head: &'a str,
    },
    /// Before a dequeue, naming the entry: the script's from then on, whatever comes after.
    Taking {
        entry: &'a str,
    },
    /// Before an ask that leaves nothing of the script's in the queue, so the next claim of
    /// the gate starts with nothing open.
    Closed,
    Other,
}

const ARMING: &str = "arming the merge queue for ";
const AFTER: &str = " after removal ";
const ARMED: &str = "armed the merge queue for ";
const AGAIN: &str = "one more entry for ";
const RETRY: &str = "retry used for ";
const RERAN: &str = "rerun of runs ";
const OVER: &str = "rerun for ";
const TAKING: &str = "taking entry ";
const OUT: &str = " out of the merge queue";
const CLOSING: &str = "closed: ";

fn note(text: &str) -> Note<'_> {
    let split = |prefix: &str, by: &str| text.strip_prefix(prefix)?.split_once(by);
    if let Some((head, after)) = split(ARMING, AFTER) {
        return Note::Arming { head, after };
    }
    if let Some((head, entry)) = split(ARMED, ", entry ") {
        return Note::Armed { head, entry };
    }
    if let Some((head, rest)) = split(AGAIN, AFTER)
        && let Some((removal, drop)) = rest.split_once(": ")
    {
        return Note::Again {
            head,
            removal,
            drop,
        };
    }
    if let Some((head, what)) = split(RETRY, ": ") {
        return Note::Retry { head, what };
    }
    if let Some((head, _)) = split(OVER, " ") {
        return Note::Over { head };
    }
    if let Some((entry, _)) = split(TAKING, OUT) {
        return Note::Taking { entry };
    }
    match text.starts_with(CLOSING) {
        true => Note::Closed,
        false => Note::Other,
    }
}

/// How many minutes a pass waits for a pull request's checks and the queue.
pub(crate) const MINUTES: u32 = 120;

/// How long a minute of the pass is. Only a debug build, which the tests run, reads
/// `CM_SHIP_MINUTE_MS`, so a test reaches the end of two hours.
pub(crate) fn minute() -> Duration {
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
    /// Still running, including the names of required checks not yet reported.
    Pending(Vec<String>),
    /// The machine wait ended, but other required checks are still pending.
    OtherPending(Vec<String>),
    /// Ran as Actions jobs and did not pass: what the one re-run re-runs, or what it re-ran
    /// still shown.
    Missed(Vec<Missed>),
    Unassigned(Vec<Missed>),
    Resume(BTreeMap<String, u64>),
    /// Timed out or cancelled with no Actions job its link names: the first one's name.
    Late(String),
    /// Failed with no re-run left to make: every check that shows a failure.
    Failed(Vec<String>),
}

/// A required check that ran as an Actions job and did not pass.
struct Missed {
    name: String,
    /// In the forge's words: `FAILURE`, `TIMED_OUT`, `CANCELLED`.
    state: String,
    run: String,
    job: String,
    link: String,
    /// The jobs that did not pass, each with how it ended: the check's own, or the ones
    /// behind a summary.
    jobs: Vec<forge::Unpassed>,
}

impl Missed {
    /// What the retry's note says of it, so a week of notes counts which checks fail by
    /// chance without opening a run.
    fn told(&self) -> String {
        let each: Vec<String> = (self.jobs.iter())
            .map(|j| format!("{} ({})", j.name, j.conclusion))
            .collect();
        let jobs = match each.as_slice() {
            [job] => format!("job {job}"),
            each => format!("jobs {}", each.join(", ")),
        };
        format!(
            "{}: {} in {jobs}, first run {}",
            self.name, self.state, self.link
        )
    }
}

/// Whether the entry the queue holds is this script's: named by an open note, "armed" or
/// "taking"; or made by the account `gh` is signed in as under the newest open "arming" for
/// `R` while no note since names an entry. The script writes that note only after a read that
/// showed no entry, and the next note naming an entry names the one it made. Ownership and the
/// arming read the same open notes, and no ask closes them while an entry of the script's may
/// still be live or may yet show.
enum Whose {
    Noted,
    Unnoted,
    Other,
}

/// What the notes and one read of the pull request call for.
enum Next {
    End(End),
    Accept,
    Wait,
    /// Write the "armed" note a killed pass left out.
    Adopt(String),
    /// Take this script's entry out of the queue: the head moved.
    TakeOut(String),
    /// Note that `R` gets its one more entry, after this removal and for this drop.
    Again {
        removal: String,
        drop: String,
        cause: Cause,
    },
    /// Read the required checks on `R`, then arm or re-run.
    Checks,
}

/// How a minute ended: the report, a wait, an enqueue or a dequeue that failed or got no
/// reply, or a fresh read to decide on at once.
enum Flow {
    End(End),
    Wait,
    PendingChecks { missing: Vec<String> },
    Failed(String),
    Decide(Box<Pull>),
}

fn checkout_origin(dir: &Path) -> Result<String, Error> {
    let origin = git::git(dir, &["remote", "get-url", "origin"])?;
    if super::repeat::absolute_or_remote(&origin) {
        return Ok(origin);
    }
    // A relative remote is relative to the checkout, not the temporary clone.
    let path = dir.join(origin);
    let absolute = std::path::absolute(&path).map_err(|e| Error::io(&path, e))?;
    absolute
        .into_os_string()
        .into_string()
        .map_err(|path| Error::Input(format!("ship origin is not UTF-8: {}", path.display())))
}

fn wrong_repository(url: &str, repo: &str) -> Option<String> {
    let origin = repository_of(url);
    (!origin.eq_ignore_ascii_case(repo)).then(|| format!(
        "the checkout's origin is {origin}, not the claim's repository {repo}: the caller named the wrong folder"
    ))
}

pub(super) fn cancelled(status: Option<&Path>) -> Result<bool, Error> {
    let Some(status) = status else {
        return Ok(false);
    };
    let marker = setup::cancellation(status);
    let cancelled = marker
        .try_exists()
        .map_err(|error| Error::io(&marker, error))?;
    if cancelled {
        eprintln!("cm run: ship: card cancelled, stopping without reporting");
    }
    Ok(cancelled)
}

pub(super) enum Source<'a> {
    Checkout(&'a Path),
    Repositories {
        origins: &'a BTreeMap<String, String>,
        references: &'a References,
        checkout: Option<&'a Path>,
    },
}

impl<'a> Source<'a> {
    pub(super) fn new(
        repositories: Option<(&'a BTreeMap<String, String>, &'a References)>,
        checkout: Option<&'a Path>,
    ) -> Option<Self> {
        match repositories {
            Some((origins, references)) => Some(Self::Repositories {
                origins,
                references,
                checkout,
            }),
            None => checkout.map(Self::Checkout),
        }
    }

    /// The address ship clones `repository` from.
    /// Only a repository table can leave a target unlisted.
    pub(super) fn origin(&self, repository: &str) -> Result<Option<String>, Error> {
        let origin = match self {
            Self::Checkout(dir) => {
                let url = checkout_origin(dir)?;
                if let Some(reason) = wrong_repository(&url, repository) {
                    return Err(Error::Input(reason));
                }
                Some(url)
            }
            Self::Repositories {
                origins, checkout, ..
            } => origins
                .get(&repository.to_ascii_lowercase())
                .cloned()
                .or_else(|| fallback(*checkout)(repository)),
        };
        if origin
            .as_deref()
            .is_some_and(super::repeat::has_inline_credentials)
        {
            return Err(Error::Input(
                "ship origin must not contain inline credentials".into(),
            ));
        }
        Ok(origin)
    }

    /// Detached ships need independent fetches, refs and object databases.
    fn clone_for(self, repository: &str) -> Result<Option<tempfile::TempDir>, Error> {
        let Some(origin) = self.origin(repository)? else {
            return Ok(None);
        };
        let reference = match self {
            Self::Checkout(_) => None,
            Self::Repositories { references, .. } => references.of(&origin),
        };
        ship_clone(&origin, reference).map(Some)
    }
}

/// Read the fallback at most once per pass, only for targets missing from the table.
pub(super) fn fallback(checkout: Option<&Path>) -> impl Fn(&str) -> Option<String> {
    let origin = std::cell::LazyCell::new(move || {
        checkout.and_then(|dir| match checkout_origin(dir) {
            Ok(url) => Some(url),
            Err(error) => {
                tracing::info!("cm run: ship: cannot read fallback checkout: {error}");
                None
            }
        })
    });
    move |repo| {
        origin
            .as_ref()
            .filter(|url| repository_of(url).eq_ignore_ascii_case(repo))
            .cloned()
    }
}

fn ship_clone(origin: &str, reference: Option<&Path>) -> Result<tempfile::TempDir, Error> {
    let dir = tempfile::tempdir().map_err(|e| Error::io(&std::env::temp_dir(), e))?;
    git::clone_twice(dir.path(), origin, reference, || {
        worktree::empty(dir.path())
    })?;
    Ok(dir)
}

fn setup_failed(status: Option<&Path>, reason: String) -> End {
    setup::publish(
        status,
        &Outcome::Failed {
            stage: Stage::AfterClaim,
            reason: reason.clone(),
        },
    );
    End::SetupFailed(reason)
}

pub(super) async fn run(
    epoch: &Id,
    held: &Held,
    claimed: &types::ClaimReplyClaimed,
    source: Source<'_>,
    status: Option<&Path>,
    directs: &Directs,
) -> Result<End, Error> {
    let gate = match claimed.card_kind {
        types::CardKind::Ship => Gate::Ship,
        types::CardKind::Check => Gate::Check,
        kind => {
            return Ok(End::Release(format!(
                "the claim is a {kind} card's, not a ship gate's or a check's"
            )));
        }
    };
    // Resolve the claim before reading notes or contacting the forge. A mapped
    // origin can be a local mirror whose path does not end in owner/repository.
    let Some(target) = &claimed.target else {
        return Ok(End::Release("the claim names no repository".into()));
    };
    let repository = &target.repository;
    let clone;
    let dir = match source {
        Source::Checkout(dir) if status.is_none() => dir,
        source => match source.clone_for(repository) {
            Ok(Some(temp)) => {
                clone = temp;
                clone.path()
            }
            Ok(None) => {
                setup::publish(
                    status,
                    &Outcome::Unlisted {
                        repository: repository.clone(),
                    },
                );
                return Ok(End::SetupFailed(format!(
                    "the claim's repository {repository} is not listed in [repositories] and has no matching ship checkout"
                )));
            }
            Err(error) => return Ok(setup_failed(status, error.to_string())),
        },
    };
    setup::publish(status, &Outcome::Ready);
    let named = match Named::read(gate, claimed, repository) {
        Ok(named) => named,
        Err(why) => return Ok(End::Release(why)),
    };
    let summary = directs
        .summaries
        .get(&named.repo.to_ascii_lowercase())
        .map(String::as_str);
    let pass = Pass::start(epoch, held, &claimed.card, named, dir, status, summary).await?;
    // Keep the one-off check and ordinary release after the note read.
    if status.is_none()
        && let Some(why) = wrong_repository(&checkout_origin(dir)?, &pass.forge.repo)
    {
        return Ok(End::Release(why));
    }
    // Only a ship lands: a check reads the pull request's checks, whatever way it ships.
    let workflows = directs.workflows(&pass.forge.repo);
    match workflows.filter(|_| gate == Gate::Ship) {
        Some(workflows) => pass.direct(workflows, directs.wait_minutes).await,
        None => pass.run().await,
    }
}

struct Pass<'a> {
    summary: Option<&'a str>,
    status: Option<&'a Path>,
    card: String,
    gate: Gate,
    epoch: &'a Id,
    held: &'a Held,
    forge: Forge<'a>,
    reviewed: Oid,
    notes: Vec<String>,
    refusals: BTreeMap<String, String>,
    deadline: Instant,
    minute: Duration,
    #[cfg(debug_assertions)]
    stepped: Option<std::cell::Cell<Instant>>,
}

impl<'a> Pass<'a> {
    /// Reads the gate card's own notes from earlier passes. The two hours start here, on a
    /// clock that does not jump when the machine sleeps. A closing note stands only for an ask
    /// the card's history shows applied, from the claim that wrote it: a pass killed between
    /// the two, or an ask the API never took, leaves what it closed open.
    async fn start(
        epoch: &'a Id,
        held: &'a Held,
        card: &str,
        named: Named,
        dir: &'a Path,
        status: Option<&'a Path>,
        summary: Option<&'a str>,
    ) -> Result<Self, Error> {
        let minute = minute();
        let start = Instant::now();
        let deadline = start + minute * MINUTES;
        let view = call!(with(epoch, "read")?, get_card, epoch.as_str(), card)?;
        let asked: Vec<u64> = (view.history.iter())
            .filter_map(|row| match &row.event {
                Some(types::EventView::AskView(ask)) if ask.card.eq_ignore_ascii_case(card) => {
                    Some(ask.generation)
                }
                _ => None,
            })
            .collect();
        let notes = view.detail.notes.into_iter();
        let notes = notes
            .filter(|n| !matches!(note(&n.note), Note::Closed) || asked.contains(&n.generation));
        Ok(Self {
            summary,
            status,
            card: card.to_owned(),
            gate: named.gate,
            epoch,
            held,
            forge: Forge {
                dir,
                repo: named.repo,
                number: named.number,
            },
            reviewed: named.reviewed,
            notes: notes.map(|n| n.note).collect(),
            refusals: BTreeMap::new(),
            deadline,
            minute,
            #[cfg(debug_assertions)]
            stepped: std::env::var_os("CM_TEST_SHIP_STEP").map(|_| std::cell::Cell::new(start)),
        })
    }

    async fn run(mut self) -> Result<End, Error> {
        let end = match self.steps().await {
            Ok(end) => self.close(end).await,
            Err(Halt::Out(why)) => self.out(why).await,
            Err(halt) => Err(halt),
        };
        Self::ended(end)
    }

    fn ended(end: Result<End, Halt>) -> Result<End, Error> {
        match end {
            Ok(end) => Ok(end),
            Err(Halt::Cancelled) => Ok(End::Cancelled),
            Err(Halt::Auth(why)) => Ok(End::Release(format!(
                "the forge refused gh's login, so the ship script stopped: {why}"
            ))),
            Err(Halt::Out(why)) => Ok(End::Ask(why)),
            Err(Halt::Failed(error)) => Err(error),
        }
    }

    /// An ask decided from a read that shows nothing of the script's still in the queue: a
    /// closing note first, so the next claim of the gate starts with nothing open.
    async fn close(&mut self, end: End) -> Result<End, Halt> {
        if let End::Ask(why) = &end {
            self.note(format!("{CLOSING}{why}")).await?;
        }
        Ok(end)
    }

    fn head(&self) -> &str {
        self.reviewed.as_str()
    }

    /// The notes since the newest closing note: what is still open for this claim of the gate.
    fn open(&self) -> &[String] {
        let closed = self
            .notes
            .iter()
            .rposition(|n| matches!(note(n), Note::Closed));
        &self.notes[closed.map_or(0, |at| at + 1)..]
    }

    /// The newest open "arming" note for `R`: the removal it names, and whether a note since
    /// answers its enqueue, naming the entry it made, armed or being taken out, or the removal
    /// one more entry follows. With none, the enqueue's outcome is unknown until the forge
    /// shows an entry, a removal or a merge.
    fn arming(&self) -> Option<(&str, bool)> {
        let open = self.open();
        let named = |n: &String| {
            matches!(
                note(n),
                Note::Armed { .. } | Note::Taking { .. } | Note::Again { .. }
            )
        };
        open.iter()
            .enumerate()
            .rev()
            .find_map(|(at, n)| match note(n) {
                Note::Arming { head, after } if head == self.head() => {
                    Some((after, open[at..].iter().any(named)))
                }
                _ => None,
            })
    }

    /// The removal `R`'s one more entry follows, and that drop in words, once it is bought.
    fn again(&self) -> Option<(&str, &str)> {
        self.open().iter().find_map(|n| match note(n) {
            Note::Again {
                head,
                removal,
                drop,
            } if head == self.head() => Some((removal, drop)),
            _ => None,
        })
    }

    /// What step 4's open re-run for `R` re-ran, if one is open.
    fn retry(&self) -> Option<&str> {
        self.open().iter().find_map(|n| match note(n) {
            Note::Retry { head, what } if head == self.head() => Some(what),
            _ => None,
        })
    }

    fn reran(&self, job: &str) -> bool {
        self.retry()
            .and_then(|what| what.strip_prefix(RERAN))
            .and_then(|runs| runs.split_once(", jobs "))
            .and_then(|(_, jobs)| jobs.split(';').next())
            .is_some_and(|jobs| jobs.split(' ').any(|j| j == job))
    }

    /// Once the open re-run for `R` is over, one note of whether it passed and what it re-ran.
    async fn over(&mut self, how: &str) -> Result<(), Halt> {
        let Some(what) = self.retry().map(str::to_owned) else {
            return Ok(());
        };
        let noted = |n: &String| matches!(note(n), Note::Over { head } if head == self.head());
        if self.open().iter().any(noted) {
            return Ok(());
        }
        let ran = what.split_once("; ").map_or(what.as_str(), |(_, ran)| ran);
        self.note(format!("{OVER}{} {how}; {ran}", self.reviewed))
            .await
    }

    // A blocking forge command can outlast the worker's timer. Do not
    // start another operation, especially an enqueue, after cancellation.
    fn check_cancelled(&self) -> Result<(), Halt> {
        if cancelled(self.status)? {
            return Err(Halt::Cancelled);
        }
        Ok(())
    }

    async fn note(&mut self, text: String) -> Result<(), Halt> {
        self.check_cancelled()?;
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

    // Scripted forge answers take no simulated time. Only a poll wait advances
    // the clock, including retries and the grace period for missing workflows.
    fn now(&self) -> Instant {
        #[cfg(debug_assertions)]
        if let Some(clock) = &self.stepped {
            return clock.get();
        }
        Instant::now()
    }

    /// Waits a minute, or what is left of the two hours; false once they have run out.
    async fn wait(&self) -> bool {
        #[cfg(debug_assertions)]
        if let Some(clock) = &self.stepped {
            clock.set((clock.get() + self.minute).min(self.deadline));
            return clock.get() < self.deadline;
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(left.min(self.minute)).await;
        Instant::now() < self.deadline
    }

    /// A forge read, or the status post, which is the same each time: made again each minute
    /// while the forge fails to answer, until the two hours run out.
    async fn patient<T>(&self, call: impl Fn(&Forge<'a>) -> Result<T, Failed>) -> Result<T, Halt> {
        loop {
            self.check_cancelled()?;
            match call(&self.forge) {
                Ok(answer) => return Ok(answer),
                Err(Failed::Other(why)) if !self.wait().await => return Err(Halt::Out(why)),
                Err(Failed::Other(_)) => {}
                Err(auth @ Failed::Auth(_)) => return Err(auth.into()),
            }
        }
    }

    /// A forge write that is not harmless to repeat, made once.
    fn write<T>(
        &self,
        call: impl Fn(&Forge<'a>) -> Result<T, Failed>,
    ) -> Result<Result<T, String>, Halt> {
        self.check_cancelled()?;
        match call(&self.forge) {
            Ok(answer) => Ok(Ok(answer)),
            Err(Failed::Other(why)) => Ok(Err(why)),
            Err(auth @ Failed::Auth(_)) => Err(auth.into()),
        }
    }

    async fn steps(&mut self) -> Result<End, Halt> {
        let mut pull = self.patient(Forge::pull).await?;
        let mut failed = None;
        loop {
            let missing = match self.step(pull, failed.take()).await? {
                Flow::End(end) => return Ok(end),
                Flow::Decide(read) => {
                    pull = *read;
                    continue;
                }
                Flow::Failed(why) => {
                    failed = Some(why);
                    pull = self.patient(Forge::pull).await?;
                    continue;
                }
                Flow::Wait => Vec::new(),
                Flow::PendingChecks { missing } => missing,
            };
            if !self.wait().await {
                return Err(Halt::Out(if missing.is_empty() {
                    "two hours ran out".to_owned()
                } else {
                    format!(
                        "two hours ran out with missing required checks: {}",
                        missing.join(", ")
                    )
                }));
            }
            pull = self.patient(Forge::pull).await?;
        }
    }

    /// Takes the step the notes and this read call for. On the read after a failed enqueue or
    /// dequeue, only evidence about that write goes on: an entry, a removal, a merge, a close
    /// or a moved head. A read that calls for another forge write shows nothing that accounts
    /// for the first, and step 8 asks; so does one more dequeue, which step 8 makes itself.
    async fn step(&mut self, pull: Pull, failed: Option<String>) -> Result<Flow, Halt> {
        let next = self.decide(&pull);
        if let (Some(why), Next::Checks | Next::TakeOut(_)) = (failed, &next) {
            return Err(Halt::Out(why));
        }
        Ok(match next {
            Next::End(end) => Flow::End(end),
            Next::Accept => match self.accept(&pull) {
                Ok(end) => Flow::End(end),
                Err(why) => {
                    eprintln!("cm run: ship: the merge cannot be read yet: {why}");
                    Flow::Wait
                }
            },
            Next::Wait => Flow::Wait,
            Next::Adopt(entry) => {
                self.note(format!("{ARMED}{}, entry {entry}", self.reviewed))
                    .await?;
                Flow::Wait
            }
            Next::TakeOut(entry) => match self.take_out(&pull, &entry).await? {
                Ok(()) => Flow::End(End::Fix(format!(
                    "{MOVED}; took its entry {entry} out of the queue"
                ))),
                Err(why) => Flow::Failed(why),
            },
            // Noted, the same read now calls for the checks and the entry.
            Next::Again { removal, drop, .. } => {
                self.note(format!("{AGAIN}{}{AFTER}{removal}: {drop}", self.reviewed))
                    .await?;
                Flow::Decide(Box::new(pull))
            }
            Next::Checks => self.checks(&pull).await?,
        })
    }

    /// The one decision, from the notes in order and one read of the pull request.
    fn decide(&self, pull: &Pull) -> Next {
        let moved = pull.head_ref_oid != self.head();
        match (self.gate, pull.state) {
            (_, State::Closed) => return Next::End(End::Fix(CLOSED.to_owned())),
            (Gate::Ship, State::Merged) => return Next::Accept,
            (Gate::Ship, State::Open) => {}
            (Gate::Check, State::Merged) => {
                return Next::End(End::Ask(
                    "the pull request was merged before its required checks were judged".to_owned(),
                ));
            }
            (Gate::Check, State::Open) if moved => {
                return Next::End(End::Fix(
                    "the branch changed after it was submitted".to_owned(),
                ));
            }
            // Neither the queue nor a conflict bears on checks that have passed.
            (Gate::Check, State::Open) => return Next::Checks,
        }
        if let Some(entry) = &pull.merge_queue_entry {
            return match (self.whose(entry, &pull.viewer), moved) {
                (Whose::Other, true) => Next::End(End::Fix(MOVED.to_owned())),
                (_, true) => Next::TakeOut(entry.id.clone()),
                (Whose::Noted, false) => Next::Wait,
                (Whose::Unnoted, false) => Next::Adopt(entry.id.clone()),
                (Whose::Other, false) => Next::End(End::Ask(format!(
                    "the pull request is in the merge queue as entry {} by {}, which this script did not make, so it touched nothing",
                    entry.id, entry.enqueuer.login
                ))),
            };
        }
        if moved {
            return Next::End(End::Fix(MOVED.to_owned()));
        }
        if !pull.is_merge_queue_enabled {
            return Next::End(End::NoQueue(format!(
                "the base branch {} has no merge queue, and 0.1.0 ships only through one",
                pull.base_ref_name
            )));
        }
        if let Some((after, named)) = self.arming() {
            match pull.removal().filter(|r| r.id != after) {
                Some(removal) => return self.dropped(pull, removal),
                // An entry a note since names, armed or being taken out, gone with no removal
                // and no merge, or the removal one more entry follows not shown: the forge has
                // not caught up. Never a reason to arm.
                None if named => return Next::Wait,
                None => {}
            }
        }
        if pull.mergeable == Mergeable::Conflicting {
            return Next::End(End::Conflict(CONFLICT.to_owned()));
        }
        Next::Checks
    }

    fn whose(&self, entry: &Entry, viewer: &str) -> Whose {
        let named = |n: &String| match note(n) {
            Note::Armed { head, entry: e } => head == self.head() && e == entry.id,
            Note::Taking { entry: e } => e == entry.id,
            _ => false,
        };
        if self.open().iter().any(named) {
            return Whose::Noted;
        }
        match self.arming() {
            Some((_, false)) if entry.enqueuer.login == viewer => Whose::Unnoted,
            _ => Whose::Other,
        }
    }

    /// A removal after the open arming note: why the entry is gone, from the forge's words. A
    /// pull request that conflicts with its base is a conflict. A queue whose required checks
    /// failed, timed out or were cancelled buys `R` one more entry, whichever it was. After
    /// that entry a failed check is a conflict, and any other drop an ask naming both. A drop
    /// for anything else that is not a merge is an ask, its own dequeue's included: the actor
    /// says whose it was.
    fn dropped(&self, pull: &Pull, removal: &Removal) -> Next {
        let reason = removal.reason.as_deref().unwrap_or("no reason given");
        let actor = removal
            .actor
            .as_ref()
            .map_or("no actor", |a| a.login.as_str());
        // The queue merged it: the merged state follows.
        if reason == "merged" {
            return Next::Wait;
        }
        let cause = removal.cause();
        if pull.mergeable == Mergeable::Conflicting || reason == "merge_conflict" {
            return Next::End(match &cause {
                Cause::Failed(checks) => broken(checks),
                Cause::Late(_) | Cause::Unknown => End::Conflict(CONFLICT.to_owned()),
            });
        }
        let drop = match &cause {
            Cause::Failed(checks) | Cause::Late(checks) => {
                let told: Vec<String> = checks.iter().map(Ended::told).collect();
                format!("{reason}, by {actor}; {}", told.join(", "))
            }
            Cause::Unknown => format!("{reason}, by {actor}"),
        };
        match (self.again(), cause) {
            // Before the cause: the read that bought the entry decides again once it is noted.
            (Some((bought, _)), _) if bought == removal.id => Next::Checks,
            (Some(_), Cause::Failed(checks)) => Next::End(broken(&checks)),
            (Some((_, first)), Cause::Late(_) | Cause::Unknown) => Next::End(End::Ask(format!(
                "the merge queue dropped the pull request ({drop}) after dropping it once before ({first}), and this script enqueues a head again only once"
            ))),
            (None, cause @ (Cause::Failed(_) | Cause::Late(_))) => Next::Again {
                removal: removal.id.clone(),
                drop,
                cause,
            },
            (None, Cause::Unknown) => Next::End(End::Ask(format!(
                "the merge queue dropped the pull request ({drop}), and this script enqueues a head again only when the queue itself drops it for required checks that failed, timed out or were cancelled"
            ))),
        }
    }

    /// A check gate's end for a conflicting pull request whose checks have not all passed.
    fn unrunnable(&self, pull: &Pull) -> Option<End> {
        (self.gate == Gate::Check && pull.mergeable == Mergeable::Conflicting)
            .then(|| End::Fix(UNRUNNABLE.to_owned()))
    }

    /// Before spending the head's retry, distinguish a miss where every unsuccessful
    /// job lacked a machine. An old check can outlive the attempt that reported it.
    async fn classify(&self, mut missing: BTreeSet<String>) -> Result<Checks, Halt> {
        let checks = self.patient(Forge::checks).await?;
        let request = self.machine();
        if let Some(ref request) = request {
            let stale = request.stale_runs(&checks);
            if !stale.is_empty() {
                return Ok(Checks::Resume(stale));
            }
        }
        let mut outstanding = request
            .as_ref()
            .map(machine::Request::outstanding)
            .unwrap_or_default();
        let mut pending = false;
        let mut unassigned = true;
        let mut late = None;
        let mut missed = Vec::new();
        // Every check that shows a failure, and whether one of them has no re-run left.
        let mut failing = Vec::new();
        let mut failed = false;
        for check in checks {
            missing.remove(check.name.as_str());
            let cancelled = check.bucket == "cancel" || check.state == "CANCELLED";
            let timed = cancelled || check.state == "TIMED_OUT";
            if !timed && check.bucket != "fail" {
                if check.bucket == "pending" {
                    pending = true;
                } else {
                    outstanding.remove(check.name.as_str());
                }
                continue;
            }
            let Some((run, job)) = check.ids().map(|(r, j)| (r.to_owned(), j.to_owned())) else {
                if timed {
                    late.get_or_insert(check.name);
                } else {
                    failed = true;
                    failing.push(check.name);
                }
                continue;
            };
            let mut jobs = vec![forge::Unpassed {
                name: check.name.clone(),
                conclusion: check.state.to_lowercase(),
            }];
            // The jobs API may already show the new attempt while the required check still
            // names the one the retry note re-ran.
            let mut needs_machine = false;
            if !self.reran(&job) {
                let summary = Some(check.name.as_str()) == self.summary;
                if cancelled || (summary && check.state == "FAILURE") {
                    let shown = self.patient(|f| f.jobs(&run)).await?;
                    // The API still shows another attempt: nothing yet to judge this one by.
                    if !shown.holds(&job) {
                        pending = true;
                        continue;
                    }
                    needs_machine = cancelled && shown.unassigned(&job);
                    // A failed test job can itself cause its siblings to be cancelled, and can
                    // stand behind a summary that found no machine.
                    if summary && (needs_machine || !cancelled) {
                        match shown.summary(&job) {
                            forge::Summary::Pending => {
                                pending = true;
                                continue;
                            }
                            forge::Summary::Unassigned(behind) => {
                                jobs = behind;
                                needs_machine = true;
                            }
                            forge::Summary::Failed(_) if !timed && self.retry().is_some() => {
                                failed = true;
                            }
                            forge::Summary::Failed(behind) | forge::Summary::Late(behind) => {
                                needs_machine = false;
                                if !behind.is_empty() {
                                    jobs = behind;
                                }
                            }
                        }
                    }
                } else if !timed && self.retry().is_some() {
                    failed = true;
                }
                if !timed && !needs_machine {
                    failing.push(check.name.clone());
                }
            }
            if !needs_machine {
                outstanding.remove(check.name.as_str());
            }
            unassigned &= needs_machine;
            missed.push(Missed {
                name: check.name,
                state: check.state,
                run,
                job,
                link: check.link,
                jobs,
            });
        }
        if failed {
            return Ok(Checks::Failed(failing));
        }
        if !missing.is_empty() || pending {
            let missing = missing.into_iter().collect();
            return Ok(if request.is_some() && outstanding.is_empty() {
                Checks::OtherPending(missing)
            } else {
                Checks::Pending(missing)
            });
        }
        if let Some(name) = late {
            return Ok(Checks::Late(name));
        }
        if !missed.is_empty() {
            return Ok(if unassigned {
                Checks::Unassigned(missed)
            } else {
                Checks::Missed(missed)
            });
        }
        Ok(Checks::Passed)
    }

    /// GitHub refuses a re-run while any job of the run is going, required or not.
    async fn finished(&self, missed: &[Missed]) -> Result<Option<BTreeMap<String, u64>>, Halt> {
        let mut attempts = BTreeMap::new();
        for check in missed {
            if !attempts.contains_key(&check.run) {
                let run = self.patient(|f| f.run(&check.run)).await?;
                if run.status != "completed" {
                    return Ok(None);
                }
                attempts.insert(check.run.clone(), run.attempt);
            }
        }
        Ok(Some(attempts))
    }

    /// Step 4, then step 5: the required checks on `R`, then the pull request read again, so
    /// they are `R`'s; then the arm, the one re-run, a fix or an ask. That read decides on all it
    /// holds, as any read does, and the checks count only when it still calls for them. Its
    /// ask is step 8's, since that read shows no entry: an open arming note's enqueue may
    /// still show one, and only step 8 decides what the ask closes.
    async fn checks(&mut self, before: &Pull) -> Result<Flow, Halt> {
        let required = self.patient(|f| f.required_checks(before)).await?;
        let checks = self.classify(required.clone()).await?;
        if !matches!(checks, Checks::Passed)
            && let Some(end) = self.unrunnable(before)
        {
            return Ok(Flow::End(end));
        }
        match checks {
            Checks::Pending(missing) => return Ok(Flow::PendingChecks { missing }),
            // The forge still shows the attempt the retry re-ran: the same jobs, the same failure.
            Checks::Missed(ref missed) if missed.iter().all(|m| self.reran(&m.job)) => {
                return Ok(Flow::Wait);
            }
            _ => {}
        }
        let pull = self.patient(Forge::pull).await?;
        if !matches!(self.decide(&pull), Next::Checks) {
            return Ok(Flow::Decide(Box::new(pull)));
        }
        // A retarget or a change to branch protection or rulesets can invalidate the list.
        if before.base_ref_name != pull.base_ref_name
            || required != self.patient(|f| f.required_checks(&pull)).await?
        {
            return Ok(Flow::Wait);
        }
        let late = |name: &str| {
            format!(
                "the required check {name} on {} timed out or was cancelled, and the retry for this head is used or cannot be made",
                self.reviewed
            )
        };
        match checks {
            Checks::Passed => {
                self.over("passed").await?;
                match self.gate {
                    Gate::Ship => self.arm(&pull).await,
                    Gate::Check => Ok(Flow::End(End::Passed)),
                }
            }
            Checks::OtherPending(missing) => {
                self.note(format!("machine wait ended for {}", self.reviewed))
                    .await?;
                Ok(Flow::PendingChecks { missing })
            }
            Checks::Resume(stale) => self.resume(stale).await,
            Checks::Unassigned(missed) => {
                let Some(runs) = self.finished(&missed).await? else {
                    return Ok(Flow::Wait);
                };
                self.request_machine(&missed, runs).await
            }
            Checks::Missed(missed) if self.retry().is_none() => {
                let Some(attempts) = self.finished(&missed).await? else {
                    if self.machine().is_some() {
                        self.note(format!("machine wait ended for {}", self.reviewed))
                            .await?;
                    }
                    return Ok(Flow::Wait);
                };
                let runs: Vec<_> = attempts.keys().cloned().collect();
                let jobs: Vec<_> = missed.iter().map(|m| m.job.as_str()).collect();
                let told: Vec<String> = missed.iter().map(Missed::told).collect();
                let what = format!(
                    "{RERAN}{}, jobs {}; {}",
                    runs.join(" "),
                    jobs.join(" "),
                    told.join("; ")
                );
                self.note(format!("{RETRY}{}: {what}", self.reviewed))
                    .await?;
                // The note spends the retry, so no re-run is made twice; whether this one
                // landed, the jobs' ids say, and the same ids still shown are waited out.
                for run in runs {
                    if let Err(why) = self.write(|f| f.rerun(&run))? {
                        eprintln!("cm run: ship: the re-run of run {run} failed: {why}");
                    }
                }
                Ok(Flow::Wait)
            }
            // After the retry, only a timeout or cancellation is left here: a failure it did
            // not re-run is `Failed`.
            Checks::Missed(missed) => {
                let name = (missed.iter().find(|m| !self.reran(&m.job)))
                    .or(missed.first())
                    .map_or("", |m| m.name.as_str());
                let why = late(name);
                self.over(&format!("did not pass: {why}")).await?;
                Err(Halt::Out(why))
            }
            Checks::Late(name) => {
                let why = late(&name);
                self.over(&format!("did not pass: {why}")).await?;
                Err(Halt::Out(why))
            }
            Checks::Failed(names) => {
                let checks = if names.len() == 1 { "check" } else { "checks" };
                let why = format!(
                    "the required {checks} {} on {} failed",
                    names.join(", "),
                    self.reviewed
                );
                self.over(&format!("did not pass: {why}")).await?;
                if self.arming().is_some() {
                    // An interrupted enqueue may still show an entry on the final read.
                    Err(Halt::Out(why))
                } else {
                    Ok(Flow::End(End::Fix(why)))
                }
            }
            Checks::Pending(missing) => Ok(Flow::PendingChecks { missing }),
        }
    }

    /// Step 5: a note first, naming the newest removal, then `cm/ship` on `R`, then the one
    /// call that enqueues only while the head is `R`, then a note naming the entry.
    async fn arm(&mut self, pull: &Pull) -> Result<Flow, Halt> {
        let after = pull.removal().map_or("none", |r| r.id.as_str());
        self.note(format!("{ARMING}{}{AFTER}{after}", self.reviewed))
            .await?;
        let reviewed = &self.reviewed;
        self.patient(|f| f.status(reviewed)).await?;
        match self.write(|f| f.enqueue(&pull.id, reviewed))? {
            Ok(entry) => {
                self.note(format!("{ARMED}{}, entry {entry}", self.reviewed))
                    .await?;
                Ok(Flow::Wait)
            }
            Err(why) => Ok(Flow::Failed(format!("the enqueue failed: {why}"))),
        }
    }

    /// Takes this script's entry out of the queue, after a note naming it.
    async fn take_out(&mut self, pull: &Pull, entry: &str) -> Result<Result<(), String>, Halt> {
        self.note(format!("{TAKING}{entry}{OUT}")).await?;
        Ok(self
            .write(|f| f.dequeue(&pull.id))?
            .map_err(|why| format!("the dequeue of entry {entry} failed: {why}")))
    }

    /// Step 7: the merge is accepted only when an open arming note names `R`, its first
    /// parent is on the base branch, and its tree is `R` put on that parent. A Git command
    /// that fails is a merge that cannot be read yet, not one that differs.
    fn accept(&self, pull: &Pull) -> Result<End, String> {
        let merge = pull.merge_commit.as_ref().map(|c| c.oid.as_str());
        let ask = |why: &str| {
            End::Ask(format!(
                "merged as {}, reviewed at {}: {why}",
                merge.unwrap_or("no merge commit"),
                self.reviewed
            ))
        };
        if self.arming().is_none() {
            return Ok(ask("no arming note of this script names the reviewed head"));
        }
        let Some(merge) = merge.map(Oid::parse).and_then(Result::ok) else {
            return Ok(ask("the forge names no merge commit"));
        };
        let (dir, read) = (self.forge.dir, |e: Error| e.to_string());
        let base = git::remote_tip(dir, &pull.base_ref_name).map_err(read)?;
        git::fetch(dir, &format!("refs/pull/{}/head", self.forge.number)).map_err(read)?;
        let object = format!("{}^{{commit}}", self.reviewed);
        // `cat-file -e` exits 128 for a missing `R^{commit}`; `rev-parse --verify` exits 1.
        if !git::holds(dir, &["rev-parse", "--verify", "--quiet", &object]).map_err(read)? {
            git::fetch(dir, self.head()).map_err(read)?;
        }
        let parent = git::commit(dir, &format!("{merge}^")).map_err(read)?;
        if !git::ancestor(dir, &parent, &base).map_err(read)? {
            return Ok(ask(&format!(
                "its first parent is not on {}",
                pull.base_ref_name
            )));
        }
        let tree = git::git(dir, &["rev-parse", &format!("{merge}^{{tree}}")]).map_err(read)?;
        let put = ["merge-tree", "--write-tree", parent.as_str(), self.head()];
        let put = git::run(dir, &put).map_err(|e| e.to_string())?;
        let first = String::from_utf8_lossy(&put.stdout)
            .lines()
            .next()
            .map(str::to_owned);
        match put.status.code() {
            Some(0) if first.as_deref() == Some(tree.as_str()) => Ok(End::Accept(merge)),
            // 1 is a conflict: `R` does not go onto that parent cleanly.
            Some(0 | 1) => Ok(ask(
                "its tree is not the reviewed head put on its first parent",
            )),
            _ => Err(format!("git merge-tree: {}", git::stderr(&put))),
        }
    }

    /// Step 8, reached when time runs out, a failed write leaves nothing decisive, or step 4
    /// asks. The last read decides like any other; then it takes out only this script's own
    /// entry, and the read back decides again, with no write after it. Its ask closes the
    /// notes only on a read that decides, or shows nothing of the script's in the queue, on
    /// its way out or still to show: an entry still live, one not read, or an open arming
    /// note no entry, removal or merge has answered stays the next claim's to watch, so its
    /// drop is asked about and never armed past.
    async fn out(&mut self, why: String) -> Result<End, Halt> {
        self.check_cancelled()?;
        let pull = match self.forge.pull() {
            Ok(pull) => pull,
            Err(Failed::Other(read)) => {
                return Ok(End::Ask(format!(
                    "{why}; the pull request could not be read: {read}"
                )));
            }
            Err(auth) => return Err(auth.into()),
        };
        if let Some(end) = self.ending(&pull, &why) {
            return self.close(end).await;
        }
        let mine = pull
            .merge_queue_entry
            .as_ref()
            .map(|e| (e.id.clone(), self.whose(e, &pull.viewer)));
        let Some((entry, Whose::Noted | Whose::Unnoted)) = mine else {
            let ask = End::Ask(format!("{why}; {}", pull.described()));
            // A wait here is on the script's own entry: gone with no removal read yet, or
            // removed for the merge. A read that merely shows no entry settles no enqueue.
            if self.arming().is_some() || !matches!(self.decide(&pull), Next::Checks) {
                return Ok(ask);
            }
            if self.now() >= self.deadline
                && let Some(request) = self.machine()
            {
                match self.at_deadline(&request) {
                    Ok(Some(end)) => return self.close(end).await,
                    Ok(None) => {}
                    Err(Halt::Out(read)) => {
                        return self.close(End::Ask(format!("{why}; {read}"))).await;
                    }
                    Err(halt) => return Err(halt),
                }
            }
            return self.close(ask).await;
        };
        let took = match self.take_out(&pull, &entry).await? {
            Ok(()) => format!("took its entry {entry} out of the queue"),
            Err(failed) => format!("could not take its entry {entry} out of the queue: {failed}"),
        };
        self.check_cancelled()?;
        let back = match self.forge.pull() {
            Ok(back) => back,
            Err(Failed::Other(read)) => {
                return Ok(End::Ask(format!(
                    "{why}; {took}; the pull request could not be read back: {read}"
                )));
            }
            Err(auth) => return Err(auth.into()),
        };
        match self.ending(&back, &why) {
            Some(End::Fix(fix)) => Ok(End::Fix(format!("{fix}; {took}"))),
            Some(End::Ask(ask)) => self.close(End::Ask(format!("{why}; {took}; {ask}"))).await,
            Some(end) => Ok(end),
            None => Ok(End::Ask(format!("{why}; {took}; {}", back.described()))),
        }
    }

    /// What a read in step 8 ends in by itself: the ending it decides, or its merge proved or
    /// asked about, or a drop this pass is too late to buy one more entry for: a conflict when
    /// checks failed, else an ask. Any other decision belongs to the minutes step 8 does not
    /// reopen.
    fn ending(&self, pull: &Pull, why: &str) -> Option<End> {
        match self.decide(pull) {
            Next::End(end) => Some(end),
            Next::Accept => Some(self.accept(pull).unwrap_or_else(|read| {
                End::Ask(format!("{why}; the merge could not be read: {read}"))
            })),
            Next::Checks => self.unrunnable(pull),
            Next::Again {
                cause: Cause::Failed(checks),
                ..
            } => Some(broken(&checks)),
            Next::Again { drop, .. } => Some(End::Ask(format!(
                "{why}; the merge queue dropped the pull request ({drop}), and this pass ended before it could enqueue the head again"
            ))),
            _ => None,
        }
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
