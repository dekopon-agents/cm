//! Only the last reason printed for each lane survives a successful pass.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::num::NonZeroUsize;

use super::gauge::{Refusal, WeeklyHold};
use super::stamp;
use crate::api::types;
use crate::id::same;

#[derive(PartialEq, Eq)]
enum Reason {
    Ceiling(NonZeroUsize, u64),
    Weekly(String, Option<Refusal>),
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

    pub(super) fn clear_weekly(&mut self, lane: &str) {
        let key = lane.to_ascii_lowercase();
        if matches!(self.lanes.get(&key), Some(Reason::Weekly(..))) {
            self.lanes.remove(&key);
        }
    }

    pub(super) fn weekly(&mut self, lane: &str, account: impl Display, hold: &WeeklyHold) {
        self.say(
            lane,
            Reason::Weekly(account.to_string(), hold.refusal.clone()),
            format_args!("{account} weekly gauge: {}", hold.detail),
        );
    }

    pub(super) fn ceiling(&mut self, lane: &str, limit: NonZeroUsize, until: u64) {
        self.say(
            lane,
            Reason::Ceiling(limit, until),
            format_args!(
                "hourly ceiling {limit} for wasted starts, frees by {}",
                stamp(until)
            ),
        );
    }
}
