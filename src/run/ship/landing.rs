//! A cancel or a bug replacement may end work only after ship has let go of it.
//! Read the work before the forge, then send exactly that read with the clear.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use super::Step;
use super::forge::{self, Forge, Pull, State};
use super::{Halt, Pass, Queue, Whose, direct, gate_notes};
use crate::Ctx;
use crate::api::{self, Client, types};
use crate::error::Error;
use crate::id::{Id, same};
use crate::plan::{call, view, with};
use crate::reason::{Flag, Reason};
use types::{CardView, EventView, ProblemPlainCode, RevisionBody, RoleView, Written};

#[derive(Debug)]
pub enum Stop {
    Working {
        card: String,
        gate: Option<String>,
    },
    Unverified {
        card: String,
        why: String,
    },
    Landed {
        card: String,
        commit: String,
        next: &'static str,
    },
    Queued {
        card: String,
        entry: String,
    },
    Pending {
        card: String,
        pull: String,
    },
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Working { card, gate } => {
                write!(f, "The ship gate for {card} is working. ")?;
                if let Some(gate) = gate {
                    write!(
                        f,
                        "To stop it, run cm force --card {gate} release --reason 'Stop shipment of {card}' and retry the cancel or replacement immediately, before ship claims it again."
                    )
                } else {
                    write!(
                        f,
                        "Find the working gate with cm board, release it with cm force --card <gate> release --reason 'Stop shipment of {card}' and retry immediately."
                    )
                }
            }
            Self::Unverified { card, why } => {
                write!(f, "{why} ")?;
                manual_help(f, card)
            }
            Self::Landed { card, commit, next } => {
                write!(f, "{card} has landed as {commit}. {next}")
            }
            Self::Queued { card, entry } => write!(
                f,
                "{card} is still queued. {entry}. Check the entry with its owner before retrying."
            ),
            Self::Pending { card, pull } => {
                write!(
                    f,
                    "The queue has not confirmed the outcome for {card}. Check {pull}. "
                )?;
                manual_help(f, card)
            }
        }
    }
}

fn manual_help(f: &mut fmt::Formatter<'_>, card: &str) -> fmt::Result {
    write!(
        f,
        "Only after verifying that nothing is queued or pending and no change remains on main, run cm card clear-landing --card {card} --reason '<what you verified>' and retry."
    )
}

fn clearing(epoch: &Id) -> Result<Client, Error> {
    with(epoch, "plan").map_err(|why| Error::Input(format!(
        "{why}. Clearing a landing mark needs landing:clear:all. Mint it with cm --epoch {epoch} token mint --template landing:clear:all --slot plan --key <file> --for 10m"
    )))
}

pub(crate) enum Action<'a> {
    Cancel(types::DependentsWord),
    Replace,
    BugClaim { client: &'a Client, claim: &'a str },
}

impl Action<'_> {
    fn landed(&self, card: &str, commit: &str) -> Error {
        let next = match self {
            Self::Cancel(_) => "Check main and settle the shipment before cancelling.",
            Self::Replace | Self::BugClaim { .. } => "Use resume or a forced ship.",
        };
        Error::Landing(Stop::Landed {
            card: card.to_owned(),
            commit: commit.to_owned(),
            next,
        })
    }

    async fn clear(
        &self,
        epoch: &Id,
        card: &str,
        checked: types::CheckedLanding,
    ) -> Result<Written, Error> {
        match self {
            Self::Cancel(_) | Self::Replace => call!(
                clearing(epoch)?,
                clear_landing,
                epoch.as_str(),
                card,
                &checked
            ),
            Self::BugClaim { client, claim } => {
                let body = types::LandingBodyCheckedLanding {
                    form: types::LandingBodyCheckedLandingForm::Checked,
                    lineage: checked.lineage,
                    generation: checked.generation,
                    submissions: checked.submissions,
                    ship_generation: checked.ship_generation,
                    reason: checked.reason,
                }
                .into();
                call!(client, edit_landing, epoch.as_str(), claim, card, &body)
            }
        }
    }
}

fn marked(seen: &CardView) -> bool {
    matches!(&seen.detail.role, RoleView::WorkView(work) if work.landing == Some(true))
}

async fn checked(
    epoch: &Id,
    seen: &CardView,
    reason: String,
) -> Result<types::CheckedLanding, Error> {
    let card = &seen.line.card;
    let RoleView::WorkView(work) = &seen.detail.role else {
        return Err(Error::Input(format!(
            "Name the work card instead of {card}."
        )));
    };
    if !marked(seen) {
        return Err(Error::Input(format!(
            "{card} has no landing mark to clear."
        )));
    }
    let Some(ship_generation) = work.ship_generation else {
        let gate = gates(epoch, seen).await?.into_iter().find(|g| g.working);
        return Err(Error::Landing(Stop::Working {
            card: card.clone(),
            gate: gate.map(|g| g.card),
        }));
    };
    Ok(types::CheckedLanding {
        lineage: seen.lineage.clone(),
        generation: seen.detail.generation,
        submissions: seen.detail.submissions,
        ship_generation,
        reason,
    })
}

pub(crate) async fn manual(ctx: &Ctx, card: &Id, reason: String) -> Result<(), Error> {
    let reason = Reason::given(Flag::Reason, Some(reason))?;
    let epoch = ctx.epoch()?;
    let seen = view(epoch, card).await?;
    let body = checked(epoch, &seen, reason.into_text()).await?;
    ctx.answer(&call!(
        clearing(epoch)?,
        clear_landing,
        epoch.as_str(),
        card.as_str(),
        &body
    )?)
}

/// A gate names its submission by number. Its receipt pins that number even
/// when earlier history is missing. The standing also carries a current submission.
fn submissions(seen: &CardView) -> BTreeMap<u32, &RevisionBody> {
    let mut revisions = BTreeMap::new();
    let mut number = 0u32;
    for row in &seen.history {
        let revision = match &row.event {
            Some(EventView::SubmitView(s)) if same(&s.card, &seen.line.card) => Some(&s.revision),
            // A continue opens new gates at the previous revision.
            Some(EventView::ForceView(f)) if same(&f.card, &seen.line.card) => {
                let types::FormView::ContinueForm(c) = &f.form else {
                    continue;
                };
                c.revision.as_ref()
            }
            _ => continue,
        };
        number = match &row.receipt {
            Some(types::Receipt::Submitted(r)) => r.submission,
            _ => number.saturating_add(1),
        };
        if let Some(revision) = revision {
            revisions.insert(number, revision);
        }
    }
    if let types::StateView::OpenView(open) = &seen.detail.standing
        && let Some(revision) = &open.submission.revision
    {
        revisions.insert(seen.detail.submissions, revision);
    }
    revisions
}

fn forge(url: &str) -> Result<Forge<'static>, Error> {
    if let Some((repo, _)) = url.rsplit_once("/pull/") {
        let repo = crate::worktree::repository_of(repo);
        if let Some(number) = forge::number(url, &repo) {
            return Ok(Forge {
                dir: Path::new("."),
                repo,
                number,
            });
        }
    }
    Err(Error::Input(format!(
        "Check the submitted pull request address {url}."
    )))
}

fn read(forge: &Forge<'_>) -> Result<Pull, Error> {
    forge.pull().map_err(|why| Error::Tool {
        command: format!("read {}#{}", forge.repo, forge.number),
        why: why.to_string(),
    })
}

fn unmerged(action: &Action<'_>, card: &str, pull: &Pull) -> Result<(), Error> {
    if pull.state == State::Merged {
        let commit = pull
            .merge_commit
            .as_ref()
            .map_or("an unknown commit", |c| c.oid.as_str());
        return Err(action.landed(card, commit));
    }
    Ok(())
}

fn occupied(card: &str, pull: &Pull) -> Error {
    Error::Landing(Stop::Queued {
        card: card.to_owned(),
        entry: pull.described(),
    })
}

/// A merge by hand has no mark. Only this read is best effort.
fn unmarked(action: &Action<'_>, seen: &CardView) -> Result<(), Error> {
    let mut checked = BTreeSet::new();
    let card = &seen.line.card;
    for revision in submissions(seen).into_values().rev() {
        let RevisionBody::PullBody(submitted) = revision else {
            continue;
        };
        if !checked.insert(&submitted.pull) {
            continue;
        }
        match forge(&submitted.pull).and_then(|f| read(&f)) {
            Err(why) => eprintln!(
                "cm: couldn't check whether {card} landed. Continuing without that check. {why}"
            ),
            Ok(pull) => {
                unmerged(action, card, &pull)?;
                if pull.merge_queue_entry.is_some() {
                    return Err(occupied(card, &pull));
                }
            }
        }
    }
    Ok(())
}

struct ShipGate {
    card: String,
    working: bool,
    submission: u32,
    notes: Vec<String>,
}

/// Follow the cards opened by the submission and each review, including a
/// gate named only by a judgment. A later submission can have an empty gate.
async fn gates(epoch: &Id, work: &CardView) -> Result<Vec<ShipGate>, Error> {
    let mut found = Vec::new();
    let mut asked = vec![work.line.card.clone()];
    let mut next = crate::adjudicate::named(&[work], &asked);
    let read = with(epoch, "read")?;
    while let Some(card) = next.pop() {
        if asked.iter().any(|a| same(a, &card)) {
            continue;
        }
        asked.push(card.clone());
        let gate = call!(read, get_card, epoch.as_str(), &card)?;
        if !gate
            .line
            .subject
            .as_deref()
            .is_some_and(|s| same(s, &work.line.card))
        {
            continue;
        }
        if let RoleView::AfterView(after) = &gate.detail.role {
            if same(&gate.line.lane, crate::run::SHIP) {
                found.push(ShipGate {
                    card,
                    submission: after.submission,
                    working: gate.line.state == types::StateWord::Working,
                    notes: gate_notes(&gate),
                });
            }
            next.extend(crate::adjudicate::named(&[&gate], &asked));
        }
    }
    found.sort_by_key(|gate| gate.submission);
    Ok(found)
}

fn on_main(forge: &Forge<'_>, commit: &crate::git::Oid) -> Result<bool, Error> {
    forge.holds("main", commit).map_err(|why| Error::Tool {
        command: format!("check {} main for {commit}", forge.repo),
        why: why.to_string(),
    })
}

/// Bind a gate to the head it judged, even after another submission or a continue.
fn attempt<'a>(
    card: &str,
    gate: &'a ShipGate,
    revisions: &BTreeMap<u32, &'a RevisionBody>,
) -> Result<(&'a str, Queue<'a>), Error> {
    let Some(RevisionBody::PullBody(pr)) = revisions.get(&gate.submission) else {
        return Err(Error::Landing(Stop::Unverified {
            card: card.to_owned(),
            why: format!(
                "Check {card}'s submission {}. Its ship gate has no pull request to verify.",
                gate.submission
            ),
        }));
    };
    Ok((
        &pr.pull,
        Queue {
            notes: &gate.notes,
            head: &pr.head,
        },
    ))
}

impl Pass<'_> {
    /// A mark covers the work, including earlier submissions. The live pass
    /// already has the current notes and the read that settled its queue.
    pub(super) async fn check_attempts(
        &self,
        current: &Pull,
        dequeued: bool,
    ) -> Result<bool, Halt> {
        let mut main = None;
        let mut attempted = self.check_direct(&self.queue(), &mut main)?;
        if self.submission == 1 {
            return Ok(attempted);
        }
        let card = self.subject()?;
        let work = call!(
            with(self.epoch, "read")?,
            get_card,
            self.epoch.as_str(),
            card
        )?;
        let revisions = submissions(&work);
        for gate in gates(self.epoch, &work).await? {
            if same(&gate.card, &self.card) {
                continue;
            }
            let (url, queue) = attempt(card, &gate, &revisions)?;
            let previous = forge(url)?;
            if !same(&previous.repo, &self.forge.repo) {
                return Err(Halt::Out(format!(
                    "Check the earlier shipment of {card} in {} before retrying.",
                    previous.repo
                )));
            }
            attempted |= self.check_direct(&queue, &mut main)?;
            if queue.arming().is_none() {
                continue;
            }
            attempted = true;
            let settled = if previous.number == self.forge.number {
                self.queue().arming().is_some() || queue.settled(current, dequeued)
            } else {
                queue.settled(
                    &self
                        .patient_at(queue.head, Step::EarlierPull, |_| previous.pull())
                        .await?,
                    false,
                )
            };
            if !settled {
                return Err(Halt::Out(format!(
                    "Check the earlier queue entry for {url} before retrying."
                )));
            }
        }
        Ok(attempted)
    }
}

async fn inspect(action: &Action<'_>, epoch: &Id, work: &CardView) -> Result<(), Error> {
    let card = &work.line.card;
    let gates = gates(epoch, work).await?;
    let revisions = submissions(work);
    let mut pulls = BTreeMap::new();
    let mut attempted = false;
    for gate in &gates {
        let (url, queue) = attempt(card, gate, &revisions)?;
        let f = forge(url)?;
        attempted |= queue.arming().is_some();
        match direct::exposure(&queue, |commit| on_main(&f, commit))? {
            direct::Exposure::NoPush => {}
            direct::Exposure::OffMain => attempted = true,
            direct::Exposure::Landed(commit) => return Err(action.landed(card, commit.as_str())),
        }
        // Keep the most recent attempt for a pull across resubmissions.
        if queue.arming().is_some() || !pulls.contains_key(url) {
            pulls.insert(url, queue);
        }
    }
    for revision in revisions.values() {
        let RevisionBody::PullBody(pr) = revision else {
            continue;
        };
        pulls.entry(&pr.pull).or_insert(Queue {
            notes: &[],
            head: &pr.head,
        });
    }
    if pulls.is_empty() {
        return Err(Error::Landing(Stop::Unverified {
            card: card.clone(),
            why: format!(
                "Check {card}'s history. No ship gate and pull request could be verified."
            ),
        }));
    }
    for (url, queue) in pulls {
        let f = forge(url)?;
        let mut pull = read(&f)?;
        unmerged(action, card, &pull)?;
        let dequeued = pull.merge_queue_entry.is_some();
        if let Some(entry) = &pull.merge_queue_entry {
            if matches!(queue.whose(entry, &pull.viewer), Whose::Other) {
                return Err(occupied(card, &pull));
            }
            attempted = true;
            f.dequeue(&pull.id).map_err(|why| Error::Tool {
                command: format!("dequeue {}#{} entry {}", f.repo, f.number, entry.id),
                why: why.to_string(),
            })?;
            eprintln!(
                "cm: dequeued {url} entry {} for {card}. Checking the pull request again.",
                entry.id
            );
            pull = read(&f)?;
            unmerged(action, card, &pull)?;
            if pull.merge_queue_entry.is_some() {
                return Err(occupied(card, &pull));
            }
        }
        if !queue.settled(&pull, dequeued) {
            return Err(Error::Landing(Stop::Pending {
                card: card.clone(),
                pull: url.to_owned(),
            }));
        }
    }
    if !attempted {
        return Err(Error::Landing(Stop::Unverified {
            card: card.clone(),
            why: format!(
                "Check {card}'s ship notes. They show no enqueue or direct landing to verify."
            ),
        }));
    }
    Ok(())
}

/// A bug can be filed on a gate, or on another bug. Follow its subject
/// chain to the work card that owns the submission and landing mark.
pub(crate) async fn subject(epoch: &Id, name: &str) -> Result<CardView, Error> {
    let read = with(epoch, "read")?;
    let mut seen = call!(read, get_card, epoch.as_str(), name)?;
    let mut visited = Vec::new();
    while let Some(parent) = &seen.line.subject {
        if visited.contains(parent) {
            return Err(Error::BadReply {
                operation: "get_card",
                why: format!("the subject chain repeats {parent}"),
            });
        }
        visited.push(seen.line.card);
        seen = call!(read, get_card, epoch.as_str(), parent)?;
    }
    Ok(seen)
}

/// Re-read all affected cards after a refusal. Finish the forge checks for
/// the whole set before clearing any mark. A stale clear invalidates both
/// reads, even if a previous attempt already took an entry out.
async fn resolve(epoch: &Id, action: &Action<'_>, cards: &[CardView]) -> Result<(), Error> {
    let read = with(epoch, "read")?;
    let mut clears = Vec::new();
    let names = match (action, cards) {
        (Action::Cancel(types::DependentsWord::Cancel), [root, ..]) => {
            let board = call!(read, get_board, epoch.as_str(), None)?;
            let mut names = vec![root.line.card.clone()];
            names.extend(crate::plan::waiting_on(&board.cards, &root.line.card));
            names
        }
        _ => cards.iter().map(|c| c.line.card.clone()).collect(),
    };
    for card in &names {
        let seen = call!(read, get_card, epoch.as_str(), card)?;
        if marked(&seen) {
            let body = checked(
                epoch,
                &seen,
                "Checked the queue and main before ending the work.".to_owned(),
            )
            .await?;
            inspect(action, epoch, &seen).await?;
            clears.push((card, body));
        } else if !cards.iter().any(|original| {
            same(card, &original.line.card)
                && !marked(original)
                && original.detail.submissions == seen.detail.submissions
        }) {
            unmarked(action, &seen)?;
        }
    }
    for (card, body) in clears {
        action.clear(epoch, card, body).await?;
    }
    Ok(())
}

pub(crate) async fn guard(
    epoch: &Id,
    action: Action<'_>,
    cards: &[CardView],
    send: impl AsyncFn() -> Result<Written, Error>,
) -> Result<Written, Error> {
    for seen in cards.iter().filter(|seen| !marked(seen)) {
        unmarked(&action, seen)?;
    }
    let mut answer = send().await;
    for _ in 0..2 {
        if !matches!(&answer, Err(Error::Refused(types::Problem::Plain(p))) if p.code == ProblemPlainCode::Landing)
        {
            break;
        }
        match resolve(epoch, &action, cards).await {
            Err(Error::Refused(types::Problem::Plain(p)))
                if p.code == ProblemPlainCode::StaleEdit =>
            {
                resolve(epoch, &action, cards).await?;
            }
            other => other?,
        }
        answer = send().await;
    }
    answer
}
