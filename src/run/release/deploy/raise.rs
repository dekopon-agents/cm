//! The raise of the oldest client the app accepts, in a deploy of its own that changes one pin
//! line. A release's own deploy never touches that line: an app that refused clients older than
//! one the loop does not run yet would refuse the loop itself.
//!
//! The value is the oldest release of the client's row that reads the deployed release's
//! document, as does every release after it. It goes out once the loop has run it, or a newer
//! one, for [`SETTLED`] and nothing older since: the workers it started on an older version have
//! finished by then. That is asked again before each write until the line is merged. From there it
//! is a deploy like any other, whose release is the one already running.

use serde::{Deserialize, Serialize};

use super::super::{Failed, Gh, Release, Version, now, state};
use super::{
    Client, Deployer, ENDED, Kept, Pin, Problem, Settings, Step, Store, Tagged, Unusable, holds,
    pins::Snapshot,
};
use crate::error::Error;

/// What the raise fills its templates with.
const HOLE: &str = "{client}";
/// How long the loop must have run a client before the app refuses older ones.
pub(super) const SETTLED_HOURS: u64 = 6;
const SETTLED: u64 = SETTLED_HOURS * 60 * 60;

/// A version of cm the loop ran, and since when it has run that one or a newer one, in Unix
/// seconds. A list of them goes up in both: a start on an older version drops every newer one,
/// and has run since the first of those did.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Ran {
    version: Version,
    since: u64,
}

/// Keeps that the loop deploying the release `name` runs cm `running`.
pub(in crate::run::release) fn ran(
    file: &mut state::File<Kept>,
    name: &str,
    running: Version,
) -> Result<(), Error> {
    let mut kept = file.get(name).cloned().unwrap_or_default();
    if !note(&mut kept.ran, running, now()) {
        return Ok(());
    }
    file.put(name, kept)
}

/// Adds `running` at `now`; false when `ran` already ends with it.
fn note(ran: &mut Vec<Ran>, running: Version, now: u64) -> bool {
    if ran.last().is_some_and(|last| last.version == running) {
        return false;
    }
    let kept = ran.partition_point(|had| had.version <= running);
    let since = ran.drain(kept..).next().map_or(now, |newer| newer.since);
    if ran.last().is_none_or(|last| last.version < running) {
        ran.push(Ran {
            version: running,
            since,
        });
    }
    // The oldest goes once the one after it says as much: that it settled too.
    while ran.len() > ENDED && longest(&ran[1..2], now).is_some() {
        ran.remove(0);
    }
    true
}

/// The newest version the loop, now cm `running`, has run, or a newer one, for [`SETTLED`]. None
/// when `ran` does not end with `running`: its start was not kept, so the times say nothing.
pub(super) fn settled(ran: &[Ran], running: Version, now: u64) -> Option<Version> {
    ran.last().filter(|last| last.version == running)?;
    longest(ran, now)
}

/// The newest version of `ran` that settled by `now`.
fn longest(ran: &[Ran], now: u64) -> Option<Version> {
    ran.iter()
        .rev()
        .find(|had| now.saturating_sub(had.since) >= SETTLED)
        .map(|had| had.version)
}

/// The version in the one line of `text` that `template` writes. None when no line or several
/// are like it, or it holds no `X.Y.Z`.
fn read(template: &str, text: &str) -> Option<Version> {
    let (before, after) = template.trim().split_once(HOLE)?;
    let mut found = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix(before)?.strip_suffix(after));
    let version = Version::parse(found.next()?)?;
    found.next().is_none().then_some(version)
}

/// `template` with `client` in its hole.
fn fill(template: &str, client: Version) -> String {
    template.replace(HOLE, &client.to_string())
}

impl Client {
    /// What no raise for the release `name` could run with.
    pub(super) fn problems(&self, name: &str) -> Vec<String> {
        let mut problems = Vec::new();
        if self.line.as_ref().is_some_and(|text| !text.contains(HOLE)) {
            problems.push(format!(
                "[release.{name}.deploy.client]: line must hold {HOLE}, the client's version"
            ));
        }
        problems
    }
}

pub(super) fn previous(s: &Settings, text: &str) -> Option<String> {
    let line = s.client.as_ref()?.line.as_ref()?;
    Some(fill(line, read(line, text)?))
}

impl Deployer {
    pub(super) fn raise(
        &mut self,
        release: &Release,
        s: &Settings,
        source: &Gh<'_>,
        snapshot: &Snapshot,
        store: &Store<'_>,
    ) -> Result<Option<Result<Pin, Step>>, Problem> {
        let Some(settings) = &s.client else {
            return Ok(None);
        };
        let (Some(line), Some(row)) = (&settings.line, release.client(store.rows)) else {
            return Ok(None);
        };
        let Some(last) = store.kept.ended.last().cloned() else {
            return Ok(None);
        };
        let tag = last.tag;
        let unraised = |why: String| Ok(Some(Err(Step::Unraised(why))));
        let Some(runs) = last.passed else {
            return unraised(format!(
                "{tag}, the newest release deployed, is not known to have passed its live check"
            ));
        };
        let Snapshot { head: main, text } = snapshot;
        let Some(was) = read(line, text) else {
            return unraised(format!(
                "{} on {} at {main} has no one line that reads as {line:?}",
                s.file, s.repository
            ));
        };
        let Some(settled) =
            settled(&store.kept.ran, store.running, now()).filter(|settled| *settled > was)
        else {
            return unraised(format!(
                "it is {was}, and this loop has not run a newer cm for {SETTLED_HOURS} hours"
            ));
        };
        let mut lines = runs.lines(s, release.bare(&tag));
        if !holds(text, &lines) {
            return unraised(format!(
                "main at {main} no longer pins {tag}, the newest release deployed"
            ));
        }
        let minimum = match &self.minimum {
            Some((core, pinned, oldest)) if core == &tag && *pinned == was => oldest.clone(),
            _ => {
                let oldest = self.oldest(settings, source, &tag, row, was)?;
                self.minimum = Some((tag.clone(), was, oldest.clone()));
                oldest
            }
        };
        let client = match minimum {
            Ok(client) if client > was => client,
            Ok(_) => {
                return unraised(format!("it is {was}, and every release since reads {tag}"));
            }
            Err(why) => return unraised(why),
        };
        if settled < client {
            return unraised(format!(
                "this loop has not run cm {client} or newer for {SETTLED_HOURS} hours"
            ));
        }
        let failed =
            |raise: &super::Ended| raise.failed.is_some() && raise.tag == client.to_string();
        if store.kept.raised.iter().any(failed) {
            return unraised(format!(
                "the raise to {client} failed, and is not tried again for that version"
            ));
        }
        lines.push(fill(line, client));
        Ok(Some(Ok(Pin {
            name: release.name.clone(),
            file: s.file.clone(),
            raise: Some(client),
            chart_version: runs.chart_version,
            digest: runs.digest,
            lines,
            back: None,
            core: tag,
        })))
    }

    /// The oldest release of `row` that reads the document the release `core` serves, as does
    /// every one after it, or why there is none. Goes down from the newest and stops at the
    /// first that cannot, or at one that is `was` or older. A tag with no GitHub release is no
    /// release, and one with no document cannot read it.
    fn oldest(
        &mut self,
        settings: &Client,
        source: &Gh<'_>,
        core: &str,
        row: &Release,
        was: Version,
    ) -> Result<Result<Version, String>, Problem> {
        let theirs = Gh {
            cancelled: source.cancelled,
            repo: &row.repository,
        };
        let mut oldest = Err(format!("{} has no release", settings.row));
        for (version, tag) in theirs.tags(&row.tag_prefix)?.into_iter().rev() {
            let client = Tagged {
                repository: &row.repository,
                tag: &tag.name,
            };
            let named = [row.repository.clone(), tag.name.clone()];
            if !self.published.contains(&named) {
                if !theirs.has_release(&tag.name)? {
                    continue;
                }
                self.published.insert(named);
            }
            let why = match self.judge(settings, source, core, &client) {
                Ok([]) => {
                    oldest = Ok(version);
                    if version <= was {
                        break;
                    }
                    continue;
                }
                Ok([why, ..]) => why.clone(),
                Err([Some(unread @ Unusable::Unread { .. }), _])
                | Err([_, Some(unread @ Unusable::Unread { .. })]) => {
                    return Err(Failed::Other(unread.to_string()).into());
                }
                Err([_, Some(Unusable::None(why))]) => return Ok(Err(why)),
                Err([ours, None]) => ours.map(|none| none.to_string()).unwrap_or_default(),
            };
            if oldest.is_err() {
                oldest = Err(format!(
                    "{}, the newest release of {}, cannot read {core}: {why}",
                    tag.name, settings.row
                ));
            }
            break;
        }
        Ok(oldest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(minor: u64) -> Version {
        Version::new(0, minor, 0)
    }

    #[test]
    fn the_time_of_a_version_counts_for_older_ones_and_starts_again_below_it() {
        let mut ran = Vec::new();
        assert!(note(&mut ran, v(4), 0));
        assert!(!note(&mut ran, v(4), 10));
        assert!(note(&mut ran, v(6), SETTLED - 1));
        assert_eq!(settled(&ran, v(6), SETTLED - 1), None);
        // 0.4.0 or newer ran the whole time, 0.6.0 a second of it.
        assert_eq!(settled(&ran, v(6), SETTLED), Some(v(4)));
        // A clock set back only waits.
        assert_eq!(settled(&ran, v(6), 0), None);
        // Back to one between them, never run before: 0.6.0's time counts for it.
        assert!(note(&mut ran, v(5), SETTLED + 7));
        assert_eq!(settled(&ran, v(5), 2 * SETTLED - 2), Some(v(4)));
        assert_eq!(settled(&ran, v(5), 2 * SETTLED - 1), Some(v(5)));
        // Below them all, theirs counts for it alone: the newer ones start again.
        assert!(note(&mut ran, v(3), 2 * SETTLED));
        assert_eq!(settled(&ran, v(3), 2 * SETTLED), Some(v(3)));
        assert!(note(&mut ran, v(4), 2 * SETTLED + 5));
        assert_eq!(settled(&ran, v(4), 3 * SETTLED + 4), Some(v(3)));
        assert_eq!(settled(&ran, v(4), 3 * SETTLED + 5), Some(v(4)));
    }

    #[test]
    fn nothing_settled_while_the_start_of_the_running_version_is_not_kept() {
        let mut ran = Vec::new();
        note(&mut ran, v(6), 0);
        assert_eq!(settled(&ran, v(6), SETTLED), Some(v(6)));
        // The write that says 0.4.0 runs failed.
        assert_eq!(settled(&ran, v(4), SETTLED), None);
        assert_eq!(settled(&[], v(4), SETTLED), None);
    }

    #[test]
    fn only_versions_that_say_nothing_more_are_forgotten() {
        let mut ran = Vec::new();
        // Many releases in less than six hours: the first is what settles.
        for minor in 0..40 {
            note(&mut ran, v(minor), minor);
        }
        assert_eq!(ran.len(), 40);
        assert_eq!(settled(&ran, v(39), SETTLED), Some(v(0)));
        note(&mut ran, v(40), 2 * SETTLED);
        assert_eq!(ran.len(), ENDED);
        assert_eq!(settled(&ran, v(40), 2 * SETTLED), Some(v(39)));
    }

    #[test]
    fn the_line_reads_only_when_one_line_holds_a_version() {
        let line = "oldestClient: {client}";
        let text = "# oldestClient: 0.1.0\nappVersion: 0.9.0\n  oldestClient: 0.3.0\n";
        assert_eq!(read(line, text), Some(v(3)));
        assert_eq!(read("oldestClient: \"{client}\"", text), None);
        assert_eq!(
            read("oldest: \"{client}\" # x", "oldest: \"0.3.0\" # x"),
            Some(v(3))
        );
        assert_eq!(read(line, "oldestClient: latest"), None);
        assert_eq!(read(line, "appVersion: 0.9.0"), None);
        assert_eq!(read(line, &format!("{text}oldestClient: 0.3.0\n")), None);
    }
}
