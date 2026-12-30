//! Discover files after starts, even on an idle pass. Only the API can create a card:
//! it reads main for itself and arbitrates concurrent loops and lost replies.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::Pass;
use crate::api::{
    self, Client,
    types::{self, Problem, ProblemPlainCode, Receipt},
};
use crate::card_files::CardFiles;
use crate::error::Error;
use crate::git;
use crate::id::Id;
use crate::lanes::Lanes;
use crate::line;
use crate::plan::{self, Header, call, with};

impl Pass<'_> {
    pub(in crate::run) async fn register(
        &mut self,
        epoch: &Id,
        events: &types::Events,
    ) -> Result<(), Error> {
        let Ok(config) = self.config else {
            return Ok(());
        };
        if self.halted().await {
            return Ok(());
        }
        let planning = CardFiles::beside(&config.lanes)?;
        let root = &planning.root;
        let mut tip = git::card_tip(root)?;
        let read = with(epoch, "read")?;
        let run = with(epoch, "run")?;
        let publish = async {
            let batch = tokio::select! {
                biased;
                _ = self.interrupt.rest(std::time::Duration::MAX) => return Ok(None),
                result = plan::study::ready(&read, epoch, &planning, &tip) => result?,
            };
            let Some(batch) = batch else {
                return Ok(None);
            };
            if self.halted().await {
                return Ok(None);
            }
            batch.publish(root, &tip).map(Some)
        };
        match publish.await {
            Ok(Some(published)) => tip = published,
            Ok(None) => {}
            Err(why) => tracing::warn!("cm run: study requests: {why}"),
        }
        let prefix = format!("store/factory/cards/{epoch}/");
        let paths = git::files(root, &tip, &prefix)?;
        let taken = taken(events);
        let questions = if taken.is_empty() || paths.is_empty() {
            BTreeSet::new()
        } else {
            // Even a name that raced us last pass needs its create event checked.
            git::naming(root, &tip, "owner-question", Some(&prefix))?
                .into_iter()
                .collect()
        };
        let scan = Scan {
            run: &run,
            read,
            epoch,
            root,
            tip: &tip,
            table: &config.table,
            events: &events.entries,
        };
        let mut files = Vec::new();
        let mut batch = Vec::new();
        for path in paths {
            let Some(file) = path
                .strip_prefix(&prefix)
                .filter(|name| !name.contains('/'))
            else {
                continue;
            };
            let Some(name) = file.strip_suffix(".md") else {
                continue;
            };
            let registered = taken.contains(&name.to_ascii_lowercase());
            if registered && !questions.contains(&path) {
                continue;
            }
            if self.halted().await {
                return Ok(());
            }
            let candidate = scan.candidate(name, &path).and_then(|candidate| {
                if registered {
                    if let Some(card) = candidate
                        && let Some(hash) = card.question
                    {
                        line::confirm(scan.events, &card.id, &hash)?;
                    }
                    Ok(None)
                } else {
                    Ok(candidate)
                }
            });
            match candidate {
                Ok(Some(card)) => batch.push(card),
                Ok(None) => {}
                Err(why) => files.push(types::UnregisteredFile {
                    file: file.to_owned(),
                    reason: crate::reason::one_line(&why.to_string()),
                }),
            }
        }
        for card in in_order(epoch, &batch) {
            if self.halted().await {
                return Ok(());
            }
            if let Err(why) = scan.register(card).await {
                files.push(types::UnregisteredFile {
                    file: format!("{}.md", card.id),
                    reason: crate::reason::one_line(&why.to_string()),
                });
            }
        }
        // Replace, including with an empty list. Never publish a partial pass.
        if !self.halted().await {
            call!(
                run,
                put_unregistered,
                epoch.as_str(),
                &types::Unregistered { files }
            )?;
        }
        Ok(())
    }
}

/// The live board omits finished work. Use the complete history already read for this pass.
fn taken(events: &types::Events) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for row in &events.entries {
        ids.extend(row.opened.iter().map(|name| name.to_ascii_lowercase()));
        match &row.receipt {
            Some(Receipt::Created(r)) => {
                ids.insert(r.card.to_ascii_lowercase());
            }
            Some(Receipt::Superseded(r)) => {
                ids.insert(r.card.to_ascii_lowercase());
            }
            Some(Receipt::Cancelled(r)) => {
                ids.extend(r.cards.iter().map(|name| name.to_ascii_lowercase()))
            }
            _ => {}
        }
    }
    ids
}

struct Scan<'a> {
    run: &'a Client,
    read: Client,
    epoch: &'a Id,
    root: &'a Path,
    tip: &'a git::Oid,
    table: &'a Lanes,
    events: &'a [types::Logged],
}

struct Candidate {
    id: Id,
    lane: String,
    follows: Option<Id>,
    after: Vec<String>,
    question: Option<String>,
}

/// Visit dependencies and predecessors first, even when the whole chain landed
/// together. Mark on entry so a cycle still gets one API decision per file.
fn in_order<'a>(epoch: &Id, batch: &'a [Candidate]) -> Vec<&'a Candidate> {
    let by_name: BTreeMap<_, _> = batch
        .iter()
        .map(|card| {
            (
                line::card_name(epoch, card.id.as_str()).to_ascii_lowercase(),
                card,
            )
        })
        .collect();
    let mut seen = BTreeSet::new();
    let mut ordered = Vec::new();
    for card in batch {
        if !seen.insert(card.id.as_str()) {
            continue;
        }
        let mut stack = vec![(card, card.after.iter())];
        while let Some((card, after)) = stack.last_mut() {
            let next = after
                .filter_map(|name| by_name.get(name).copied())
                .find(|other| seen.insert(other.id.as_str()));
            if let Some(next) = next {
                stack.push((next, next.after.iter()));
            } else {
                ordered.push(*card);
                stack.pop();
            }
        }
    }
    ordered
}

impl Scan<'_> {
    fn candidate(&self, name: &str, path: &str) -> Result<Option<Candidate>, Error> {
        let card = name.parse::<Id>().map_err(Error::Input)?;
        if git::explicitly_filed(self.root, self.tip, path)? {
            return Ok(None);
        }
        let body = git::revision(self.root, path, self.tip)?;
        let text = &body.text;
        let header = Header::read(text).map_err(|why| Error::Input(why.to_string()))?;
        if header.replaces.is_some() {
            return Ok(None);
        }
        let mut problems = plan::unfit(text, &line::card_name(self.epoch, card.as_str()));
        problems.extend(plan::misjudged(text));
        if !problems.is_empty() {
            return Err(Error::Input(problems.join("; ")));
        }
        let lane = crate::lanes::card_lane(None, Some(&header), || Ok(self.table))?;
        let mut after = header.relies_on;
        if let Some(follows) = &header.follows {
            after.push(line::card_name(self.epoch, follows.as_str()));
        }
        for name in &mut after {
            name.make_ascii_lowercase();
        }
        Ok(Some(Candidate {
            id: card,
            lane: lane.to_string(),
            follows: header.follows,
            after,
            question: (crate::id::same(lane.as_str(), crate::lanes::DISPUTES)
                && header
                    .classes
                    .iter()
                    .any(|c| crate::id::same(c, "owner-question")))
            .then_some(body.hash),
        }))
    }

    async fn register(&self, card: &Candidate) -> Result<(), Error> {
        if let Some(follows) = &card.follows {
            line::check_registration(
                self.run,
                &self.read,
                self.epoch,
                follows,
                self.root,
                self.tip,
                self.events,
            )
            .await?;
        }
        if let Some(hash) = &card.question {
            return line::register_question(self.run, &self.read, self.epoch, &card.id, hash).await;
        }
        let body = types::RegisterCard {
            lane: card.lane.clone(),
        };
        match call!(
            self.run,
            register_card,
            self.epoch.as_str(),
            card.id.as_str(),
            &body
        ) {
            Ok(_) => Ok(()),
            Err(Error::Refused(Problem::Plain(why)))
                if matches!(
                    why.code,
                    ProblemPlainCode::CardExists | ProblemPlainCode::AwaitingPlanner
                ) =>
            {
                Ok(())
            }
            Err(why) => Err(why),
        }
    }
}
