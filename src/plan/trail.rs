//! A card's transitions and lane trail in `card show`: what each write changed, and why.

use std::collections::BTreeMap;

use crate::api::types::{
    CardView, CauseView, GateCause, LaneStep, StoodView, TransitionView, VerbWord,
};
use crate::line::utc;
use crate::reason::one_line;

/// The transitions and then the lanes, oldest first as the API gives them, each line after a
/// line break.
pub(super) fn plain(seen: &CardView) -> String {
    let Some(from) = seen.transitions_from else {
        return "\nno transitions recorded yet".to_owned();
    };
    let mut text = format!(
        "\ntransitions, recorded from event {from} (earlier writes are only in the history):"
    );
    if seen.transitions.is_empty() {
        text.push_str(" none");
    }
    let sessions: BTreeMap<_, _> = seen
        .history
        .iter()
        .filter_map(|row| Some((row.seq, row.session.as_deref()?)))
        .collect();
    let session = |seq| sessions.get(&seq).copied();
    for row in &seen.transitions {
        text.push_str(&format!("\n{}", transition(row, session(row.seq))));
    }
    if !seen.lanes.is_empty() {
        text.push_str("\nlanes:");
    }
    for step in &seen.lanes {
        text.push_str(&format!("\n{}", lane(step, session(step.seq))));
    }
    text
}

pub(super) fn actor(name: &str, session: Option<&str>) -> String {
    match session {
        Some(id) => format!("{name} (session {id})"),
        None => name.to_owned(),
    }
}

fn transition(row: &TransitionView, session: Option<&str>) -> String {
    let wrote = write(row.verb, row.card.as_deref());
    let mut text = format!(
        "{} {} {wrote}: {}",
        utc(row.at),
        actor(&row.actor, session),
        stood(row.from.as_ref(), &row.to)
    );
    for moved in &row.counters {
        let (counter, from, to) = (moved.counter, moved.from, moved.to);
        text.push_str(&format!(", {counter} {from}→{to}"));
    }
    if let Some(why) = row.why.as_ref().and_then(cause) {
        text.push_str(&format!(": {why}"));
    }
    text
}

/// The states on each side of a write, with their lanes when the write moved the card.
fn stood(from: Option<&StoodView>, to: &StoodView) -> String {
    match from {
        None => format!("new → {}", to.state),
        Some(from) if from.lane == to.lane => format!("{} → {}", from.state, to.state),
        Some(from) => format!(
            "{} on {} → {} on {}",
            from.state, from.lane, to.state, to.lane
        ),
    }
}

/// Why the card is on the lane: the write's own words, or else the write and its cause.
fn lane(step: &LaneStep, session: Option<&str>) -> String {
    let why = match &step.why {
        Some(CauseView {
            reason: Some(reason),
            gates,
            results,
            cap: None,
        }) if gates.is_empty() && results.is_empty() => one_line(reason),
        why => {
            let wrote = write(step.verb, step.card.as_deref());
            match why.as_ref().and_then(cause) {
                Some(why) => format!("{wrote}: {why}"),
                None => wrote,
            }
        }
    };
    format!(
        "{} {} {}: {why}",
        utc(step.at),
        actor(&step.actor, session),
        step.lane
    )
}

fn write(verb: VerbWord, card: Option<&str>) -> String {
    match card {
        Some(card) => format!("{verb} by {card}"),
        None => verb.to_string(),
    }
}

/// A cause on one line: the reason, each bug card's result, each gate's verdict and the cap
/// reached. `None` when it says nothing.
pub(super) fn cause(why: &CauseView) -> Option<String> {
    let mut parts: Vec<String> = why.reason.iter().map(|text| one_line(text)).collect();
    parts.extend(
        why.results
            .iter()
            .map(|r| format!("{} {}", r.bug, r.result)),
    );
    parts.extend(why.gates.iter().map(gate));
    parts.extend(why.cap.iter().map(|cap| {
        format!(
            "{} reached the cap of {}, {} filed",
            cap.counter, cap.cap, cap.bug
        )
    }));
    (!parts.is_empty()).then(|| parts.join("; "))
}

fn gate(gate: &GateCause) -> String {
    let words: Vec<String> = gate
        .findings
        .iter()
        .map(|finding| format!("[{}] {}", finding.row, one_line(&finding.text)))
        .chain(gate.reason.iter().map(|text| one_line(text)))
        .collect();
    let said = format!("{} {} ({})", gate.gate, gate.verdict, gate.card);
    match words.is_empty() {
        true => said,
        false => format!("{said} {}", words.join(" ")),
    }
}
