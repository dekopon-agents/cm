//! The floor a release of `paths` goes by: the first a successful run uploaded on the release's
//! source, or on a commit above it, because CI runs only on a push's last commit.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::{Basis, Problem, Unfloored, Uploaded};

/// A commit above the source that has shown no floor, and no run going or red, for this long is
/// quiet: every read counts against the forge's hourly limit, so a pass reads only one of them.
const QUIET: Duration = Duration::from_secs(10 * 60);

/// What the runs on one commit say.
pub(super) struct Seen {
    pub unsettled: Option<Unfloored>,
    pub uploaded: Uploaded,
}

/// Seconds since 1970.
struct Silent {
    since: u64,
    read: u64,
}

/// The commits above the source that showed neither a floor nor a run going or red.
#[derive(Default)]
pub(super) struct Above(BTreeMap<String, Silent>);

impl Above {
    /// The floor of `from`, the source and then each commit above it, oldest first. None while
    /// a run on the source, or on the commit with the floor, is going or red.
    ///
    /// Each pass reads again the quiet commit read longest ago, so a run started again long
    /// after the push still counts, and all of them before it goes by a floor above them.
    pub fn floor(
        &mut self,
        from: &[String],
        now: u64,
        mut read: impl FnMut(&str) -> Result<Seen, Problem>,
    ) -> Result<Result<Basis, Unfloored>, Problem> {
        self.0.retain(|commit, _| from.contains(commit));
        let mut quiet: Vec<(u64, String)> = (self.0.iter())
            // The source is read each pass, and may have been above an older one.
            .filter(|(commit, _)| from.first() != Some(commit))
            .filter(|(_, silent)| now.saturating_sub(silent.since) >= QUIET.as_secs())
            .map(|(commit, silent)| (silent.read, commit.clone()))
            .collect();
        quiet.sort();
        let skip: BTreeSet<String> = quiet
            .into_iter()
            .skip(1)
            .map(|(_, commit)| commit)
            .collect();
        let found = self.scan(from, &skip, now, &mut read)?;
        if found.is_ok() && !skip.is_empty() {
            return self.scan(from, &BTreeSet::new(), now, &mut read);
        }
        Ok(found)
    }

    fn scan(
        &mut self,
        from: &[String],
        skip: &BTreeSet<String>,
        now: u64,
        read: &mut impl FnMut(&str) -> Result<Seen, Problem>,
    ) -> Result<Result<Basis, Unfloored>, Problem> {
        for (i, commit) in from.iter().enumerate() {
            if skip.contains(commit) {
                continue;
            }
            let Seen {
                unsettled,
                uploaded,
            } = read(commit)?;
            let floor = match uploaded {
                Uploaded::Read { bump, run } => Some(Ok(Basis::Floor { bump, run })),
                Uploaded::Unread(why) => Some(Err(Unfloored::Unread(why))),
                Uploaded::None(_) => None,
            };
            match (unsettled, floor) {
                (Some(why), Some(_)) => return Ok(Err(why)),
                (Some(why), None) if i == 0 => return Ok(Err(why)),
                (Some(_), None) => {
                    self.0.remove(commit);
                }
                (None, Some(floor)) => return Ok(floor),
                (None, None) => {
                    let silent = self.0.entry(commit.clone()).or_insert(Silent {
                        since: now,
                        read: now,
                    });
                    silent.read = now;
                }
            }
        }
        Ok(Err(Unfloored::Missing))
    }
}

#[cfg(test)]
mod tests {
    use super::super::Bump;
    use super::*;

    const MINUTE: u64 = 60;

    /// The bump each commit's CI uploaded, by its number, and the commits a pass read.
    fn pass(
        above: &mut Above,
        from: &[String],
        minute: u64,
        floors: &[(usize, Bump)],
    ) -> (Option<Bump>, Vec<usize>) {
        let mut reads = Vec::new();
        let found = above.floor(from, minute * MINUTE, |commit| {
            let n = from.iter().position(|c| c == commit).unwrap();
            reads.push(n);
            let uploaded = floors.iter().find(|(at, _)| *at == n);
            Ok(Seen {
                unsettled: None,
                uploaded: uploaded.map_or(Uploaded::None(Vec::new()), |(_, bump)| Uploaded::Read {
                    bump: *bump,
                    run: 1,
                }),
            })
        });
        let bump = match found {
            Ok(Ok(Basis::Floor { bump, .. })) => Some(bump),
            Ok(Err(Unfloored::Missing)) => None,
            _ => panic!("neither a floor nor none"),
        };
        (bump, reads)
    }

    #[test]
    fn a_quiet_commit_is_read_again_in_turn_so_a_late_rerun_gives_its_floor() {
        let from: Vec<String> = (0..4).map(|n| format!("commit {n}")).collect();
        let mut above = Above::default();
        for minute in 0..10 {
            assert_eq!(
                pass(&mut above, &from, minute, &[]),
                (None, vec![0, 1, 2, 3])
            );
        }
        // Quiet: one of them each pass, the one read longest ago.
        for (minute, one) in [(10, 1), (11, 2), (12, 3), (13, 1)] {
            assert_eq!(pass(&mut above, &from, minute, &[]), (None, vec![0, one]));
        }
        // The cancelled run on the push's last commit is started again an hour later, and passes.
        let late = [(3, Bump::Minor)];
        let found = (60..63).find_map(|minute| pass(&mut above, &from, minute, &late).0);
        assert_eq!(found, Some(Bump::Minor));
    }

    #[test]
    fn a_floor_above_quiet_commits_is_taken_only_once_they_were_read_again() {
        let mut from: Vec<String> = (0..4).map(|n| format!("commit {n}")).collect();
        let mut above = Above::default();
        for minute in [0, 20] {
            pass(&mut above, &from, minute, &[]);
        }
        // A later push has one, and by now so does a commit below it, not next to be read.
        from.push("commit 4".to_owned());
        let floors = [(3, Bump::Minor), (4, Bump::Patch)];
        assert_eq!(pass(&mut above, &from, 21, &floors).0, Some(Bump::Minor));
    }
}
