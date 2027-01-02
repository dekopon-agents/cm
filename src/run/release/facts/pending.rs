//! Cards on main since the running build, independent of pins and newer tags.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;
use tokio::time::{Instant, timeout_at};

use super::super::{Data, Gh, History, MergesData, Node, Problem, Walk, forge, paths};
use super::{Evidence, PAGES, Read, Version};
use crate::api::types::{Ending, PendingCards};
use crate::git::unsigned;
use crate::id::{Id, same};
use crate::{api, plan};

/// Read the epoch's endings newest first, sharing each page across live rows.
/// A recent shipment need not wait for the rest of the archive.
pub(super) struct Shipments<'a> {
    epoch: &'a Id,
    read: OnceLock<Option<api::Client>>,
    pages: Vec<OnceCell<Option<Page>>>,
}

struct Page {
    shipped: BTreeMap<String, String>,
    after: Option<String>,
}

impl<'a> Shipments<'a> {
    pub(super) fn new(epoch: &'a Id) -> Self {
        Self {
            epoch,
            read: OnceLock::new(),
            pages: (0..PAGES).map(|_| OnceCell::new()).collect(),
        }
    }

    async fn page(&self, after: Option<&str>) -> Option<Page> {
        let read = self
            .read
            .get_or_init(|| checked(plan::with(self.epoch, "read")))
            .as_ref()?;
        let (page, after) = checked(plan::ended_page(read, self.epoch, after).await)?;
        let shipped = page
            .cards
            .into_iter()
            .filter(|c| c.state == Ending::Shipped)
            .filter_map(|c| Some((c.merge_commit?, c.card)))
            .collect();
        Some(Page { shipped, after })
    }

    async fn card(&self, oid: &str) -> Option<&str> {
        let mut after = None;
        for cell in &self.pages {
            let page = cell.get_or_init(|| self.page(after)).await.as_ref()?;
            if let Some(name) = page.shipped.get(oid) {
                return Some(name);
            }
            after = Some(page.after.as_deref()?);
        }
        None
    }
}

// Without a recorded shipment the branch and gate still supply their usual evidence.
fn checked<T>(result: Result<T, crate::Error>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(why) => {
            tracing::info!(
                "cm run: cannot check shipments: {}",
                unsigned(&why.to_string())
            );
            None
        }
    }
}

impl Gh<'_> {
    async fn main_page(&self, source: &str, cursor: Option<&str>) -> Result<History, Problem> {
        let args = self.history_args(Some(source), cursor)?;
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let data: Data<MergesData> = forge::query(&args).await?;
        Ok(data.data.history()?.1)
    }
}

impl Evidence<'_> {
    pub(super) async fn pending(
        &self,
        shipments: &Shipments<'_>,
        running: Version,
        deadline: Instant,
    ) -> Option<PendingCards> {
        let check = async {
            if Instant::now() >= deadline {
                return Err(Read::Unread("facts reading deadline passed".into()));
            }
            // Health also gates a live wait. For this range we only need the
            // version, which running returns only when the images agree.
            let workload = self.running(running).await?;
            self.since(shipments, workload.version)
                .await
                .map_err(|why| Read::Unread(why.to_string()))
        };
        let why = match timeout_at(deadline, check).await {
            Ok(Ok(cards)) => return Some(cards),
            Ok(Err(why)) => why.reason(),
            Err(_) => "facts reading timed out".to_owned(),
        };
        tracing::info!(
            "cm run: cannot report pending cards for {}: {}",
            self.row.name,
            unsigned(&why)
        );
        None
    }

    async fn since(
        &self,
        shipments: &Shipments<'_>,
        version: Version,
    ) -> Result<PendingCards, Problem> {
        let prefix = &self.row.tag_prefix;
        let source = self.gh.tag(prefix, version).await?.source(prefix, version);
        let mut history = self.gh.main_page(&source, None).await?;
        let mut nodes = BTreeMap::new();
        // The tag read already resolved any version stamp to its source.
        let mut walk = Walk::new(Some(&source), None, &history)?;
        while let Some(cursor) = walk.advance(history, self.row, &mut nodes)? {
            history = self.gh.main_page(&source, Some(&cursor)).await?;
        }
        let mut seen = BTreeSet::new();
        let mut cards = Vec::new();
        for commit in walk.line.commits.iter().rev().filter(|c| c.card) {
            let Some(card) = self.local_card(shipments, &nodes[&commit.oid]).await? else {
                continue;
            };
            let key = card.to_ascii_lowercase();
            if seen.contains(&key) {
                continue;
            }
            if let Some(paths) = &self.row.paths
                && !paths.changed(&self.gh, &commit.oid).await?
            {
                continue;
            }
            seen.insert(key);
            cards.push(card);
        }
        Ok(PendingCards(cards))
    }

    async fn local_card(
        &self,
        shipments: &Shipments<'_>,
        node: &Node,
    ) -> Result<Option<String>, Problem> {
        let epoch = shipments.epoch;
        if let Some(name) = node.merged_card(&self.row.card_prefix) {
            let Some(branch) = local_name(epoch, name)? else {
                return Ok(None);
            };
            // An adopted pull keeps the original card's branch.
            let shipped = shipments.card(&node.oid).await;
            return Ok(Some(shipped.map_or(branch, str::to_owned)));
        }
        let Some(card) = paths::landed(&node.message) else {
            return Ok(None);
        };
        // Ship writes the local gate, without its epoch. Check the named pull's
        // branch in this repository before attributing the landing.
        if card.contains('/') {
            return local_name(epoch, card);
        }
        let (_, number) = paths::body(&node.message)
            .filter_map(|line| line.strip_prefix("Pull request: "))
            .filter_map(|pull| pull.rsplit_once('#'))
            .find(|(repo, _)| self.row.uses(repo))
            .ok_or_else(|| {
                forge::Failed::Other(format!("missing pull request for {}", node.oid))
            })?;
        let number = number.parse::<u64>().map_err(|why| {
            forge::Failed::Other(format!("invalid pull request for {}: {why}", node.oid))
        })?;
        let path = format!("repos/{}/pulls/{number}", self.gh.repo);
        let pull: Pull = forge::query(&["api", &path]).await?;
        let branch = &pull.head.branch;
        let name = branch.strip_prefix(&self.row.card_prefix).ok_or_else(|| {
            forge::Failed::Other(format!("cannot identify the card on branch {branch}"))
        })?;
        let Some(named) = local_name(epoch, name)? else {
            return Ok(None);
        };
        if !same(&named, card)
            && !shipments
                .card(&node.oid)
                .await
                .is_some_and(|shipped| same(shipped, card))
        {
            return Err(forge::Failed::Other(format!(
                "branch {branch} disagrees with card {card} on {}",
                node.oid
            ))
            .into());
        }
        Ok(Some(card.to_owned()))
    }
}

// Target escapes the epoch and card separately. Only a known foreign epoch
// rules a card out. An adopted or shortened name can leave its identity unknown.
fn local_name(epoch: &Id, name: &str) -> Result<Option<String>, Problem> {
    let (owner, card) = name
        .split_once('/')
        .ok_or_else(|| forge::Failed::Other(format!("no epoch in card branch name {name}")))?;
    let decode = |part: &str| {
        percent_decode_str(part)
            .decode_utf8()
            .map_err(|why| forge::Failed::Other(format!("invalid branch name {name}: {why}")))?
            .parse::<Id>()
            .map_err(forge::Failed::Other)
    };
    if decode(owner)? != *epoch {
        return Ok(None);
    }
    Ok(Some(decode(card)?.into()))
}

#[derive(Deserialize, Serialize)]
struct Pull {
    head: Head,
}

#[derive(Deserialize, Serialize)]
struct Head {
    #[serde(rename = "ref")]
    branch: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_cards_decode_the_epoch_before_comparing_it() {
        let epoch = "Demo.v1".parse().unwrap();
        let local = |name| local_name(&epoch, name).unwrap_or_else(|why| panic!("{why}"));
        assert_eq!(local("demo%2Ev1/a%7Eb").as_deref(), Some("a~b"));
        assert_eq!(local("demo%2Ev2/a%7Eb"), None);
        for name in ["demo%2Ev1/a%2Fb", "demo%2Ev1/a%-0123456789abcdef"] {
            assert!(local_name(&epoch, name).is_err(), "{name}");
        }
    }
}
