//! Every shipped card's landed commit, against every later commit on the
//! default branch. Counting is Git's and [`diff`]'s, never a judgment.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::epochs::{self, Epoch, Line};
use super::{Loaded, Settings, diff};
use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::{Id, same};
use crate::line;
use crate::plan::{call, with};
use crate::run::forge::{self, Forge, State};
use crate::tokens;

const DAY: i64 = 24 * 60 * 60;

#[derive(clap::Args)]
pub struct Args {
    /// The repository whose default branch is walked.
    #[arg(long, value_name = "OWNER/NAME", value_parser = repository)]
    repo: String,
    /// Runner settings holding [clobber] and [repositories]. Defaults to the
    /// user's cm config or settings.toml beside it.
    #[arg(long, value_name = "FILE")]
    settings: Option<PathBuf>,
    /// Print the pairs and record nothing.
    #[arg(long)]
    dry_run: bool,
}

fn repository(text: &str) -> Result<String, String> {
    match crate::adjudicate::why::repository_name(text) {
        true => Ok(text.to_owned()),
        false => Err("a repository is <owner>/<name>".to_owned()),
    }
}

/// Why a shipped card has no commit to follow.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Skip {
    NeverSubmitted,
    NeverMerged,
    Unnamed,
    OffBranch,
    Answer,
}

impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NeverSubmitted => "shipped with no submission",
            Self::NeverMerged => "pull request never merged",
            Self::Unnamed => "pull request merged, but the forge names no merge commit",
            Self::OffBranch => "commit not on this default branch",
            Self::Answer => "a person's answer, not landed work",
        })
    }
}

/// A shipped card and the commit it landed as.
struct Landed {
    epoch: usize,
    card: String,
    commit: Oid,
    pull: Option<String>,
}

/// A first-parent commit of the default branch.
struct Commit {
    id: Oid,
    at: i64,
    message: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Standing {
    /// Over the bar and not recorded, by --dry-run or because the write failed.
    Unrecorded,
    Recorded,
    Held,
}

#[derive(Serialize)]
struct Pair {
    #[serde(skip)]
    index: usize,
    epoch: Id,
    standing: Standing,
    candidate: types::ClobberCandidate,
}

#[derive(Serialize)]
struct Report {
    repo: String,
    tip: Oid,
    dry_run: bool,
    cards_read: usize,
    commits_walked: usize,
    pairs: Vec<Pair>,
    held: usize,
    skipped: BTreeMap<Skip, Vec<String>>,
}

pub(super) async fn run(args: Args, ctx: &Ctx) -> Result<(), Error> {
    let own = ctx.epoch()?;
    let Loaded { settings, origins } = super::load(ctx, args.settings.as_deref())?;
    let origin = origins
        .get(&args.repo.to_ascii_lowercase())
        .cloned()
        .unwrap_or_else(|| format!("https://github.com/{}.git", args.repo));
    let epochs = epochs::read(own).await?;
    let root = crate::setup::state_root()?.join("clobber").join(format!(
        "{}.git",
        args.repo.to_ascii_lowercase().replace('/', "~")
    ));
    let tip = git::bare_tip(&root, &origin)?;
    let scan = Scan {
        repo: &args.repo,
        settings: &settings,
        chain: chain(&root, &tip)?,
        root: &root,
        epochs: &epochs,
    };
    let (landed, skipped) = scan.landed(own).await?;
    let (mut pairs, commits_walked) = scan.walk(&landed)?;
    let mut failed = Vec::new();
    for (index, epoch) in epochs.iter().enumerate() {
        let pairs: Vec<&mut Pair> = pairs.iter_mut().filter(|p| p.index == index).collect();
        if !pairs.is_empty()
            && let Err(why) = scan.record(own, &epoch.name, pairs, args.dry_run).await
        {
            failed.push((epoch.name.clone(), why));
        }
    }
    let report = Report {
        tip,
        dry_run: args.dry_run,
        cards_read: landed.len() + skipped.values().map(Vec::len).sum::<usize>(),
        commits_walked,
        held: pairs
            .iter()
            .filter(|p| p.standing == Standing::Held)
            .count(),
        pairs,
        skipped,
        repo: args.repo,
    };
    ctx.show(&report, || report.plain())?;
    match failed.is_empty() {
        true => Ok(()),
        false => Err(Error::Unscanned(failed)),
    }
}

/// The default branch's first-parent commits, oldest first.
fn chain(root: &Path, tip: &Oid) -> Result<Vec<Commit>, Error> {
    let args = [
        "rev-list",
        "--first-parent",
        "--reverse",
        "--no-commit-header",
        "--format=%H %ct%n%B%x00",
        tip.as_str(),
        "--",
    ];
    let text = git::bytes(root, &args)?;
    let text = String::from_utf8_lossy(&text);
    text.split('\0')
        .map(str::trim_start)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let invalid = || Error::Input(format!("cannot read Git's commit {entry:?}"));
            let (head, message) = entry.split_once('\n').unwrap_or((entry, ""));
            let (id, at) = head.split_once(' ').ok_or_else(invalid)?;
            Ok(Commit {
                id: Oid::parse(id).map_err(Error::Input)?,
                at: at
                    .parse()
                    .map_err(|why| Error::Input(format!("{}: {why}", invalid())))?,
                message: message.to_owned(),
            })
        })
        .collect()
}

/// Whether `message` says its commit reverts the one `landed` landed as, in
/// Git's words or the forge's revert button's.
fn reverts(message: &str, landed: &Landed, repo: &str) -> bool {
    let commit = |rest: &str| {
        let hex = rest
            .split(|c: char| !c.is_ascii_hexdigit())
            .next()
            .unwrap_or_default();
        hex.len() >= 7
            && landed
                .commit
                .as_str()
                .starts_with(&hex.to_ascii_lowercase())
    };
    if message
        .split("This reverts commit ")
        .skip(1)
        .any(|rest| commit(rest.trim_start()))
    {
        return true;
    }
    let Some(number) = landed.pull.as_deref().and_then(|p| forge::number(p, repo)) else {
        return false;
    };
    message.lines().any(|line| {
        line.trim_end()
            .strip_prefix("Reverts ")
            .and_then(|rest| rest.split_once('#'))
            .is_some_and(|(at, n)| {
                (at.is_empty() || same(at, repo)) && n.parse::<u64>().is_ok_and(|n| n == number)
            })
    })
}

fn extent(rewritten: u64, lines: u64) -> types::Extent {
    if rewritten * 10 >= lines * 9 {
        types::Extent::All
    } else if rewritten * 2 >= lines {
        types::Extent::Most
    } else {
        types::Extent::Some
    }
}

/// What an epoch's events say of one card.
struct Seen<'a> {
    card: &'a str,
    merged: Option<&'a str>,
    submitted: Option<&'a types::RevisionBody>,
    forced: bool,
}

/// Each card the epoch created, with what may have shipped it.
fn seen(epoch: &Epoch) -> BTreeMap<String, Seen<'_>> {
    use types::{EventView, FormView, Receipt, VerdictWord};
    let mut cards = BTreeMap::new();
    for row in &epoch.events {
        let made = match &row.receipt {
            Some(Receipt::Created(made)) => Some(&made.card),
            Some(Receipt::Superseded(made)) => Some(&made.card),
            _ => None,
        };
        if let Some(card) = made {
            cards.entry(card.to_ascii_lowercase()).or_insert(Seen {
                card,
                merged: None,
                submitted: None,
                forced: false,
            });
        }
        match &row.event {
            Some(EventView::VerdictView(verdict)) if verdict.verdict == VerdictWord::Accept => {
                if let Some(commit) = &verdict.merge_commit
                    && let Some(card) = line::subject(&verdict.card, crate::run::SHIP)
                    && let Some(seen) = cards.get_mut(&card)
                {
                    seen.merged = Some(commit);
                }
            }
            Some(EventView::SubmitView(submit)) => {
                if let Some(seen) = cards.get_mut(&submit.card.to_ascii_lowercase()) {
                    seen.submitted = Some(&submit.revision);
                }
            }
            Some(EventView::ForceView(force)) if matches!(force.form, FormView::ShipForm(_)) => {
                if let Some(seen) = cards.get_mut(&force.card.to_ascii_lowercase()) {
                    seen.forced = true;
                }
            }
            _ => {}
        }
    }
    cards
}

struct Scan<'a> {
    repo: &'a str,
    settings: &'a Settings,
    root: &'a Path,
    chain: Vec<Commit>,
    epochs: &'a [Epoch],
}

impl Scan<'_> {
    /// Every shipped card this repository may hold: those that landed, and the
    /// rest by why not. A card whose pull request is another repository's is
    /// neither.
    async fn landed(&self, own: &Id) -> Result<(Vec<Landed>, BTreeMap<Skip, Vec<String>>), Error> {
        let on_branch: BTreeSet<&str> = self.chain.iter().map(|c| c.id.as_str()).collect();
        let client = with(own, "read")?;
        let mut landed = Vec::new();
        let mut skipped = BTreeMap::<Skip, Vec<String>>::new();
        for (index, epoch) in self.epochs.iter().enumerate() {
            for seen in seen(epoch).into_values() {
                let pull = match seen.submitted {
                    Some(types::RevisionBody::PullBody(at)) => Some(at.pull.as_str()),
                    Some(types::RevisionBody::CommitBody(_)) | None => None,
                };
                let number = pull.map(|pull| forge::number(pull, self.repo));
                if number == Some(None) {
                    continue;
                }
                let found = match (seen.merged, seen.submitted) {
                    (Some(commit), _) => Ok(Oid::parse(commit).map_err(Error::Input)?),
                    (None, None) if !seen.forced => continue,
                    (None, submitted) => {
                        // The board lists live cards, and nothing else says a
                        // card its gates shipped without a merge has shipped.
                        if epoch.board.cards.iter().any(|l| same(&l.card, seen.card)) {
                            continue;
                        }
                        let view = call!(client, get_card, epoch.name.as_str(), seen.card)
                            .map_err(|why| {
                                Error::Input(format!(
                                    "card {} in epoch {} can't be read, so whether it landed isn't known: {why}",
                                    seen.card, epoch.name
                                ))
                            })?;
                        if view.line.state != types::StateWord::Shipped {
                            continue;
                        }
                        match (submitted, number.flatten()) {
                            (_, Some(number)) => self.merged(number)?,
                            (Some(types::RevisionBody::CommitBody(_)), _)
                                if line::person(&view.line.lane) =>
                            {
                                Err(Skip::Answer)
                            }
                            (Some(types::RevisionBody::CommitBody(at)), _) => {
                                Ok(Oid::parse(&at.commit).map_err(Error::Input)?)
                            }
                            (Some(types::RevisionBody::PullBody(_)) | None, None) => {
                                Err(Skip::NeverSubmitted)
                            }
                        }
                    }
                };
                match found {
                    Ok(commit) if on_branch.contains(commit.as_str()) => landed.push(Landed {
                        epoch: index,
                        card: seen.card.to_owned(),
                        commit,
                        pull: pull.map(ToOwned::to_owned),
                    }),
                    found => skipped
                        .entry(found.err().unwrap_or(Skip::OffBranch))
                        .or_default()
                        .push(format!("{}:{}", epoch.name, seen.card)),
                }
            }
        }
        Ok((landed, skipped))
    }

    /// The commit a pull request merged as, by the forge, or why there is none.
    fn merged(&self, number: u64) -> Result<Result<Oid, Skip>, Error> {
        let forge = Forge {
            dir: self.root,
            repo: self.repo.to_owned(),
            number,
        };
        let pull = forge
            .pull()
            .map_err(|why| Error::Input(format!("{} pull request {number}: {why}", self.repo)))?;
        match (pull.state, pull.merge_commit) {
            (State::Merged, Some(commit)) => Oid::parse(&commit.oid).map(Ok).map_err(Error::Input),
            (State::Merged, None) => Ok(Err(Skip::Unnamed)),
            (State::Open | State::Closed, _) => Ok(Err(Skip::NeverMerged)),
        }
    }

    /// Each pair over the bar, and how many later commits were read.
    fn walk(&self, landed: &[Landed]) -> Result<(Vec<Pair>, usize), Error> {
        let mut cards = BTreeMap::<&str, Vec<&Landed>>::new();
        for card in landed {
            cards.entry(card.commit.as_str()).or_default().push(card);
        }
        let window = i64::from(self.settings.window_days) * DAY;
        let ignored = self.settings.ignored(self.repo);
        let parent = |at: usize| Some(&self.chain.get(at.checked_sub(1)?)?.id);
        // The landed cards so far, each with its commit's place in the chain.
        let mut open: Vec<(&Landed, usize)> = Vec::new();
        let mut owned = BTreeMap::new();
        let (mut pairs, mut walked) = (Vec::new(), 0);
        for (place, later) in self.chain.iter().enumerate() {
            let here = cards.get(later.id.as_str()).map_or(&[][..], Vec::as_slice);
            let since = |at: usize| later.at - self.chain[at].at;
            if let Some(before) = parent(place)
                && open.iter().any(|(_, at)| since(*at) <= window)
            {
                walked += 1;
                let floor = open.first().and_then(|(_, at)| parent(*at));
                let taken = diff::taken(self.root, &later.id, before, floor, &ignored)?;
                for (card, at) in open.iter().filter(|(_, at)| since(*at) <= window) {
                    let taken = taken
                        .get(card.commit.as_str())
                        .map_or(&[][..], Vec::as_slice);
                    let reverted = reverts(&later.message, card, self.repo);
                    let min = self.settings.min_lines.max(1);
                    // Filtering to the card's own lines only takes some away.
                    if !reverted && (taken.len() as u64) < min {
                        continue;
                    }
                    let own = match owned.entry(*at) {
                        Entry::Occupied(own) => own.into_mut(),
                        Entry::Vacant(place) => {
                            place.insert(diff::Own::of(self.root, &card.commit, &ignored)?)
                        }
                    };
                    let (tally, lines) = (own.tally(taken), own.count());
                    if !reverted && tally.rewritten < min {
                        continue;
                    }
                    let share = u64::from(self.settings.min_share);
                    if !reverted && tally.rewritten * 100 < lines * share {
                        continue;
                    }
                    let line = Line::find(self.epochs, &card.card);
                    if here.iter().any(|by| line.holds(&by.card)) {
                        continue;
                    }
                    let by = here.first();
                    pairs.push(Pair {
                        index: card.epoch,
                        epoch: self.epochs[card.epoch].name.clone(),
                        standing: Standing::Unrecorded,
                        candidate: types::ClobberCandidate {
                            card: card.card.clone(),
                            card_lines: lines,
                            clobbering_card: by.map(|by| by.card.clone()),
                            clobbering_commit: later.id.to_string(),
                            days_after_merge: u64::try_from(since(*at) / DAY).unwrap_or_default(),
                            extent: extent(tally.rewritten, lines),
                            merge_commit: card.commit.to_string(),
                            moved_lines: tally.moved,
                            pr: by.and_then(|by| by.pull.clone()),
                            repo: self.repo.to_owned(),
                            rewritten_lines: tally.rewritten,
                            scanned_at: tokens::now(),
                            scanner_version: format!("cm {}", api::VERSION),
                            who: match (by, reverted) {
                                (Some(_), _) => types::ClobberWho::Card,
                                (None, true) => types::ClobberWho::Revert,
                                (None, false) => types::ClobberWho::Session,
                            },
                        },
                    });
                }
            }
            open.extend(here.iter().map(|card| (*card, place)));
        }
        Ok((pairs, walked))
    }

    /// Marks the pairs `epoch` holds, and records the others in one write.
    async fn record(
        &self,
        own: &Id,
        epoch: &Id,
        pairs: Vec<&mut Pair>,
        dry_run: bool,
    ) -> Result<(), Error> {
        let listed = call!(
            with(own, "read")?,
            list_clobbers,
            epoch.as_str(),
            None,
            None
        )?;
        let held: BTreeSet<(String, &str)> = listed
            .candidates
            .iter()
            .map(|r| &r.candidate)
            .map(|c| (c.card.to_ascii_lowercase(), c.clobbering_commit.as_str()))
            .collect();
        // Every held pair is marked before the forge is asked, which can fail.
        let mut fresh = Vec::new();
        for pair in pairs {
            let c = &pair.candidate;
            match held.contains(&(c.card.to_ascii_lowercase(), c.clobbering_commit.as_str())) {
                true => pair.standing = Standing::Held,
                false => fresh.push(pair),
            }
        }
        for pair in &mut fresh {
            let c = &mut pair.candidate;
            if c.pr.is_none() && c.clobbering_card.is_none() {
                let commit = Oid::parse(&c.clobbering_commit).map_err(Error::Input)?;
                c.pr = forge::landed_by(self.root, self.repo, &commit)
                    .map_err(|why| Error::Input(format!("the pull request of {commit}: {why}")))?;
            }
        }
        if dry_run || fresh.is_empty() {
            return Ok(());
        }
        let body = types::ScanBody {
            candidates: fresh.iter().map(|p| p.candidate.clone()).collect(),
        };
        let reply = call!(with(epoch, "run")?, put_clobbers, epoch.as_str(), &body)?;
        if reply.candidates.len() != fresh.len() {
            return Err(Error::BadReply {
                operation: "put_clobbers",
                why: format!(
                    "{} receipts for {} pairs",
                    reply.candidates.len(),
                    fresh.len()
                ),
            });
        }
        for (pair, receipt) in fresh.into_iter().zip(reply.candidates) {
            // Another scan may have written it since the list was read.
            pair.standing = match receipt.held {
                true => Standing::Held,
                false => Standing::Recorded,
            };
        }
        Ok(())
    }
}

impl Report {
    fn plain(&self) -> String {
        let mut text = String::new();
        if !self.pairs.is_empty() {
            text.push_str("card  later commit  who  rewritten  extent  days  pair\n");
        }
        for pair in &self.pairs {
            let c = &pair.candidate;
            let who = match &c.clobbering_card {
                Some(card) => format!("{} {card}", c.who),
                None => c.who.to_string(),
            };
            let standing = match pair.standing {
                Standing::Unrecorded => "not recorded",
                Standing::Recorded => "recorded",
                Standing::Held => "already held",
            };
            text.push_str(&format!(
                "{}:{}  {}  {who}  {} of {}  {}  {}  {standing}\n",
                pair.epoch,
                c.card,
                c.clobbering_commit,
                c.rewritten_lines,
                c.card_lines,
                c.extent,
                c.days_after_merge
            ));
        }
        text.push_str(&format!(
            "{} at {}: {} cards read, {} commits walked, {} pairs over the bar, {} already held, {} cards skipped",
            self.repo,
            self.tip,
            self.cards_read,
            self.commits_walked,
            self.pairs.len(),
            self.held,
            self.skipped.values().map(Vec::len).sum::<usize>()
        ));
        for (why, cards) in &self.skipped {
            text.push_str(&format!("\n  {} {why}: {}", cards.len(), cards.join(" ")));
        }
        if self.dry_run {
            text.push_str("\ndry run: nothing was recorded");
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::{extent, types::Extent};

    #[test]
    fn an_extent_starts_at_half_and_at_nine_tenths() {
        for (rewritten, lines, found) in [
            (49, 100, Extent::Some),
            (50, 100, Extent::Most),
            (89, 100, Extent::Most),
            (90, 100, Extent::All),
            // A revert of a card that only took lines away.
            (0, 0, Extent::All),
        ] {
            assert_eq!(extent(rewritten, lines), found, "{rewritten} of {lines}");
        }
    }
}
