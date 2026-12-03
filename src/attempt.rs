#![allow(deprecated)]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::commands::{closed, write_unit};
use crate::evidence::{CampaignFile, WorkerPr, WorkerPrSlot};
use crate::host::{Host, instant, stamp};
use crate::journal;
use crate::outcome::{self, Arg, Input, Next, Outcome, Violation};
use crate::state::{
    Attempt, AttemptOutcome, Ended, External, Lane, ObservedContext, ObservedTurn, Phase, Release,
    Step,
};
use crate::store::{self, CM_DIR, Target, is_name, is_subcampaign_name, lock};

#[derive(Debug, Clone)]
pub enum Act {
    Status,
    Restart {
        lane: Lane,
        file: Option<PathBuf>,
    },
    Claim {
        coordinator: String,
        expect: u32,
    },
    Begin {
        kind: String,
    },
    Record {
        kind: String,
        id: String,
    },
    Reject {
        kind: String,
        request: String,
        receipt: String,
    },
    End {
        outcome: AttemptOutcome,
        file: Option<PathBuf>,
        at: Option<String>,
    },
}

#[derive(Default)]
pub(crate) struct DispatchOptions<'a> {
    pub generation: Option<u32>,
    pub job: bool,
    pub request: Option<&'a str>,
    pub turn: Option<&'a str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dispatch<'a> {
    Job,
    Standalone(&'a str),
}

impl<'a> Dispatch<'a> {
    pub(crate) fn kind(self) -> &'a str {
        match self {
            Self::Job => "thread",
            Self::Standalone(kind) => kind,
        }
    }
}

pub(crate) fn dispatch_intent(root: &Path, target: &str) -> Option<Dispatch<'static>> {
    use crate::tick::exec::{codex_dispatch::worker_declared, review_owed::universal_newlines};

    let bytes = std::fs::read(root.join(target).join("kickoff.md")).ok()?;
    let brief = String::from_utf8(universal_newlines(&bytes)).ok()?;
    if worker_declared(&brief) {
        return Some(Dispatch::Job);
    }
    let kind = brief.lines().find_map(|line| {
        let line = line.trim();
        line.strip_prefix("- ")
            .unwrap_or(line)
            .strip_prefix("Dispatch:")
    })?;
    match kind.trim() {
        "thread" => Some(Dispatch::Standalone("thread")),
        "session" => Some(Dispatch::Standalone("session")),
        "turn" => Some(Dispatch::Standalone("turn")),
        _ => None,
    }
}

pub(crate) enum DispatchRecovery<'a> {
    Undispatched(Dispatch<'a>),
    Unreconciled(&'a External),
}

pub(crate) fn dispatch_recovery<'a>(
    attempt: &'a Attempt,
    intent: Option<Dispatch<'static>>,
    now: Timestamp,
) -> Option<DispatchRecovery<'a>> {
    if attempt.ended.is_some() {
        return None;
    }
    let latest = attempt
        .actions
        .iter()
        .rev()
        .find(|action| !launch_metadata(&action.kind));
    match latest {
        Some(action) if action.request.is_some() && action.rejection.is_some() => {
            let retry = if action.job && action.kind == "thread" {
                Dispatch::Job
            } else {
                Dispatch::Standalone(&action.kind)
            };
            (!expired(attempt, now)).then_some(DispatchRecovery::Undispatched(retry))
        }
        Some(action)
            if action.id.is_none()
                && (action.request.is_some()
                    || intent.is_some_and(|dispatch| {
                        dispatch.kind() == action.kind
                            || (dispatch.kind() == "thread" && action.kind == "turn")
                    })) =>
        {
            Some(DispatchRecovery::Unreconciled(action))
        }
        Some(action)
            if action.kind == "thread"
                && action.id.is_some()
                && action.request.is_some()
                && !action.job
                && intent == Some(Dispatch::Standalone("thread")) =>
        {
            (!expired(attempt, now))
                .then_some(DispatchRecovery::Undispatched(Dispatch::Standalone("turn")))
        }
        None if !expired(attempt, now) => intent.map(DispatchRecovery::Undispatched),
        _ => None,
    }
}

fn pending_index(attempt: &Attempt) -> Option<usize> {
    let index = attempt.actions.len().checked_sub(1)?;
    let action = &attempt.actions[index];
    (action.id.is_none() && action.rejection.is_none()).then_some(index)
}

fn receipt_id(id: &str) -> bool {
    !id.is_empty() && !id.contains(|c: char| c.is_whitespace() || c.is_control())
}

fn new_request() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("create dispatch id: {error}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let id = u128::from_be_bytes(bytes);
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        id >> 96,
        (id >> 80) & 0xffff,
        (id >> 64) & 0xffff,
        (id >> 48) & 0xffff,
        id & 0xffffffffffff,
    ))
}

pub(crate) fn coordinator_label(given: &Option<String>) -> Option<String> {
    given.clone().or_else(|| {
        let value = std::env::var("CLAUDE_CODE_REMOTE_SESSION_ID").ok()?;
        let value = value.trim();
        if value.is_empty() {
            None
        } else {
            Some(session_label(value))
        }
    })
}

pub(crate) fn session_label(value: &str) -> String {
    match value.strip_prefix("cse_") {
        Some(id) => format!("session_{id}"),
        None => value.to_owned(),
    }
}

fn launch_metadata(kind: &str) -> bool {
    matches!(kind, "branch" | "repo")
}

fn reported_end_at(text: &str, attempt: &Attempt, now: Timestamp) -> Result<String, &'static str> {
    const FORMAT: &str = "--at must be an RFC 3339 timestamp";
    const FUTURE: &str = "--at is later than now";
    // Check the RFC 3339 shape before giving the date and time to Jiff.
    let Some((datetime, suffix)) = text.split_at_checked(19) else {
        return Err(FORMAT);
    };
    let bytes = datetime.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err(FORMAT);
    }
    let (fraction, offset) = if let Some(fraction_and_offset) = suffix.strip_prefix('.') {
        let digits = fraction_and_offset
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        if digits == 0 {
            return Err(FORMAT);
        }
        fraction_and_offset.split_at(digits)
    } else {
        ("", suffix)
    };
    match offset.as_bytes() {
        [b'Z' | b'z'] => {}
        [b'+' | b'-', tens, ones, b':', b'0'..=b'5', b'0'..=b'9']
            if matches!(
                [*tens, *ones],
                [b'0'..=b'1', b'0'..=b'9'] | [b'2', b'0'..=b'3']
            ) => {}
        _ => return Err(FORMAT),
    }

    // Jiff represents nanoseconds. A nonzero tail puts the instant between adjacent values.
    let (parsed, nonzero_tail) = if fraction.len() > 9 {
        let (nanos, tail) = fraction.split_at(9);
        (
            format!("{datetime}.{nanos}{offset}").parse(),
            tail.bytes().any(|digit| digit != b'0'),
        )
    } else {
        (text.parse(), false)
    };
    let floor: Timestamp = parsed.map_err(|_| FORMAT)?;
    if datetime.ends_with(":60") {
        let utc = jiff::tz::Offset::UTC.to_datetime(floor);
        if utc.hour() != 23 || utc.minute() != 59 || utc.day() != utc.days_in_month() {
            return Err("--at leap seconds must fall in the final minute of a UTC calendar month");
        }
    }
    let ceil = if nonzero_tail {
        floor
            .checked_add(jiff::SignedDuration::from_nanos(1))
            .map_err(|_| FUTURE)?
    } else {
        floor
    };
    if ceil > now {
        return Err(FUTURE);
    }
    if let Some(first) = attempt.actions.first() {
        let began = crate::plan::instant(&first.began)
            .ok_or("the attempt's first began time cannot be read")?;
        if floor < began {
            return Err("--at is earlier than the attempt's first began time");
        }
    }
    Ok(instant(floor))
}

/// Read launch metadata from this attempt only. A newer unfinished record must not revive
/// an older value of the same kind.
pub(crate) fn recorded_id<'a>(attempt: &'a Attempt, kind: &str) -> Option<&'a str> {
    attempt
        .actions
        .iter()
        .rev()
        .find(|action| action.kind == kind)?
        .id
        .as_deref()
}

pub(crate) struct RemoteTurn<'a> {
    pub thread: &'a str,
    pub turn: &'a str,
}

impl RemoteTurn<'_> {
    pub(crate) fn observation<'a>(&self, attempt: &'a Attempt) -> Option<&'a ObservedTurn> {
        attempt
            .observed_turn
            .as_ref()
            .filter(|read| read.thread == self.thread && read.turn == self.turn)
    }
}

fn thread_action(action: &External, lane: Lane) -> bool {
    action.kind == "thread" || (lane == Lane::ClaudeCloud && action.kind == "session")
}

/// An in-flight registration of a newer thread or turn supersedes an earlier observation.
fn turn_actions(attempt: &Attempt, lane: Lane) -> Option<(&External, Option<&External>)> {
    let mut actions = attempt.actions.iter().rev();
    let turn = actions.find(|action| action.kind == "turn" || thread_action(action, lane))?;
    if turn.kind != "turn" {
        return None;
    }
    let thread = actions.find(|action| thread_action(action, lane));
    Some((turn, thread))
}

pub(crate) const FRESH_SESSION: &str = "start a fresh session from the step's handoff, open findings, head and the diff since the last reviewed head";

fn over_cap(context: &ObservedContext) -> String {
    format!(
        "session {} is at {}k, over the {}k context cap (read {})",
        context.session,
        context.kilotokens(),
        crate::limits::CONTEXT_CAP_TOKENS / 1000,
        context.read_at
    )
}

fn sessions(attempt: &Attempt) -> impl Iterator<Item = &External> {
    attempt
        .actions
        .iter()
        .rev()
        .filter(|action| matches!(action.kind.as_str(), "thread" | "session"))
}

// While a newer session is being created, the one before it is still the one to keep reading,
// so `record session` naming it again stays refused.
pub(crate) fn last_recorded_session(attempt: &Attempt) -> Option<&str> {
    sessions(attempt).find_map(|action| action.id.as_deref())
}

pub(crate) fn current_context(attempt: &Attempt) -> Option<&ObservedContext> {
    let session = session_label(sessions(attempt).next()?.id.as_deref()?);
    attempt
        .observed_context
        .as_ref()
        .filter(|context| session_label(&context.session) == session)
}

pub(crate) fn turn_began(attempt: &Attempt, lane: Lane) -> Option<&str> {
    turn_actions(attempt, lane).map(|(turn, _)| turn.began.as_str())
}

pub(crate) fn remote_turn(attempt: &Attempt, lane: Lane) -> Option<RemoteTurn<'_>> {
    let (turn, thread) = turn_actions(attempt, lane)?;
    Some(RemoteTurn {
        thread: thread?.id.as_deref()?,
        turn: turn.id.as_deref()?,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerPrMatch {
    Current,
    EarlierTurn,
    Unmatched,
}

pub(crate) fn worker_pr_matches(step: &Step, target: &str, receipt: &WorkerPr) -> WorkerPrMatch {
    let identity = receipt.identity();
    let Some(attempt) = step
        .attempt
        .as_ref()
        .filter(|attempt| identity.step == target && identity.attempt == attempt.id)
    else {
        return WorkerPrMatch::Unmatched;
    };
    let lane = attempt.lane.or(step.lane).unwrap_or(Lane::Coordinator);
    let Some(index) = attempt.actions.iter().rposition(|turn| {
        turn.kind == "turn"
            && turn.request.as_deref() == Some(identity.request)
            && turn.id.as_deref() == Some(identity.turn)
            && (turn.generation..=attempt.generation).contains(&receipt.generation)
    }) else {
        return WorkerPrMatch::Unmatched;
    };
    let thread = attempt.actions[..index]
        .iter()
        .rev()
        .find(|action| thread_action(action, lane));
    if thread.and_then(|thread| thread.id.as_deref()) != Some(identity.thread) {
        return WorkerPrMatch::Unmatched;
    }
    if attempt.actions[index + 1..]
        .iter()
        .any(|action| action.kind == "turn" || thread_action(action, lane))
    {
        WorkerPrMatch::EarlierTurn
    } else {
        WorkerPrMatch::Current
    }
}

#[derive(Default)]
pub(crate) struct WorkerPrReceipts {
    pub current: Vec<(PathBuf, WorkerPr)>,
    pub unreadable: Option<(PathBuf, String)>,
}

impl WorkerPrReceipts {
    pub(crate) fn requires_coordinator(&self) -> bool {
        !self.current.is_empty() || self.unreadable.is_some()
    }
}

pub(crate) fn worker_pr_receipts(root: &Path, target: &str, step: &Step) -> WorkerPrReceipts {
    let mut receipts = WorkerPrReceipts::default();
    if !awaits_worker_pr(root, target, step) {
        return receipts;
    }
    let paths = match crate::evidence::worker_pr_paths(root, target) {
        Ok(paths) => paths,
        Err(error) => {
            receipts.unreadable = Some((
                crate::evidence::worker_pr_dir(root, target),
                error.to_string(),
            ));
            return receipts;
        }
    };
    for path in paths {
        match WorkerPr::read(root, &path) {
            Ok(receipt) if worker_pr_matches(step, target, &receipt) == WorkerPrMatch::Current => {
                receipts.current.push((path, receipt));
            }
            Ok(_) => {}
            Err(error) => {
                receipts
                    .unreadable
                    .get_or_insert_with(|| (path, error.to_string()));
            }
        }
    }
    receipts
}

pub(crate) fn worker_pr_advance(
    target: &str,
    step: &Step,
    pr: Option<&str>,
    head: Option<&str>,
) -> [Arg; 9] {
    let repo = if step.worktree.is_empty() || step.worktree.contains(char::is_control) {
        Input::Checkout.into()
    } else {
        (&step.worktree).into()
    };
    [
        "advance".into(),
        target.into(),
        "pr-open".into(),
        "--pr".into(),
        pr.map_or_else(|| Input::Pr.into(), Arg::from),
        "--sha".into(),
        head.map_or_else(|| Input::Revision.into(), Arg::from),
        "--repo".into(),
        repo,
    ]
}

pub(crate) fn awaits_worker_pr(root: &Path, target: &str, step: &Step) -> bool {
    step.track.state == Phase::Launched
        && step.track.evidence.pr.is_none()
        && step.parts.is_empty()
        && dispatch_intent(root, target).is_some()
}

pub(crate) fn check_coordinator(full: &str, coordinator: &str) -> Option<Violation> {
    (coordinator.trim().is_empty() || coordinator.contains(['\n', '\r']))
        .then(|| Violation::new(full, "attempt-claim", "--coordinator is one non-empty line"))
}

/// Past the deadline; a deadline cm cannot read counts as past.
pub(crate) fn expired(attempt: &Attempt, now: Timestamp) -> bool {
    attempt.deadline.as_deref().is_some_and(|deadline| {
        crate::plan::instant(deadline).is_none_or(|deadline| now >= deadline)
    })
}

/// What a coordinator holding only the committed state does next, as `(code, instruction)`.
pub fn plan(attempt: &Attempt, now: Timestamp) -> (&'static str, String) {
    if let Some(ended) = &attempt.ended {
        return ("ended", format!("ended {} at {}", ended.outcome, ended.at));
    }
    if let Some(action) = pending_index(attempt).map(|index| &attempt.actions[index]) {
        if let Some(request) = &action.request {
            return (
                "unknown",
                format!(
                    "{} began at {} under generation {} with request {request}; reconcile it before retrying",
                    action.kind, action.began, action.generation
                ),
            );
        }
        return (
            "unknown",
            format!(
                "{} began at {} under generation {} and returned no id: the outcome is unknown; never dispatch again, find it in the runtime, then `cm attempt <step> end unknown` or record its id",
                action.kind, action.began, action.generation
            ),
        );
    }
    if expired(attempt, now) {
        let admitted: Vec<_> = attempt
            .actions
            .iter()
            .rev()
            .filter(|action| !launch_metadata(&action.kind) && action.rejection.is_none())
            .filter_map(|action| {
                action.id.as_ref().map(|id| {
                    if action.kind == "cancel" {
                        format!("inspect recorded cancellation {id}")
                    } else {
                        format!("cancel {} {id}", action.kind)
                    }
                })
            })
            .collect();
        let cancel = if admitted.is_empty() {
            "nothing was admitted to cancel".to_owned()
        } else {
            format!("inspect the recorded work and {}", admitted.join("; "))
        };
        return (
            "expired",
            format!(
                "the cap ended at {}: {cancel}, retrieve its partial results and `cm attempt <step> end partial --evidence <file>`",
                attempt.deadline.as_deref().unwrap_or_default()
            ),
        );
    }
    match attempt
        .actions
        .iter()
        .rev()
        .find(|action| !launch_metadata(&action.kind) && action.rejection.is_none())
    {
        None => (
            "dispatch",
            "nothing reached the runtime: `cm attempt <step> begin <kind>`, then dispatch"
                .to_owned(),
        ),
        Some(action) => (
            "resume",
            format!(
                "resume {} {}; record each new id before the next external action",
                action.kind,
                action.id.as_deref().unwrap_or_default()
            ),
        ),
    }
}

pub fn attempt(
    host: &dyn Host,
    root: &Path,
    target: &Target,
    claim: Option<&str>,
    act: &Act,
) -> Result<Outcome> {
    attempt_with_dispatch(host, root, target, claim, act, DispatchOptions::default())
}

pub(crate) fn attempt_with_dispatch(
    host: &dyn Host,
    root: &Path,
    target: &Target,
    claim: Option<&str>,
    act: &Act,
    dispatch: DispatchOptions<'_>,
) -> Result<Outcome> {
    let full = format!(
        "{}/{}",
        target.unit,
        target.step.as_deref().unwrap_or_default()
    );
    let rate_limit = match act {
        Act::End { .. } => host.github_rate_limit(),
        _ => None,
    };
    let state_lock = lock(root)?;
    let campaign = store::load_campaign(root)?;
    let mut violations = Vec::new();
    if !matches!(act, Act::Status) {
        violations.extend(journal::check(root, &campaign));
        violations.extend(closed(root, &campaign));
    }
    if matches!(
        act,
        Act::Restart {
            lane: Lane::Mac,
            ..
        }
    ) {
        violations.push(crate::plan::mac_dispatch_refusal(&full));
        return Ok(Outcome::refused(violations));
    }
    let dir = root.join(&target.unit);
    let mut unit = if store::is_unit(&dir) {
        store::load_unit(&dir)?
    } else {
        violations.push(Violation::new(
            &target.unit,
            "unit-missing",
            "no unit state",
        ));
        return Ok(Outcome::refused(violations));
    };
    let step_name = target.step.clone().unwrap_or_default();
    let step = unit.steps.get(&step_name);
    if matches!(act, Act::Restart { .. }) && step.is_some_and(|step| step.lane == Some(Lane::Mac)) {
        violations.push(crate::plan::mac_dispatch_refusal(&full));
        return Ok(Outcome::refused(violations));
    }
    let Some(mut attempt) = step.and_then(|step| step.attempt.clone()) else {
        violations.push(Violation::new(
            &full,
            "attempt-missing",
            "no remote attempt is recorded; `cm launch` a remote-lane step first",
        ));
        return Ok(Outcome::refused(violations));
    };
    let now = host.now();
    let at = instant(now);
    // A stale value is printed by `cm next --act` alone; it never refuses.
    let capped = (attempt.lane.or(step.and_then(|step| step.lane)) == Some(Lane::ClaudeCloud)
        && step.is_some_and(|step| crate::plan::active_attempt(step).is_some())
        && crate::limits::TurnCommands::read(root)
            .for_lane(Lane::ClaudeCloud)
            .is_some())
    .then_some(attempt.observed_context.as_ref())
    .flatten()
    .filter(|context| context.fresh() && context.over_cap());
    let word = crate::commands::shell_word(&full);
    let fenced = |given: &str| {
        Violation::refuse_printed(
            &full,
            "attempt-fenced",
            format!(
                "`{given}` is fenced: {} holds attempt {} (generation {}, {}, claimed at {})",
                attempt.claim,
                attempt.id,
                attempt.generation,
                attempt.coordinator,
                attempt.claimed_at
            ),
            host.prefix().map(|prefix| {
                let mut args = vec![
                    "attempt".into(),
                    (&full).into(),
                    "claim".into(),
                    "--expect".into(),
                    attempt.generation.to_string().into(),
                ];
                if coordinator_label(&None).is_none() {
                    args.extend(["--coordinator".into(), "<coordinator>".into()]);
                }
                Next::run(outcome::cm(prefix, args))
            }),
        )
    };
    if let Some(generation) = dispatch.generation
        && generation != attempt.generation
    {
        return Ok(Outcome::refused(vec![fenced(&format!(
            "generation {generation}"
        ))]));
    }
    if let Act::Record { kind, id } = act
        && kind == "worker-pr"
    {
        let step = step.expect("an attempt has a step");
        let receipt = match serde_json::from_str::<WorkerPr>(id) {
            Ok(receipt) => receipt,
            Err(error) => {
                violations.push(Violation::new(
                    &full,
                    "worker-pr-receipt",
                    error.to_string(),
                ));
                return Ok(Outcome::refused(violations));
            }
        };
        if receipt.generation != attempt.generation {
            violations.push(fenced(&format!("generation {}", receipt.generation)));
        } else if let Some(claim) = claim.filter(|claim| *claim != attempt.claim) {
            violations.push(fenced(claim));
        } else if claim.is_none_or(str::is_empty) {
            violations.push(Violation::new(
                &full,
                "attempt-fenced",
                "pass the current --claim",
            ));
        }
        let reread = |reason| {
            Violation::refuse_printed(
                &full,
                "worker-pr-receipt",
                reason,
                host.prefix().map(|prefix| {
                    Next::run(outcome::cm(
                        prefix,
                        ["next".into(), "--act".into(), (&full).into()],
                    ))
                }),
            )
        };
        let identity = worker_pr_matches(step, &full, &receipt);
        if identity == WorkerPrMatch::Unmatched {
            violations.push(reread(
                "receipt does not match the current attempt's request, thread and turn",
            ));
        }
        if !crate::commands::is_pr_url(&receipt.pr)
            || !crate::evidence::exact_sha(&receipt.head)
            || !receipt_id(&receipt.head_ref)
        {
            violations.push(reread(
                "receipt needs a GitHub PR URL, full commit SHA and head branch",
            ));
        }
        let attached = step
            .track
            .evidence
            .pr
            .as_deref()
            .is_some_and(|pr| pr.eq_ignore_ascii_case(&receipt.pr));
        if dispatch_intent(root, &full).is_none()
            || (!attached
                && (!awaits_worker_pr(root, &full, step)
                    || step
                        .track
                        .check(
                            &Phase::PrOpen,
                            step.finish(Release::of_target(&full).is_some()),
                        )
                        .is_err()))
        {
            violations.push(reread("step does not owe an attachment from this worker"));
        }
        if !violations.is_empty() {
            return Ok(Outcome::refused(violations));
        }
        let evidence = store::relative(root, &receipt.path(root));
        let conflict = || {
            Outcome::refused(vec![Violation::refuse_printed(
                &full,
                "worker-pr-receipt",
                format!(
                    "conflicting receipt at {evidence}. Verify the PR and head before attaching by hand"
                ),
                host.prefix().map(|prefix| {
                    Next::run(outcome::cm(
                        prefix,
                        worker_pr_advance(&full, step, Some(&receipt.pr), None),
                    ))
                }),
            )])
        };
        match receipt.recorded(root)? {
            WorkerPrSlot::Duplicate => return Ok(Outcome::default()),
            WorkerPrSlot::Conflict => return Ok(conflict()),
            WorkerPrSlot::Empty => {}
        }
        if identity == WorkerPrMatch::EarlierTurn {
            return Ok(Outcome::refused(vec![reread(
                "receipt belongs to a superseded turn",
            )]));
        }
        if !attached && !receipt.persist(root)? {
            return Ok(conflict());
        }
        drop(state_lock);
        let forge = crate::forge::Gh::default();
        let mut reads = crate::sync::WorkerPrReads::new(Some(&forge));
        match crate::sync::verify_worker_pr(root, &full, step, &receipt, &mut reads) {
            Ok(()) => {}
            Err(issue) => {
                let mut outcome = Outcome::refused(vec![Violation::refuse_printed(
                    &full,
                    "worker-pr-receipt",
                    format!(
                        "worker PR receipt {evidence} at {} could not be verified ({issue})",
                        receipt.head
                    ),
                    host.prefix().map(|prefix| {
                        if attached {
                            Next::run(outcome::cm(prefix, ["sync".into()]))
                        } else {
                            Next::run(outcome::cm(
                                prefix,
                                ["next".into(), "--act".into(), (&full).into()],
                            ))
                        }
                    }),
                )]);
                if !attached {
                    outcome.field("evidence", evidence);
                }
                return Ok(outcome);
            }
        }
        let mut outcome = Outcome::default();
        if !attached {
            outcome.line(format!("worker PR receipt recorded at {evidence}"));
            outcome.field("evidence", evidence);
        }
        return Ok(outcome);
    }
    let pending_index = pending_index(&attempt);
    let pending = pending_index.map(|index| &attempt.actions[index]);
    let unresolved_dispatch = pending.is_some_and(|action| action.request.is_some());
    let intent = dispatch_intent(root, &full);
    let recovery = dispatch_recovery(&attempt, intent, now);
    let mut record_at = None;
    let mut turn_at = None;
    let mut request = None;
    let mut rejection = None;
    let mut reported = None;
    let ended = attempt.ended.is_some();
    let title = match act {
        Act::Status => None,
        Act::Restart { lane, .. } => {
            if unresolved_dispatch {
                violations.push(Violation::new(
                    &full,
                    "attempt-unknown",
                    "reconcile the pending dispatch before restarting",
                ));
            } else if attempt
                .ended
                .as_ref()
                .is_none_or(|end| end.outcome != AttemptOutcome::Unknown)
            {
                violations.push(Violation::new(
                    &full,
                    "attempt-restart",
                    "only `end unknown` permits restart",
                ));
            }
            if expired(&attempt, now) {
                violations.push(Violation::new(
                    &full,
                    "attempt-deadline",
                    plan(&attempt, now).1,
                ));
            }
            let launches = unit.steps[&step_name].launches + 1;
            Some(format!(
                "relaned {} → {full}#{launches} ({lane})",
                attempt.id
            ))
        }
        Act::Claim {
            coordinator,
            expect,
        } => {
            if *expect != attempt.generation {
                violations.push(fenced(&format!("generation {expect}")));
            }
            violations.extend(check_coordinator(&full, coordinator));
            Some(format!(
                "claim {} for generation {} ({coordinator})",
                attempt.id,
                attempt.generation + 1
            ))
        }
        Act::Begin { kind } => {
            let undispatched = matches!(&recovery,
                Some(DispatchRecovery::Undispatched(expected)) if expected.kind() == kind);
            if (dispatch.generation.is_some() || dispatch.job)
                && (!step.is_some_and(|step| step.track.state == Phase::Launched)
                    || !(undispatched
                        || (dispatch.job
                            && kind == "thread"
                            && intent.is_none()
                            && attempt.actions.is_empty())))
            {
                violations.push(Violation::new(
                    &full,
                    "attempt-dispatch-state",
                    "the step no longer owes this dispatch",
                ));
            }
            if dispatch.job && kind != "thread" {
                violations.push(Violation::new(
                    &full,
                    "attempt-kind",
                    "--job begins a compound thread and turn dispatch",
                ));
            }
            if pending.is_some() {
                violations.push(Violation::new(
                    &full,
                    "attempt-unknown",
                    plan(&attempt, now).1,
                ));
            } else if let Some(DispatchRecovery::Unreconciled(action)) = &recovery
                && action.kind == *kind
            {
                violations.push(Violation::new(
                    &full,
                    "attempt-unknown",
                    "reconcile the original dispatch before beginning it again",
                ));
            }
            if !is_name(kind) {
                violations.push(Violation::new(
                    &full,
                    "attempt-kind",
                    format!("`{kind}` is not a name such as thread, turn, session or cancel"),
                ));
            }
            if kind != "cancel" && expired(&attempt, now) {
                violations.push(Violation::new(
                    &full,
                    "attempt-deadline",
                    plan(&attempt, now).1,
                ));
            }
            if kind == "turn"
                && let Some(context) = capped.filter(|_| current_context(&attempt).is_some())
            {
                violations.push(Violation::new(
                    &full,
                    "attempt-context-over",
                    format!(
                        "{}: never resume it; {FRESH_SESSION}: `cm attempt {word} begin session`, create the session, then `cm attempt {word} record session '<fresh-session>'`",
                        over_cap(context)
                    ),
                ));
            }
            if violations.is_empty() && matches!(kind.as_str(), "thread" | "turn" | "session") {
                request = Some(new_request()?);
            }
            Some(format!(
                "{} begins {kind} (generation {}){}",
                attempt.id,
                attempt.generation,
                request
                    .as_ref()
                    .map_or_else(String::new, |id| format!(" request {id}")),
            ))
        }
        Act::Record { kind, id } => {
            if let Some(request) = dispatch.request {
                record_at = attempt.actions.iter().rposition(|action| {
                    action.kind == *kind && action.request.as_deref() == Some(request)
                });
                if let Some(index) = record_at {
                    let action = &attempt.actions[index];
                    if action.rejection.is_some() || action.id.as_ref().is_some_and(|old| old != id)
                    {
                        violations.push(Violation::new(
                            &full,
                            "attempt-receipt-conflict",
                            format!("request {request} already has a different {kind} receipt"),
                        ));
                    }
                    if let Some(turn) = dispatch.turn {
                        turn_at = attempt.actions.iter().position(|action| {
                            action.kind == "turn" && action.request.as_deref() == Some(request)
                        });
                        let compound = kind == "thread" && (action.job || turn_at.is_some());
                        if !compound || !receipt_id(turn) {
                            violations.push(Violation::new(
                                &full,
                                "attempt-record",
                                "--turn requires a compound thread receipt and a one-word turn id",
                            ));
                        }
                        if let Some(turn_at) = turn_at
                            && (attempt.actions[turn_at].rejection.is_some()
                                || attempt.actions[turn_at]
                                    .id
                                    .as_deref()
                                    .is_some_and(|old| old != turn))
                        {
                            violations.push(Violation::new(
                                &full,
                                "attempt-receipt-conflict",
                                format!("request {request} already has a different turn receipt"),
                            ));
                        }
                    }
                } else {
                    violations.push(Violation::new(
                        &full,
                        "attempt-record",
                        format!("no {kind} began with request {request}"),
                    ));
                }
            } else if let Some(action) =
                pending.filter(|action| action.kind == *kind && (action.job || intent.is_some()))
                && let Some(request) = &action.request
            {
                violations.push(Violation::new(
                    &full,
                    "attempt-record",
                    format!("this {kind} receipt needs --request {request}"),
                ));
            } else {
                match pending {
                    None if attempt.actions.last().is_some_and(|action| {
                        action.kind == *kind
                            && (action.request.is_none() || (!action.job && intent.is_none()))
                            && action.id.as_ref() == Some(id)
                    }) =>
                    {
                        record_at = attempt.actions.len().checked_sub(1);
                    }
                    None if claim != Some(attempt.claim.as_str()) => {
                        violations.push(Violation::refuse_printed(
                            &full,
                            "attempt-record",
                            format!("no {kind} has begun without an id; its begin comes first"),
                            host.prefix().map(|prefix| {
                                Next::run(outcome::cm(prefix, ["attempt".into(), (&full).into()]))
                            }),
                        ))
                    }
                    None => {
                        let mut begin = vec!["attempt".into(), (&full).into(), "begin".into()];
                        if kind.starts_with('-') {
                            begin.extend(outcome::option("--claim", &attempt.claim));
                            begin.extend(outcome::last(kind));
                        } else {
                            begin.push(kind.into());
                            begin.extend(outcome::option("--claim", &attempt.claim));
                        }
                        violations.push(Violation::refuse_printed(
                            &full,
                            "attempt-record",
                            format!("no {kind} has begun without an id; its begin comes first"),
                            host.prefix()
                                .map(|prefix| Next::run(outcome::cm(prefix, begin))),
                        ))
                    }
                    Some(action) if action.kind != *kind => {
                        violations.push(Violation::refuse_printed(
                            &full,
                            "attempt-record",
                            format!(
                                "{} began at {} and has no id yet, so no {kind} can be recorded",
                                action.kind, action.began
                            ),
                            host.prefix().map(|prefix| {
                                Next::run(outcome::cm(prefix, ["attempt".into(), (&full).into()]))
                            }),
                        ))
                    }
                    Some(_) => record_at = pending_index,
                }
            }
            if !receipt_id(id) {
                violations.push(Violation::new(&full, "attempt-record", "an id is one word"));
            }
            if matches!(kind.as_str(), "thread" | "session")
                && let Some(context) =
                    capped.filter(|context| session_label(&context.session) == session_label(id))
            {
                violations.push(Violation::new(
                    &full,
                    "attempt-context-over",
                    format!(
                        "{}: never resume it; {FRESH_SESSION}, then `cm attempt {word} record {kind} '<fresh-session>'`",
                        over_cap(context)
                    ),
                ));
            }
            let duplicate = record_at
                .is_some_and(|index| attempt.actions[index].id.as_ref() == Some(id))
                && dispatch.turn.is_none_or(|turn| {
                    turn_at.is_some_and(|index| attempt.actions[index].id.as_deref() == Some(turn))
                });
            (!duplicate).then(|| {
                format!(
                    "{} {kind} {id} (generation {})",
                    attempt.id, attempt.generation
                )
            })
        }
        Act::Reject {
            kind,
            request,
            receipt,
        } => {
            let receipt = serde_json::from_str(receipt).unwrap_or(serde_json::Value::Null);
            let thread = recorded_id(&attempt, "thread");
            rejection = crate::tick::exec::codex_dispatch::verified_rejection(
                &receipt, kind, request, thread,
            )
            .map(str::to_owned);
            if !pending.is_some_and(|action| {
                action.kind == *kind && action.request.as_deref() == Some(request)
            }) || rejection.is_none()
            {
                violations.push(Violation::new(
                    &full,
                    "attempt-reject",
                    "a verified runtime rejection must match the pending dispatch request",
                ));
            }
            rejection
                .as_ref()
                .map(|reason| format!("{} {kind} request {request} rejected: {reason}", attempt.id))
        }
        Act::End {
            outcome,
            at: reported_at,
            ..
        } => {
            if let Some(text) = reported_at {
                match reported_end_at(text, &attempt, now) {
                    Ok(end) => reported = Some(end),
                    Err(reason) => violations.push(Violation::new(&full, "attempt-end-at", reason)),
                }
            }
            if unresolved_dispatch {
                violations.push(Violation::new(
                    &full,
                    "attempt-unknown",
                    plan(&attempt, now).1,
                ));
            } else if let Some(action) = pending.filter(|_| *outcome != AttemptOutcome::Unknown) {
                violations.push(Violation::new(
                    &full,
                    "attempt-unknown",
                    format!(
                        "{} began at {} and returned no id, so nobody knows whether it ran: only `end unknown` closes this attempt",
                        action.kind, action.began
                    ),
                ));
            }
            Some(format!("end {}: {outcome}", attempt.id))
        }
    };
    if !matches!(act, Act::Status | Act::Claim { .. }) {
        match claim {
            Some(given) if given == attempt.claim && !attempt.claim.is_empty() => {}
            Some(given) => violations.push(fenced(given)),
            None => violations.push(Violation::new(
                &full,
                "attempt-fenced",
                "pass --claim, the token `cm launch` or `cm attempt claim` printed",
            )),
        }
    }
    if ended && !matches!(act, Act::Status | Act::Restart { .. }) {
        violations.push(Violation::new(
            &full,
            "attempt-ended",
            plan(&attempt, now).1,
        ));
    }
    let mut evidence = None;
    if let Act::End { file, .. } | Act::Restart { file, .. } = act {
        match (file, act) {
            (Some(file), _) => match CampaignFile::resolve(root, file) {
                Ok(found) => evidence = Some(found),
                Err(error) => {
                    violations.push(Violation::new(&full, "evidence-file", error.to_string()))
                }
            },
            (
                None,
                Act::End {
                    outcome: AttemptOutcome::Partial,
                    ..
                },
            ) => violations.push(Violation::new(
                &full,
                "evidence-missing",
                "a partial attempt keeps its partial results: pass --evidence <file>",
            )),
            (None, _) => {}
        }
    }
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let begun_request = request.clone();
    match act {
        Act::Status => {}
        Act::Restart { lane, .. } => {
            attempt.ended = Some(Ended {
                at: at.clone(),
                reported: None,
                outcome: AttemptOutcome::Relaned,
                evidence: evidence
                    .clone()
                    .or_else(|| attempt.ended.as_ref().and_then(|end| end.evidence.clone())),
            });
            let step = unit.steps.get_mut(&step_name).expect("attempt has a step");
            step.attempt_history.push(attempt.clone());
            step.launches += 1;
            if step.track.state == crate::state::Phase::Launched {
                step.track.since.clone_from(&at);
            }
            attempt.id = format!("{full}#{}", step.launches);
            attempt.lane = Some(*lane);
            attempt.actions.clear();
            attempt.observed_turn = None;
            attempt.observed_context = None;
            attempt.ended = None;
        }
        Act::Claim { coordinator, .. } => {
            attempt.generation += 1;
            attempt.coordinator.clone_from(coordinator);
            attempt.claimed_at.clone_from(&at);
            attempt.mint(now);
        }
        Act::Begin { kind } => attempt.actions.push(External {
            kind: kind.clone(),
            began: at.clone(),
            generation: attempt.generation,
            id: None,
            recorded: None,
            request,
            rejection: None,
            job: dispatch.job || (kind == "thread" && intent == Some(Dispatch::Job)),
        }),
        Act::Record { kind, id } if title.is_some() => {
            let index = record_at.expect("a validated receipt has a matching action");
            let action = &mut attempt.actions[index];
            let first = action.id.replace(id.clone()).is_none();
            if first {
                action.recorded = Some(at.clone());
            }
            if first && kind == "thread" && action.job {
                let turn = External {
                    kind: "turn".to_owned(),
                    id: dispatch.turn.map(str::to_owned),
                    recorded: dispatch.turn.map(|_| at.clone()),
                    ..action.clone()
                };
                attempt.actions.insert(index + 1, turn);
            } else if let (Some(index), Some(turn)) = (turn_at, dispatch.turn) {
                let action = &mut attempt.actions[index];
                if action.id.replace(turn.to_owned()).is_none() {
                    action.recorded = Some(at.clone());
                }
            }
        }
        Act::Record { .. } => {}
        Act::Reject { .. } => {
            let index = pending_index.expect("a validated rejection has a pending action");
            attempt.actions[index].rejection = rejection;
        }
        Act::End { outcome, .. } => {
            attempt.ended = Some(Ended {
                at: at.clone(),
                reported,
                outcome: *outcome,
                evidence: evidence.clone(),
            })
        }
    }
    let mut outcome = Outcome::default();
    if let Some(title) = title {
        if let Some(step) = unit.steps.get_mut(&step_name) {
            step.attempt = Some(attempt.clone());
        }
        write_unit(&dir, &unit)?;
        let mut body = format!(
            "- generation: {}\n- evidence: {}\n",
            attempt.generation,
            evidence
                .as_ref()
                .map_or("—".to_owned(), ToString::to_string)
        );
        if let Some(line) = &rate_limit {
            body.push_str(&format!("- {line}\n"));
        }
        let stamp = stamp(now);
        let heading = journal::heading(&stamp, &format!("attempt {full}: {title}"));
        journal::append(
            root,
            &journal::entry(
                &stamp,
                &format!("attempt {full}: {title}"),
                if matches!(
                    act,
                    Act::Begin { .. } | Act::Record { .. } | Act::Restart { .. }
                ) {
                    None
                } else {
                    Some(&body)
                },
            ),
        )?;
        outcome.field("journal", heading);
    }
    let (code, next) = plan(&attempt, now);
    outcome.line(format!("{}: claim {}; {next}", attempt.id, attempt.claim));
    if let Some(line) = rate_limit {
        outcome.line(line);
    }
    outcome.field("claim", attempt.claim.clone());
    outcome.field("target", full);
    outcome.field("plan", code);
    outcome.field("next", next);
    outcome.field("attempt", serde_json::to_value(&attempt)?);
    if let Some(request) = begun_request {
        outcome.line(format!("dispatch request {request}"));
        outcome.field("dispatch_request", request);
    }
    Ok(outcome)
}

pub const LANE_DRIVERS: &str = "lane-drivers.json";

// Unknown fields are refused, not dropped on the next write: a newer cm may have written a
// registry this one cannot apply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drivers {
    #[serde(default)]
    pub drivers: BTreeMap<String, Driver>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Driver {
    pub session: String,
    pub units: Vec<String>,
    pub at: String,
    pub by: String,
}

fn drivers_path(root: &Path) -> PathBuf {
    root.join(CM_DIR).join(LANE_DRIVERS)
}

pub fn covers(prefix: &str, target: &str) -> bool {
    target
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

impl Drivers {
    pub fn read(root: &Path) -> std::result::Result<Self, Violation> {
        let path = drivers_path(root);
        if !path.exists() {
            return Ok(Self::default());
        }
        store::read_json(&path).map_err(|error| {
            Violation::new(
                registry_path(),
                "lane-drivers-unreadable",
                format!(
                    "{error:#}; if a newer cm wrote it, upgrade cm; otherwise restore it with `git checkout HEAD -- {}`, or delete it if it was never committed, then `cm lane driver list` and `cm lane driver add` any driver it lacks",
                    registry_path()
                ),
            )
        })
    }

    pub fn driving(&self, session: &str, target: &str) -> Option<&str> {
        // An explicit `--coordinator` is stored as given, and a hand-merged registry entry is
        // read as written, so either side may carry the `cse_` form.
        let session = session_label(session);
        self.drivers
            .iter()
            .find(|(_, driver)| {
                session_label(&driver.session) == session
                    && driver.units.iter().any(|unit| covers(unit, target))
            })
            .map(|(lane, _)| lane.as_str())
    }

    fn lane_of(&self, session: &str) -> Option<&str> {
        self.drivers
            .iter()
            .find(|(_, driver)| session_label(&driver.session) == session)
            .map(|(lane, _)| lane.as_str())
    }
}

fn unit_prefix(text: &str) -> Option<String> {
    let parts: Vec<&str> = text.trim_matches('/').split('/').collect();
    (parts.len() <= 3
        && is_subcampaign_name(parts[0])
        && parts[1..].iter().all(|part| is_name(part)))
    .then(|| parts.join("/"))
}

fn registry_path() -> String {
    format!("{CM_DIR}/{LANE_DRIVERS}")
}

fn check_lane(lane: &str, out: &mut Vec<Violation>) {
    if !is_name(lane) {
        out.push(Violation::new(
            registry_path(),
            "lane-driver-lane",
            format!(
                "`{lane}` is not a lane name: pass the <name> of LANE-<name>.md, in letters, digits, `.`, `_` and `-`"
            ),
        ));
    }
}

fn check_registrar(by: &str, out: &mut Vec<Violation>) {
    if by.trim().is_empty() || by.contains(['\n', '\r']) {
        out.push(Violation::new(
            registry_path(),
            "lane-driver-registrar",
            "--coordinator is one non-empty line: pass the label of the coordinator's session",
        ));
    }
}

// Journal first, so no registry write goes unjournaled.
fn journal_then_write(
    root: &Path,
    at: &str,
    title: &str,
    body: &str,
    drivers: &Drivers,
) -> std::result::Result<String, Violation> {
    let journal = crate::ledger::journal_line(root, at, title, body).map_err(|error| {
        Violation::new(
            store::JOURNAL,
            "lane-driver-journal-write",
            format!(
                "`{title}` changed nothing: its journal entry failed ({error:#}), so the registry is as it was; re-run the same command once JOURNAL.md is writable"
            ),
        )
    })?;
    std::fs::create_dir_all(root.join(CM_DIR))
        .map_err(anyhow::Error::from)
        .and_then(|()| store::write_json(&drivers_path(root), drivers))
        .map_err(|error| {
            Violation::new(
                registry_path(),
                "lane-driver-write",
                format!(
                    "`{title}` is journaled ({journal}), but writing {} failed ({error:#}), so the registry is as it was; re-run the same command, which journals it again",
                    registry_path()
                ),
            )
        })?;
    Ok(journal)
}

fn units_line(units: &[String]) -> String {
    units.join(", ")
}

pub fn driver_add(
    host: &dyn Host,
    root: &Path,
    lane: &str,
    session: &str,
    units: &[String],
    by: &str,
) -> Result<Outcome> {
    let path = registry_path();
    let session = session_label(session);
    let session = session.as_str();
    let by = session_label(by.trim());
    let by = by.as_str();
    let mut violations = Vec::new();
    check_lane(lane, &mut violations);
    if !is_name(session) {
        violations.push(Violation::new(
            &path,
            "lane-driver-session",
            format!(
                "`{session}` is not a session label: pass --session <label>, the driver's session as its claims record it (such as session_01…), in letters, digits, `.`, `_` and `-`"
            ),
        ));
    }
    if units.is_empty() {
        violations.push(Violation::new(
            &path,
            "lane-driver-units",
            "no unit is given: pass --unit <NN-name>[/<unit>[/<step>]] once for each unit the driver claims",
        ));
    }
    let mut prefixes = Vec::new();
    for unit in units {
        match unit_prefix(unit) {
            Some(prefix) => prefixes.push(prefix),
            None => violations.push(Violation::new(
                &path,
                "lane-driver-units",
                format!(
                    "`{unit}` is not <NN-name>[/<unit>[/<step>]]: pass --unit with a subcampaign, unit or step the driver claims"
                ),
            )),
        }
    }
    prefixes.sort();
    prefixes.dedup();
    check_registrar(by, &mut violations);
    if by == session {
        violations.push(Violation::new(
            &path,
            "lane-driver-registrar",
            format!(
                "`{session}` is the session registering it: a driver never registers itself; the coordinator runs `cm lane driver add`"
            ),
        ));
    }
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let (_lock, mut violations) = crate::ledger::guard(root)?;
    let mut drivers = match Drivers::read(root) {
        Ok(drivers) => drivers,
        Err(violation) => {
            violations.push(violation);
            return Ok(Outcome::refused(violations));
        }
    };
    if let Some(driven) = drivers.lane_of(by) {
        violations.push(Violation::new(
            &path,
            "lane-driver-registrar",
            format!(
                "`{by}` is registered as the driver of lane `{driven}`, and only the coordinator registers a driver: if this session is the coordinator now, `cm lane driver remove {driven}` first; otherwise run `cm lane driver add` from the coordinator's session"
            ),
        ));
    }
    let replaced = drivers.drivers.get(lane).cloned();
    if replaced
        .as_ref()
        .is_some_and(|driver| driver.session == session && driver.units == prefixes)
    {
        violations.push(Violation::new(
            &path,
            "lane-driver-unchanged",
            format!(
                "lane `{lane}` already has driver `{session}` for {}; `cm lane driver list` shows it",
                units_line(&prefixes)
            ),
        ));
    }
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let now = host.now();
    let driver = Driver {
        session: session.to_owned(),
        units: prefixes,
        at: instant(now),
        by: by.to_owned(),
    };
    drivers.drivers.insert(lane.to_owned(), driver.clone());
    let units = crate::plan::load_units(root)?;
    let undeclared: Vec<&String> = driver
        .units
        .iter()
        .filter(|prefix| {
            !units.iter().any(|(unit, state)| {
                covers(prefix, unit)
                    || state
                        .steps
                        .keys()
                        .any(|step| covers(prefix, &format!("{unit}/{step}")))
            })
        })
        .collect();
    let mut body = format!(
        "- session: {session}\n- units: {}\n- registered by: {by}\n",
        units_line(&driver.units)
    );
    let mut line = format!(
        "lane {lane}: driver {session} for {}",
        units_line(&driver.units)
    );
    if let Some(old) = &replaced {
        body.push_str(&format!(
            "- replaces: {} for {}\n",
            old.session,
            units_line(&old.units)
        ));
        line.push_str(&format!("; replaces {}", old.session));
    }
    let journal = match journal_then_write(
        root,
        &stamp(now),
        &format!("lane driver add {lane}: {session}"),
        &body,
        &drivers,
    ) {
        Ok(journal) => journal,
        Err(violation) => return Ok(Outcome::refused(vec![violation])),
    };
    let mut outcome = Outcome::default();
    outcome.line(line);
    for prefix in &undeclared {
        outcome.line(format!(
            "warning: no declared unit or step is under {prefix} yet; it covers steps declared there later"
        ));
    }
    outcome.field("undeclared", serde_json::to_value(&undeclared)?);
    outcome.field("lane", lane);
    outcome.field("driver", serde_json::to_value(&driver)?);
    outcome.field("replaced", serde_json::to_value(&replaced)?);
    outcome.field("journal", journal);
    Ok(outcome)
}

pub fn driver_remove(host: &dyn Host, root: &Path, lane: &str, by: &str) -> Result<Outcome> {
    let path = registry_path();
    let by = session_label(by.trim());
    let by = by.as_str();
    let mut violations = Vec::new();
    check_lane(lane, &mut violations);
    check_registrar(by, &mut violations);
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let (_lock, mut violations) = crate::ledger::guard(root)?;
    let mut drivers = match Drivers::read(root) {
        Ok(drivers) => drivers,
        Err(violation) => {
            violations.push(violation);
            return Ok(Outcome::refused(violations));
        }
    };
    let Some(driver) = drivers.drivers.remove(lane) else {
        let registered = if drivers.drivers.is_empty() {
            "none is registered".to_owned()
        } else {
            format!(
                "registered: {}",
                drivers
                    .drivers
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        violations.push(Violation::new(
            &path,
            "lane-driver-unknown",
            format!(
                "lane `{lane}` has no registered driver ({registered}); `cm lane driver list` shows them"
            ),
        ));
        return Ok(Outcome::refused(violations));
    };
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let at = stamp(host.now());
    let journal = match journal_then_write(
        root,
        &at,
        &format!("lane driver remove {lane}: {}", driver.session),
        &format!(
            "- units: {}\n- removed by: {by}\n",
            units_line(&driver.units)
        ),
        &drivers,
    ) {
        Ok(journal) => journal,
        Err(violation) => return Ok(Outcome::refused(vec![violation])),
    };
    let mut outcome = Outcome::default();
    outcome.line(format!(
        "lane {lane}: removed driver {} for {}",
        driver.session,
        units_line(&driver.units)
    ));
    outcome.field("lane", lane);
    outcome.field("driver", serde_json::to_value(&driver)?);
    outcome.field("journal", journal);
    Ok(outcome)
}

pub fn driver_list(root: &Path) -> Result<Outcome> {
    let drivers = match Drivers::read(root) {
        Ok(drivers) => drivers,
        Err(violation) => return Ok(Outcome::refused(vec![violation])),
    };
    let mut outcome = Outcome::default();
    let mut items = Vec::new();
    for (lane, driver) in &drivers.drivers {
        outcome.line(format!(
            "{lane}: {} for {} (registered {} by {})",
            driver.session,
            units_line(&driver.units),
            driver.at,
            driver.by
        ));
        let mut item = serde_json::to_value(driver)?;
        item["lane"] = lane.as_str().into();
        items.push(item);
    }
    if items.is_empty() {
        outcome.line("no lane driver is registered");
    }
    outcome.field("drivers", items);
    Ok(outcome)
}
