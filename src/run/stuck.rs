//! What the status file says of each release row that failed or stands still, for `cm watch`.
//! The clocks behind it are kept in that file too, so a restart, or the newer cm a loop hands
//! off to, goes on from them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A release or deploy with work to do that stands this long at one step, or on one error, is
/// told.
const STALL: u64 = 2 * 60 * 60;

/// The version told before the release has chosen one.
const UNKNOWN: &str = "unknown";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Part {
    Release,
    Deploy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    /// The newest attempt ended failed, and no later version has succeeded.
    Failed,
    /// It has work to do and has not moved for [`STALL`].
    Stalled,
    /// It goes on once a person did something, and says what.
    Waiting,
}

/// One row's release or deploy that needs the operator.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Stuck {
    /// The row's name in the settings.
    release: String,
    part: Part,
    state: State,
    /// `X.Y.Z`, or `unknown`.
    version: String,
    /// The failure, the step or the error, on one line.
    what: String,
    /// Seconds since 1970. It names this occurrence: `cm watch` tells each once.
    since: u64,
}

/// An attempt that ended failed.
pub(super) struct Failed {
    pub version: String,
    pub what: String,
    /// None from a journal an older cm wrote.
    pub at: Option<u64>,
}

/// What a release or deploy waits for a person to do.
pub(super) struct Waits {
    pub what: String,
    /// Seconds since 1970.
    pub since: u64,
}

/// Where a pass left a release or a deploy.
pub(super) enum Stood {
    /// Nothing to do: it counts merges, waits for a newer commit after a failure or for a
    /// person ([`Report::waits`]), or is done.
    Idle,
    /// At a step. Two passes stood at the same one when `key` is the same.
    Step { key: String, what: String },
    /// On an error, which says nothing about the step it was at. Errors of one `key` are the
    /// same one, though the forge words them differently each time.
    Error { key: &'static str, what: String },
    /// The loop was told to stop before it knew. What was told stands for the next loop.
    Stopping,
}

/// What a pass says of one part of a row.
pub(super) struct Report {
    /// More than one when a deploy and a raise of the oldest accepted client both ended failed.
    pub failed: Vec<Failed>,
    /// Told at once, with no clock.
    pub waits: Option<Waits>,
    pub stood: Stood,
    pub version: Option<String>,
}

/// Both parts of a row; the deploy's only while the row has one enabled.
pub(super) struct Row {
    pub release: Report,
    pub deploy: Option<Report>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Standing {
    key: String,
    version: String,
    what: String,
    since: u64,
}

impl Standing {
    fn ripe(&self, now: u64) -> bool {
        now.saturating_sub(self.since) >= STALL
    }

    /// Keeps the clock while the key and version hold. What a ripe one says stays as it was
    /// told.
    fn go_on(was: Option<Self>, key: &str, version: &str, what: String, now: u64) -> Self {
        match was {
            Some(was) if was.key == key && was.version == version => {
                let what = if was.ripe(now) { was.what } else { what };
                Self { what, ..was }
            }
            _ => Self {
                key: key.to_owned(),
                version: version.to_owned(),
                what,
                since: now,
            },
        }
    }
}

/// The step a part stands at and the error it stands on. An error between two passes at one
/// step does not restart the step's clock.
#[derive(Default, Deserialize, Serialize)]
struct Clock {
    step: Option<Standing>,
    error: Option<Standing>,
}

impl Clock {
    /// Moves on to where the pass left the part, and gives each standing that is ripe. An
    /// outage is told beside the step it hides: whoever was told of the step long ago has not
    /// heard of it.
    fn observe(
        &mut self,
        stood: Stood,
        version: &str,
        now: u64,
    ) -> impl Iterator<Item = &Standing> {
        match stood {
            Stood::Idle => *self = Self::default(),
            Stood::Stopping => {}
            Stood::Step { key, what } => {
                self.step = Some(Standing::go_on(
                    self.step.take(),
                    &key,
                    version,
                    one_line(&what),
                    now,
                ));
                self.error = None;
            }
            Stood::Error { key, what } => {
                self.error = Some(Standing::go_on(
                    self.error.take(),
                    key,
                    version,
                    one_line(&what),
                    now,
                ));
            }
        }
        [&self.step, &self.error]
            .into_iter()
            .flatten()
            .filter(move |standing| standing.ripe(now))
    }
}

/// The status file's two fields on releases.
#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Releases {
    /// What `cm watch` tells.
    #[serde(default, rename = "releases")]
    pub stuck: Vec<Stuck>,
    /// How long each row's release, then its deploy, has stood where it is.
    #[serde(default, rename = "release_clocks")]
    clocks: BTreeMap<String, [Clock; 2]>,
}

/// `text` on one line, its runs of white space made one space.
pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Releases {
    /// Forgets every row the settings no longer have.
    pub(super) fn keep(&mut self, rows: &[&str]) {
        self.stuck.retain(|s| rows.contains(&s.release.as_str()));
        self.clocks.retain(|name, _| rows.contains(&name.as_str()));
    }

    pub(super) fn observe(&mut self, name: &str, row: Row, now: u64) {
        let (was, others): (Vec<_>, Vec<_>) = std::mem::take(&mut self.stuck)
            .into_iter()
            .partition(|s| s.release == name);
        self.stuck = others;
        let [release, deploy] = self.clocks.entry(name.to_owned()).or_default();
        for (part, clock, report) in [
            (Part::Release, release, Some(row.release)),
            (Part::Deploy, deploy, row.deploy),
        ] {
            let Some(report) = report else {
                *clock = Clock::default();
                continue;
            };
            let stuck = |state, version: &str, what: &str, since| Stuck {
                release: name.to_owned(),
                part,
                state,
                version: version.to_owned(),
                what: what.to_owned(),
                since,
            };
            for failed in report.failed {
                // An older journal gives no time: when it was first told stands in.
                let since = failed.at.unwrap_or_else(|| {
                    was.iter()
                        .find(|s| {
                            (s.part, s.state) == (part, State::Failed)
                                && s.version == failed.version
                        })
                        .map_or(now, |s| s.since)
                });
                let what = one_line(&failed.what);
                self.stuck
                    .push(stuck(State::Failed, &failed.version, &what, since));
            }
            let version = report.version.as_deref().unwrap_or(UNKNOWN);
            if let Some(Waits { what, since }) = report.waits {
                let what = one_line(&what);
                self.stuck
                    .push(stuck(State::Waiting, version, &what, since));
            }
            for ripe in clock.observe(report.stood, version, now) {
                self.stuck
                    .push(stuck(State::Stalled, &ripe.version, &ripe.what, ripe.since));
            }
        }
    }

    /// A pass that could not reach any row, for an error of the settings or a journal: their
    /// releases stand on it, and what failed stays told. `rows` are those the settings name;
    /// when they name none that reads, the rows known.
    pub(super) fn unprepared(&mut self, mut rows: Vec<String>, why: &str, now: u64) {
        if rows.is_empty() {
            rows.extend(self.clocks.keys().cloned());
        }
        for name in rows {
            self.stuck.retain(|s| {
                s.release != name || (s.part, s.state) != (Part::Release, State::Stalled)
            });
            let stood = Stood::Error {
                key: "settings",
                what: why.to_owned(),
            };
            let [release, _] = self.clocks.entry(name.clone()).or_default();
            for ripe in release.observe(stood, UNKNOWN, now) {
                self.stuck.push(Stuck {
                    release: name.clone(),
                    part: Part::Release,
                    state: State::Stalled,
                    version: ripe.version.clone(),
                    what: ripe.what.clone(),
                    since: ripe.since,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(stood: Stood, version: Option<&str>) -> Row {
        Row {
            release: Report {
                failed: Vec::new(),
                waits: None,
                stood,
                version: version.map(str::to_owned),
            },
            deploy: None,
        }
    }

    fn step(key: &str) -> Row {
        row(
            Stood::Step {
                key: key.to_owned(),
                what: format!("waiting at {key}"),
            },
            Some("0.2.0"),
        )
    }

    fn error(what: &str) -> Row {
        let what = what.to_owned();
        row(Stood::Error { key: "forge", what }, None)
    }

    fn told(releases: &Releases) -> Vec<(&str, &str, u64)> {
        releases
            .stuck
            .iter()
            .map(|s| (s.version.as_str(), s.what.as_str(), s.since))
            .collect()
    }

    #[test]
    fn a_step_is_told_at_two_hours_and_an_error_between_does_not_restart_it() {
        let mut releases = Releases::default();
        releases.observe("app", step("a"), 0);
        releases.observe("app", error("one 502"), STALL / 2);
        releases.observe("app", step("a"), STALL - 1);
        assert!(told(&releases).is_empty());
        releases.observe("app", step("a"), STALL);
        assert_eq!(told(&releases), [("0.2.0", "waiting at a", 0)]);
        // An outage after it adds nothing until it has lasted two hours itself. Then both are
        // told, each as it was, until the next step clears them.
        let began = STALL + 1;
        for now in [began, began + STALL - 1] {
            releases.observe("app", error("down"), now);
            assert_eq!(told(&releases), [("0.2.0", "waiting at a", 0)]);
        }
        for later in [0, 60] {
            releases.observe("app", error("down"), began + STALL + later);
            let both = [("0.2.0", "waiting at a", 0), ("unknown", "down", began)];
            assert_eq!(told(&releases), both);
        }
        // A pass cut short by a stop looked at nothing.
        releases.observe("app", row(Stood::Stopping, None), began + STALL + 90);
        assert_eq!(told(&releases).len(), 2);
        releases.observe("app", step("b"), began + STALL + 120);
        assert!(told(&releases).is_empty());
    }

    #[test]
    fn an_outage_is_told_beside_a_deploys_overdue_step_too() {
        let deploy = |stood| Row {
            deploy: Some(Report {
                failed: Vec::new(),
                waits: None,
                stood,
                version: Some("0.2.0".to_owned()),
            }),
            ..row(Stood::Idle, None)
        };
        let mut releases = Releases::default();
        for now in [0, STALL] {
            releases.observe("app", deploy(step("a").release.stood), now);
        }
        for now in [STALL + 1, 2 * STALL + 1] {
            releases.observe("app", deploy(error("down").release.stood), now);
        }
        assert!(releases.stuck.iter().all(|s| s.part == Part::Deploy));
        let both = [("0.2.0", "waiting at a", 0), ("0.2.0", "down", STALL + 1)];
        assert_eq!(told(&releases), both);
    }

    #[test]
    fn a_pass_that_cannot_prepare_is_an_error_of_each_row_and_keeps_what_failed() {
        let mut releases = Releases::default();
        let mut failed = step("a");
        failed.release.failed.push(Failed {
            version: "0.1.0".to_owned(),
            what: "refused".to_owned(),
            at: Some(5),
        });
        releases.observe("app", failed, 0);
        let row = || vec!["app".to_owned()];
        releases.unprepared(row(), "damaged", 10);
        assert_eq!(told(&releases), [("0.1.0", "refused", 5)]);
        // Once each: the settings naming no row stand for the rows known.
        for (rows, now) in [(row(), 10 + STALL), (Vec::new(), 20 + STALL)] {
            releases.unprepared(rows, "damaged", now);
            let all = [
                ("0.1.0", "refused", 5),
                ("0.2.0", "waiting at a", 0),
                ("unknown", "damaged", 10),
            ];
            assert_eq!(told(&releases), all);
        }
    }

    #[test]
    fn one_error_is_told_as_first_ripe_however_the_forge_words_it() {
        let mut releases = Releases::default();
        releases.observe("app", error("request 1\nrefused"), 0);
        releases.observe("app", error("request 2\nrefused"), STALL - 1);
        assert!(told(&releases).is_empty());
        for (n, now) in [(3, STALL), (4, STALL + 60)] {
            releases.observe("app", error(&format!("request {n}")), now);
            assert_eq!(told(&releases), [("unknown", "request 2 refused", 0)]);
        }
        releases.observe("app", row(Stood::Idle, None), STALL + 120);
        releases.observe("app", error("request 5"), STALL + 180);
        assert!(told(&releases).is_empty());
    }

    #[test]
    fn a_failure_an_older_cm_recorded_keeps_the_time_it_was_first_told() {
        let mut releases = Releases::default();
        for now in [10, 20] {
            let mut failed = row(Stood::Idle, None);
            failed.release.failed.push(Failed {
                version: "0.2.0".to_owned(),
                what: "refused".to_owned(),
                at: None,
            });
            releases.observe("app", failed, now);
            assert_eq!(told(&releases), [("0.2.0", "refused", 10)]);
        }
        releases.keep(&["other"]);
        assert!(told(&releases).is_empty());
    }
}
