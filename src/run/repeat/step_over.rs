//! A merge whose card would conflict again with a change about to land waits for that change:
//! the loop steps over the card and starts the next in line.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::path::PathBuf;

use super::super::HOUR;
use super::super::ship::{Merged, commit_tree, merged, repository_of};
use super::super::wait::one_line;
use super::{Config, MERGE, SHIP};
use crate::api::types::{CardLine, EventView, LaneDemand, Logged, RevisionBody, StateWord};
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::{Id, same};
use crate::{line, setup};

/// How long the loop steps over a card, from the first time, before the card starts anyway.
const LIMIT: u64 = 3 * HOUR;

/// Each card compared since it came to the merge lane, by lowercase name.
#[derive(Default)]
pub(super) struct SteppedOver(BTreeMap<String, Wait>);

#[derive(Default)]
struct Wait {
    /// When the loop first stepped over it, in seconds since 1970.
    since: Option<u64>,
    said: BTreeSet<String>,
}

/// The change about to land, and a file it would leave the waiting card in conflict in.
struct Clash {
    change: String,
    file: String,
}

impl SteppedOver {
    /// Forgets each card that left the merge lane's line, so one that comes back waits afresh.
    pub(super) fn refresh(&mut self, lanes: &[LaneDemand]) {
        self.0.retain(|card, _| {
            (lanes.iter())
                .filter(|row| same(&row.lane, MERGE))
                .any(|row| row.claimable.iter().any(|waiting| same(waiting, card)))
        });
    }

    pub(super) fn steps_over(&mut self, card: &str, landing: &mut Landing<'_>) -> bool {
        self.decide(card, landing.now, || landing.clash(card))
    }

    /// Whether to step over `card` at `now`. When the changes can't be compared, it starts.
    fn decide(
        &mut self,
        card: &str,
        now: u64,
        clash: impl FnOnce() -> Result<Option<Clash>, Error>,
    ) -> bool {
        let wait = self.0.entry(card.to_ascii_lowercase()).or_default();
        let over = wait
            .since
            .is_some_and(|since| now.saturating_sub(since) >= LIMIT);
        let (step, line) = if over {
            let hours = LIMIT / HOUR;
            let line = format!("{card} was first stepped over {hours} hours ago, so it starts");
            (false, line)
        } else {
            match clash() {
                Ok(None) => return false,
                Ok(Some(Clash { change, file })) => {
                    wait.since.get_or_insert(now);
                    let line = format!(
                        "stepping over {card} until {change} lands, which would leave it with a conflict in {file}"
                    );
                    (true, line)
                }
                Err(error) => {
                    let line = format!(
                        "{card} starts without a look at the changes about to land: {}",
                        one_line(error)
                    );
                    (false, line)
                }
            }
        };
        if !wait.said.contains(&line) {
            tracing::info!(lane = MERGE, card, "cm run: merge: {line}");
            wait.said.insert(line);
        }
        step
    }
}

/// What a pass read of the changes about to land, and the clones it compares them in.
pub(super) struct Landing<'a> {
    epoch: &'a Id,
    config: &'a Config,
    cards: &'a [CardLine],
    events: &'a [Logged],
    now: u64,
    /// By lowercase repository. Each is fetched once a pass, and a failure stands for the pass:
    /// a second try could wait out the network's limit again.
    clones: BTreeMap<String, Result<(PathBuf, Oid), String>>,
}

impl<'a> Landing<'a> {
    pub(super) fn new(
        epoch: &'a Id,
        config: &'a Config,
        cards: &'a [CardLine],
        events: &'a [Logged],
        now: u64,
    ) -> Self {
        Self {
            epoch,
            config,
            cards,
            events,
            now,
            clones: BTreeMap::new(),
        }
    }

    fn submitted(&self, card: &str) -> Option<&'a RevisionBody> {
        self.events.iter().rev().find_map(|row| match &row.event {
            Some(EventView::SubmitView(submit)) if same(&submit.card, card) => {
                Some(&submit.revision)
            }
            _ => None,
        })
    }

    /// Every card but `waiting` whose change is about to land: ship works its gate, or could,
    /// or a merge worker has it. A merge with nothing submitted has no change to compare.
    fn ahead(&self, waiting: &str) -> Vec<String> {
        (self.cards.iter())
            .filter_map(|row| {
                let working = row.state == StateWord::Working;
                if same(&row.lane, SHIP) {
                    let next = row.state == StateWord::Planned && row.waits_on.is_empty();
                    // The lane also takes gates for changes that no review has accepted.
                    return line::subject(&row.card, SHIP).filter(|_| working || next);
                }
                let merging = working && same(&row.lane, MERGE);
                (merging && self.submitted(&row.card).is_some()).then(|| row.card.clone())
            })
            .filter(|card| !same(card, waiting))
            .collect()
    }

    /// The repository, in lowercase, and the head of the card's newest submission.
    fn change(&self, card: &str) -> Result<(String, Oid), Error> {
        let Some(RevisionBody::PullBody(body)) = self.submitted(card) else {
            return Err(Error::Input(format!("{card} submitted no pull request")));
        };
        let (repository, _) = body.pull.rsplit_once("/pull/").ok_or_else(|| {
            Error::Input(format!("{} is not a pull request's address", body.pull))
        })?;
        let head = Oid::parse(&body.head).map_err(Error::Input)?;
        Ok((repository_of(repository).to_ascii_lowercase(), head))
    }

    fn clash(&mut self, waiting: &str) -> Result<Option<Clash>, Error> {
        let ahead = self.ahead(waiting);
        if ahead.is_empty() {
            return Ok(None);
        }
        let (repository, head) = self.change(waiting)?;
        for change in ahead {
            let (its, landing) = self.change(&change)?;
            if its == repository
                && let Some(file) = self.compare(&repository, &landing, &head)?
            {
                return Ok(Some(Clash { change, file }));
            }
        }
        Ok(None)
    }

    /// A file in conflict when `waiting` meets main with `ahead` merged into it, and not when
    /// `waiting` meets main alone.
    fn compare(
        &mut self,
        repository: &str,
        ahead: &Oid,
        waiting: &Oid,
    ) -> Result<Option<String>, Error> {
        let (dir, main) = self.fetched(repository)?;
        for head in [ahead, waiting] {
            let object = format!("{head}^{{commit}}");
            if !git::holds(dir, &["rev-parse", "--verify", "--quiet", &object])? {
                git::fetch(dir, head.as_str())?;
            }
        }
        // `ahead` may itself conflict with main. Its tree then holds the markers, and a file
        // `waiting` changes in the same place still shows as a conflict.
        let Merged { tree, .. } = merged(dir, &[main.as_str(), ahead.as_str()])?;
        let landed = commit_tree(dir, &tree, &[main, ahead], "A change about to land")?;
        let conflicts = |onto: &Oid| -> Result<Vec<String>, Error> {
            let Merged { conflict, .. } = merged(dir, &[onto.as_str(), waiting.as_str()])?;
            Ok(conflict.unwrap_or_default())
        };
        let then = conflicts(&landed)?;
        if then.is_empty() {
            return Ok(None);
        }
        let now = conflicts(main)?;
        Ok(then.into_iter().find(|file| !now.contains(file)))
    }

    fn fetched(&mut self, repository: &str) -> Result<&(PathBuf, Oid), Error> {
        let clone = match self.clones.entry(repository.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(fetch(self.epoch, self.config, repository).map_err(|e| e.to_string()))
            }
        };
        clone.as_ref().map_err(|why| Error::Input(why.clone()))
    }
}

/// The loop's own bare clone of `repository`, fetched from where ship clones it, and the tip of
/// its default branch.
fn fetch(epoch: &Id, config: &Config, repository: &str) -> Result<(PathBuf, Oid), Error> {
    let origin = match config.source() {
        Some(source) => source.origin(repository)?,
        None => None,
    };
    let origin = origin
        .ok_or_else(|| Error::Input(format!("ship has no address to clone {repository} from")))?;
    let dir = setup::state_dir(epoch)?
        .join("landing")
        .join(format!("{}.git", repository.replace('/', "~")));
    let tip = git::bare_tip(&dir, &origin)?;
    Ok((dir, tip))
}

#[cfg(test)]
mod tests {
    use super::{Clash, Error, LIMIT, LaneDemand, SteppedOver};

    fn clash() -> Result<Option<Clash>, Error> {
        Ok(Some(Clash {
            change: "ahead".to_owned(),
            file: "source".to_owned(),
        }))
    }

    fn claimable(cards: &[&str]) -> [LaneDemand; 1] {
        [LaneDemand {
            lane: "merge".to_owned(),
            claimable: cards.iter().map(|&card| card.to_owned()).collect(),
            capacity_left: Some(1),
            starts_pending: 0,
            starts_unclaimed: 0,
        }]
    }

    #[test]
    fn a_card_is_stepped_over_for_three_hours_and_starts_with_the_clash_still_ahead() {
        assert_eq!(LIMIT, 3 * 60 * 60);
        let mut cards = SteppedOver::default();
        assert!(cards.decide("card-1", 1000, clash));
        cards.refresh(&claimable(&["Card-1"]));
        assert!(cards.decide("card-1", 1000 + LIMIT - 1, clash));
        assert!(!cards.decide("card-1", 1000 + LIMIT, || {
            panic!("compared after the limit")
        }));
        // It started and left the line. Back from a lost merge, it waits afresh.
        cards.refresh(&claimable(&[]));
        assert!(cards.decide("card-1", 1000 + 2 * LIMIT, clash));
    }
}
