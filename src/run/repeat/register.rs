//! Discover files after starts, even on an idle pass. Only the API can create a card:
//! it reads main for itself and arbitrates concurrent loops and lost replies.

use std::collections::BTreeSet;
use std::path::Path;

use super::Pass;
use crate::api::{
    self, Client,
    types::{self, Problem, ProblemPlainCode, Receipt},
};
use crate::card_files::CardFiles;
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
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
        let root = CardFiles::beside(&config.lanes)?.root;
        let tip = git::card_tip(&root)?;
        let prefix = format!("store/factory/cards/{epoch}/");
        let paths = git::files(&root, &tip, &prefix)?;
        let taken = taken(events);
        let run = with(epoch, "run")?;
        let scan = Scan {
            run: &run,
            epoch,
            root: &root,
            tip: &tip,
            table: &config.table,
            events: &events.entries,
        };
        let mut files = Vec::new();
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
            if taken.contains(&name.to_ascii_lowercase()) {
                continue;
            }
            if self.halted().await {
                return Ok(());
            }
            if let Err(why) = scan.register(name, &path).await {
                files.push(types::UnregisteredFile {
                    file: file.to_owned(),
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
    epoch: &'a Id,
    root: &'a Path,
    tip: &'a git::Oid,
    table: &'a Lanes,
    events: &'a [types::Logged],
}

impl Scan<'_> {
    async fn register(&self, name: &str, path: &str) -> Result<(), Error> {
        let card = name.parse::<Id>().map_err(Error::Input)?;
        if git::explicitly_filed(self.root, self.tip, path)? {
            return Ok(());
        }
        let body = git::revision(self.root, path, self.tip)?;
        let text = &body.text;
        let header = Header::read(text).map_err(|why| Error::Input(why.to_string()))?;
        if header.replaces.is_some() {
            return Ok(());
        }
        let mut problems = plan::unfit(text, &line::card_name(self.epoch, card.as_str()));
        problems.extend(plan::misjudged(text));
        if !problems.is_empty() {
            return Err(Error::Input(problems.join("; ")));
        }
        let lane = lane(&header, self.table)?;
        if let Some(follows) = &header.follows {
            line::check_registration(self.epoch, follows, self.root, self.tip, self.events).await?;
        }
        let body = types::RegisterCard { lane };
        match call!(
            self.run,
            register_card,
            self.epoch.as_str(),
            card.as_str(),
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

/// Only a repository listed by a builder is evidence of where its cards go. A lane
/// accepting any repository (such as a reader) is not a default for every file.
fn lane(header: &Header, table: &Lanes) -> Result<String, Error> {
    if let Some(lane) = &header.lane {
        return Ok(lane.to_string());
    }
    let repo = header
        .repo
        .as_deref()
        .ok_or_else(|| Error::Input("its header lacks repo".into()))?;
    let choices: Vec<_> = table
        .body
        .lanes
        .iter()
        .filter(|row| matches!(row, types::LaneRow::ModelLane(_)))
        .map(|row| row.head())
        .filter(|head| head.repos.iter().any(|r| same(r, repo)))
        .map(|head| head.name.as_str())
        .collect();
    match choices.as_slice() {
        [one] => Ok((*one).to_owned()),
        [] => Err(Error::Input(format!(
            "no lane lists {repo}. Set lane in the header"
        ))),
        _ => Err(Error::Input(format!(
            "{} list {repo}. Set lane in the header",
            choices.join(", ")
        ))),
    }
}
