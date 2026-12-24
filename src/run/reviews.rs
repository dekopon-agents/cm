//! A start's review warning, derived from the events the pass already read.

use std::collections::{BTreeMap, btree_map::Entry};

use crate::api::types::{EventView, Logged, VerdictWord};
use crate::id::same;

pub(super) struct Warning {
    pub(super) line: String,
    pub(super) noted: bool,
}

enum Review {
    Accepted,
    Fix(usize),
    Compared { previous: usize, latest: usize },
}

pub(super) fn warning(card: &str, events: &[Logged]) -> Option<Warning> {
    let mut round = 0;
    let mut reviews = BTreeMap::new();
    let mut start = 0;
    // The event log is oldest first. The newest verdict decides whether to look back
    // for an earlier fix. Accepts in between contribute no findings.
    for (index, logged) in events.iter().enumerate().rev() {
        match &logged.event {
            Some(EventView::SubmitView(submit))
                if same(&submit.card, card) && submit.result.is_none() =>
            {
                round += 1;
            }
            Some(EventView::VerdictView(verdict)) => {
                // Split from the right because the subject can itself contain tildes.
                // For a bug gate the subject includes the bug suffix, so it cannot
                // match its parent work card.
                let Some((subject, gate)) = verdict
                    .card
                    .rsplit_once('~')
                    .and_then(|(prefix, _)| prefix.rsplit_once('~'))
                else {
                    continue;
                };
                // Neither a preflight nor a check is a review of the change.
                if !same(subject, card) || same(gate, "pre") || same(gate, super::CHECK) {
                    continue;
                }
                if same(gate, super::SHIP) {
                    if verdict.verdict == VerdictWord::Conflict {
                        // The merge starts its own rounds, including their warning notes.
                        start = index + 1;
                        break;
                    }
                    continue;
                }
                match reviews.entry(gate.to_ascii_lowercase()) {
                    Entry::Vacant(entry) => {
                        let review = match verdict.verdict {
                            VerdictWord::Accept => Review::Accepted,
                            VerdictWord::Fix => Review::Fix(verdict.findings.len()),
                            VerdictWord::Conflict => continue,
                        };
                        entry.insert((gate, review));
                    }
                    Entry::Occupied(mut entry) => {
                        let review = &mut entry.get_mut().1;
                        if let (Review::Fix(latest), VerdictWord::Fix) = (&*review, verdict.verdict)
                        {
                            *review = Review::Compared {
                                previous: verdict.findings.len(),
                                latest: *latest,
                            };
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // Work submissions carry no bug remedy. Gate cards do not submit at all.
    if round == 0 {
        return None;
    }
    let counts: Vec<_> = reviews
        .into_values()
        .filter_map(|(gate, review)| match review {
            Review::Compared { previous, latest } if latest >= previous => {
                Some(format!("{gate} {previous}, {latest}"))
            }
            _ => None,
        })
        .collect();
    if counts.is_empty() {
        return None;
    }
    let prefix = format!("round {round} reviews are not narrowing: ");
    // Several reviewers can report within a round. Keep one note even if the
    // current warning has more reviewers than the note already in the log.
    let noted = events[start..].iter().any(|logged| {
        matches!(
            &logged.event,
            Some(EventView::NoteEvent(note)) if same(&note.card, card)
                && note.note.split_once(": ").is_some_and(|(name, text)| {
                    same(name, card) && text.starts_with(&prefix)
                })
        )
    });
    let line = format!("{card}: {prefix}{}", counts.join("; "));
    Some(Warning { line, noted })
}
