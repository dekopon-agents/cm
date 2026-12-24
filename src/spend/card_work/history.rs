//! Attribution and timing from the epoch log. A finished gate or bug can
//! already be absent from the live board when we read it.

use std::collections::BTreeMap;

use crate::api::types::{
    CardLine, EventView, FilingView, FormView, Logged, Receipt, RevisionBody, VerdictWord,
};
use crate::id::same;
use crate::worktree::MERGE;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Preflight,
    Build,
    Review,
    Merge,
    Triage,
}

impl Kind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::Build => "build",
            Self::Review => "review",
            Self::Merge => "merge",
            Self::Triage => "triage",
        }
    }
}

pub(super) struct Claim {
    pub start: u64,
    pub end: Option<u64>,
    pub last_run: Option<(Kind, u64)>,
}

pub(super) struct Submission {
    pub card: String,
    pub pull: Option<String>,
    pub predecessor: Option<String>,
}

enum Subject {
    // An explicit root stops suffix parsing, even if its id contains tildes.
    Root,
    On(String, Kind),
}

#[derive(Default)]
pub(super) struct History {
    subjects: BTreeMap<String, Subject>,
    pub claims: BTreeMap<(String, String), Claim>,
    pub submissions: BTreeMap<String, Submission>,
    pub fixes: Vec<String>,
}

// Strip a single generated suffix, from the right. A gate can itself be on a bug.
fn split(card: &str) -> Option<(&str, &str)> {
    let (prefix, number) = card.rsplit_once('~')?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    prefix.rsplit_once('~')
}

fn gate(name: &str) -> Kind {
    match name {
        "pre" | "preflight" => Kind::Preflight,
        "bug" | "triage" => Kind::Triage,
        // The ship script judges both gates, so a red check is no review's return.
        "check" | "ship" | MERGE => Kind::Merge,
        _ => Kind::Review,
    }
}

impl History {
    pub(super) fn read(board: &[CardLine], events: &[Logged]) -> Self {
        let mut history = Self::default();
        for line in board {
            let card = line.card.to_ascii_lowercase();
            let link = line.subject.as_ref().map_or(Subject::Root, |subject| {
                let lane = line.lane.to_ascii_lowercase();
                let kind = gate(split(&card).map_or(&lane, |(_, gate)| gate));
                Subject::On(subject.to_ascii_lowercase(), kind)
            });
            history.subjects.insert(card, link);
        }
        let mut owners = BTreeMap::new();
        let mut open = BTreeMap::new();
        for row in events {
            match &row.receipt {
                Some(Receipt::Created(created)) => {
                    history
                        .subjects
                        .insert(created.card.to_ascii_lowercase(), Subject::Root);
                }
                Some(Receipt::Filed(filed)) => {
                    if let Some(EventView::FileView(file)) = &row.event {
                        let subject = match &file.filing {
                            FilingView::HandFiling(e) => Some(&e.card),
                            FilingView::StallFiling(e) => Some(&e.card),
                            FilingView::FaultFiling(_) => None,
                        };
                        history.subjects.insert(
                            filed.bug.to_ascii_lowercase(),
                            subject.map_or(Subject::Root, |s| {
                                Subject::On(s.to_ascii_lowercase(), Kind::Triage)
                            }),
                        );
                    }
                }
                Some(Receipt::Asked(ask)) => {
                    history.subjects.insert(
                        ask.bug.to_ascii_lowercase(),
                        Subject::On(ask.card.to_ascii_lowercase(), Kind::Triage),
                    );
                }
                Some(Receipt::Cancelled(cancel)) => {
                    for card in &cancel.cards {
                        history.close(&mut open, card, None, row.at);
                    }
                }
                Some(Receipt::Restored(_)) => {
                    for (card, (_, launch)) in std::mem::take(&mut open) {
                        if let Some(claim) = history.claims.get_mut(&(card, launch)) {
                            claim.end = Some(row.at);
                        }
                    }
                }
                _ => {}
            }
            let (card, generation) = match &row.event {
                Some(EventView::ClaimEvent(event)) => {
                    if let Some(Receipt::ClaimedCard(receipt)) = &row.receipt {
                        let card = receipt.card.to_ascii_lowercase();
                        let launch = event.launch.to_ascii_lowercase();
                        // An expired claim can be superseded without an explicit lapse.
                        // Never charge the gap before the next generation.
                        open.insert(card.clone(), (receipt.generation, launch.clone()));
                        history.claims.insert(
                            (card, launch),
                            Claim {
                                start: row.at,
                                end: None,
                                last_run: None,
                            },
                        );
                    }
                    continue;
                }
                Some(EventView::SubmitView(e)) => {
                    if e.result.is_none() {
                        let card = e.card.to_ascii_lowercase();
                        let (pull, predecessor) = match &e.revision {
                            RevisionBody::PullBody(pr) => {
                                let owner = owners
                                    .entry(pr.pull.to_ascii_lowercase())
                                    .or_insert_with(|| (e.card.clone(), None));
                                if !same(&owner.0, &card) {
                                    *owner = (e.card.clone(), Some(owner.0.clone()));
                                }
                                (Some(pr.pull.clone()), owner.1.clone())
                            }
                            RevisionBody::CommitBody(_) => (None, None),
                        };
                        history.submissions.insert(
                            card,
                            Submission {
                                card: e.card.clone(),
                                pull,
                                predecessor,
                            },
                        );
                    }
                    (&e.card, Some(e.generation))
                }
                Some(EventView::VerdictView(e)) => {
                    if e.verdict == VerdictWord::Fix {
                        history.fixes.push(e.card.to_ascii_lowercase());
                    }
                    (&e.card, Some(e.generation))
                }
                Some(EventView::AskView(e)) => (&e.card, Some(e.generation)),
                Some(EventView::ReleaseView(e)) => (&e.card, Some(e.generation)),
                Some(EventView::LapseView(e)) => (&e.card, Some(e.generation)),
                Some(EventView::CancelView(e)) => (&e.card, None),
                Some(EventView::ForceView(e)) => {
                    match &e.form {
                        FormView::ResetForm(_) => continue,
                        FormView::ShipForm(form)
                            if form.verdict.is_none() && form.result.is_none() =>
                        {
                            history
                                .submissions
                                .entry(e.card.to_ascii_lowercase())
                                .or_insert_with(|| Submission {
                                    card: e.card.clone(),
                                    pull: None,
                                    predecessor: None,
                                });
                        }
                        _ => {}
                    }
                    (&e.card, None)
                }
                _ => continue,
            };
            history.close(&mut open, card, generation, row.at);
        }
        history
    }

    fn close(
        &mut self,
        open: &mut BTreeMap<String, (u64, String)>,
        card: &str,
        generation: Option<u64>,
        at: u64,
    ) {
        let card = card.to_ascii_lowercase();
        if let Some((current, launch)) = open.get(&card)
            && generation.is_none_or(|g| g == *current)
            && let Some(claim) = self.claims.get_mut(&(card.clone(), launch.clone()))
        {
            claim.end = Some(at);
            open.remove(&card);
        }
    }

    pub(super) fn attribute<'a>(&'a self, mut card: &'a str, lane: &str) -> (&'a str, Kind) {
        let mut kind = if same(lane, MERGE) {
            Kind::Merge
        } else {
            Kind::Build
        };
        while !self.submissions.contains_key(card) {
            let (parent, role) = match self.subjects.get(card) {
                Some(Subject::Root) => break,
                Some(Subject::On(subject, role)) => (subject.as_str(), *role),
                None => match split(card) {
                    Some((subject, name)) => (subject, gate(name)),
                    None => break,
                },
            };
            if kind != Kind::Triage {
                kind = role;
            }
            card = parent;
        }
        (card, kind)
    }
}
