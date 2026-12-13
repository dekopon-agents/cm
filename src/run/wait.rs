//! Only the last reason printed for each lane survives a successful pass.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::num::NonZeroUsize;

use super::{history::CeilingRelease, stamp};
use crate::api::types;
use crate::id::same;

#[derive(PartialEq, Eq)]
enum Reason {
    Ceiling(NonZeroUsize, CeilingRelease),
    Weekly(String),
    Fault,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Read {
    Demand,
    Events,
    Board,
}

#[derive(Default)]
pub(super) struct Notices {
    lanes: BTreeMap<String, Reason>,
    failed: BTreeSet<Read>,
}

fn one_line(detail: impl Display) -> String {
    detail
        .to_string()
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
}

impl Notices {
    pub(super) fn read<T, E: Display>(&mut self, read: Read, result: &Result<T, E>) {
        match result {
            Ok(_) => {
                self.failed.remove(&read);
            }
            Err(error) if self.failed.insert(read) => {
                let name = match read {
                    Read::Demand => "demand",
                    Read::Events => "events",
                    Read::Board => "board",
                };
                eprintln!("cm run: {name}: {}. Skipping starts", one_line(error));
            }
            Err(_) => {}
        }
    }

    pub(super) fn demand(&mut self, rows: &[types::LaneDemand]) {
        self.lanes.retain(|lane, _| {
            rows.iter()
                .any(|row| same(&row.lane, lane) && !row.claimable.is_empty())
        });
    }

    pub(super) fn started(&mut self, lane: &str) {
        self.lanes.remove(&lane.to_ascii_lowercase());
    }

    fn say(&mut self, lane: &str, reason: Reason, detail: impl Display) {
        let key = lane.to_ascii_lowercase();
        if self.lanes.get(&key) != Some(&reason) {
            eprintln!("cm run: {lane} held ({})", one_line(detail));
            self.lanes.insert(key, reason);
        }
    }

    pub(super) fn fault(&mut self, lane: &str, error: impl Display) {
        self.say(lane, Reason::Fault, format_args!("fault: {error}"));
    }

    pub(super) fn weekly(&mut self, lane: &str, account: impl Display, detail: &str) {
        self.say(
            lane,
            Reason::Weekly(account.to_string()),
            format_args!("{account} weekly gauge: {detail}"),
        );
    }

    pub(super) fn ceiling(&mut self, lane: &str, limit: NonZeroUsize, release: CeilingRelease) {
        let detail = match release {
            CeilingRelease::Waste { until } => {
                format!(
                    "hourly ceiling {limit} wasted starts, frees at {}",
                    stamp(until)
                )
            }
            CeilingRelease::Reservations { until } => format!(
                "hourly ceiling {limit}, slots reserved for unresolved starts, frees by {} or as starts resolve",
                stamp(until)
            ),
            CeilingRelease::Mixed {
                waste_until,
                reserved_until,
            } => format!(
                "hourly ceiling {limit} wasted starts, waste frees at {}, reservations may hold until {}",
                stamp(waste_until),
                stamp(reserved_until)
            ),
        };
        self.say(lane, Reason::Ceiling(limit, release), detail);
    }
}
