//! Cards on main since the running build, independent of pins and newer tags.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tokio::time::{Instant, timeout_at};

use super::super::{Data, Gh, History, MergesData, Node, Problem, Walk, forge, paths};
use super::{Evidence, Read, Version};
use crate::api::types::PendingCards;
use crate::git::unsigned;
use crate::id::{Id, same};

impl Gh<'_> {
    async fn main_page(&self, source: &str, cursor: Option<&str>) -> Result<History, Problem> {
        let args = self.history_args(source, cursor)?;
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let data: Data<MergesData> = forge::query(&args).await?;
        Ok(data.data.history()?.1)
    }
}

impl Evidence<'_> {
    pub(super) async fn pending(
        &self,
        epoch: &Id,
        running: Version,
        deadline: Instant,
    ) -> Option<PendingCards> {
        let check = async {
            if Instant::now() >= deadline {
                return Err(Read::Unread("facts reading deadline passed".into()));
            }
            let workload = self.running(running).await?;
            if let Some(problem) = workload.problem {
                return Err(problem);
            }
            self.since(epoch, workload.version)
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

    async fn since(&self, epoch: &Id, version: Version) -> Result<PendingCards, Problem> {
        let prefix = &self.row.tag_prefix;
        let source = self.gh.tag(prefix, version).await?.source(prefix, version);
        let mut history = self.gh.main_page(&source, None).await?;
        let mut nodes = BTreeMap::new();
        // The tag read already resolved any version stamp to its source.
        let mut walk = Walk::new(&source, None, &history)?;
        while let Some(cursor) = walk.advance(history, self.row, &mut nodes)? {
            history = self.gh.main_page(&source, Some(&cursor)).await?;
        }
        let mut seen = BTreeSet::new();
        let mut cards = Vec::new();
        for commit in walk.line.commits.iter().rev().filter(|c| c.card) {
            let Some(card) = self.local_card(epoch, &nodes[&commit.oid]).await? else {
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
            cards.push(card.to_owned());
        }
        Ok(PendingCards(cards))
    }

    async fn local_card<'a>(&self, epoch: &Id, node: &'a Node) -> Result<Option<&'a str>, Problem> {
        if let Some(name) = node.merged_card(&self.row.card_prefix) {
            return Ok(local_name(epoch, name));
        }
        let Some(card) = paths::landed(&node.message) else {
            return Ok(None);
        };
        // Ship writes the local gate, without its epoch. Check the named pull's
        // branch in this repository before attributing the landing.
        if card.contains('/') {
            return Ok(local_name(epoch, card));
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
        let named = pull
            .head
            .branch
            .strip_prefix(&self.row.card_prefix)
            .and_then(|name| local_name(epoch, name));
        Ok(named.is_some_and(|name| same(name, card)).then_some(card))
    }
}

fn local_name<'a>(epoch: &Id, name: &'a str) -> Option<&'a str> {
    let (owner, card) = name.split_once('/')?;
    (same(owner, epoch.as_str()) && card.parse::<Id>().is_ok()).then_some(card)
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
