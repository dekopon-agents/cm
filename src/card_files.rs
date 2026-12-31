//! The card files' repository, as the checkout of it that the lane table is in.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::api::types::{Events, Pin, Receipt};
use crate::error::Error;
use crate::git;
use crate::id::Id;
use crate::line::card_name;
use crate::plan::Header;
use crate::run;

/// Only direct children of this folder are eligible for registration from main.
pub(crate) fn prefix(epoch: &Id) -> String {
    format!("store/factory/cards/{epoch}/")
}

pub(crate) fn card_path(epoch: &Id, card: &str) -> String {
    format!("{}{card}.md", prefix(epoch))
}

/// Names taken by an events page, including finished work the live board omits.
pub(crate) fn taken(events: &Events) -> BTreeSet<String> {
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

pub(crate) struct CardFiles {
    pub(crate) root: PathBuf,
    /// The lane table's path from the checkout root.
    pub(crate) lanes: String,
    /// What a clone of the repository is made from.
    pub(crate) origin: String,
}

impl CardFiles {
    /// The checkout the lane table `lanes` is in, which needs an origin.
    pub(crate) fn beside(lanes: &Path) -> Result<Self, Error> {
        let found = || {
            let (root, path) = git::locate(lanes)?;
            let origin = git::origin(&root)?;
            let refused = |why| Err(Error::Input(format!("{}: {why}", root.display())));
            match &origin {
                None => refused("no remote is named origin"),
                Some(url) if run::has_inline_credentials(url) => {
                    refused("origin must not contain inline credentials")
                }
                Some(url) if !run::absolute_or_remote(url) => {
                    refused("origin must be an absolute path or a network address")
                }
                Some(url) => Ok(Self {
                    origin: url.clone(),
                    root,
                    lanes: path,
                }),
            }
        };
        found().map_err(|why| Error::LanesOutsideCheckout {
            lanes: lanes.to_owned(),
            why: Box::new(why),
        })
    }

    pub(crate) fn registered(
        &self,
        epoch: &Id,
        card: &Id,
        pin: &Pin,
    ) -> Result<(String, String), Error> {
        git::fetch_pinned(&self.root, pin)?;
        let name = card_name(epoch, card.as_str());
        let file = git::pinned_card(&self.root, pin, &format!("{card}.md"), &name)?;
        let repo = Header::read(&file.text)
            .map_err(|why| Error::Input(format!("{}: {why}", file.path)))?
            .repo
            .ok_or_else(|| Error::Input(format!("{}: its header names no repo", file.path)))?;
        Ok((repo, file.text))
    }
}

/// The `repo` that the file of `card` names, at the commit it is registered at, read from the
/// checkout the lane table `lanes` is in.
pub(crate) fn repository(lanes: &Path, epoch: &Id, card: &Id, pin: &Pin) -> Result<String, Error> {
    let unread = |checkout: &Path, why| Error::CardFile {
        reference: pin.reference.clone(),
        checkout: checkout.to_owned(),
        why: Box::new(why),
    };
    let files = CardFiles::beside(lanes)
        .map_err(|why| unread(lanes.parent().unwrap_or(Path::new("")), why))?;
    files
        .registered(epoch, card, pin)
        .map(|(repo, _)| repo)
        .map_err(|why| unread(&files.root, why))
}
