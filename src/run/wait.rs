//! Remember lane holds and read failures independently across loop passes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::num::NonZeroUsize;

use super::{gauge::Account, stamp};
use crate::api::types;
use crate::id::same;

#[derive(PartialEq, Eq)]
enum Reason {
    Ceiling(NonZeroUsize, u64),
    Weekly(String),
    Fault,
    MissingShip,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Read {
    Demand,
    Events,
    Board,
    Spend,
}

#[derive(Default)]
pub(super) struct Notices {
    lanes: BTreeMap<String, Reason>,
    failed: BTreeSet<Read>,
    unread: BTreeSet<String>,
    // The reset position for which we already announced the hold.
    held_since_reset: Option<u64>,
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
                    Read::Spend => "spend",
                };
                tracing::info!("cm run: {name}: {}. Skipping starts", one_line(error));
            }
            Err(_) => {}
        }
    }

    pub(super) fn refresh_spend(&mut self, limit: Option<f64>) {
        let Some(limit) = limit else {
            self.held_since_reset = None;
            self.failed.remove(&Read::Spend);
            return;
        };
        let reading = crate::spend::current();
        self.read(Read::Spend, &reading);
        let Ok((reset, amount)) = reading else {
            return;
        };
        if amount < limit {
            self.held_since_reset = None;
        } else if self.held_since_reset != Some(reset) {
            self.held_since_reset = Some(reset);
            // Keep the literal prefix while respecting the loop's log filter.
            if tracing::enabled!(tracing::Level::INFO) {
                eprintln!(
                    "cm run: owner note: spent ${amount:.2} (limit ${limit:.2}). No new starts. Run cm spend to inspect and cm spend reset to resume."
                );
            }
        }
    }

    pub(super) fn spend_held(&self) -> bool {
        self.held_since_reset.is_some() || self.failed.contains(&Read::Spend)
    }

    pub(super) fn gauge<T, E: Display>(&mut self, account: Account<'_>, reading: &Result<T, E>) {
        let account = account.to_string();
        match reading {
            Err(error) if self.unread.insert(account.clone()) => {
                tracing::info!(
                    account,
                    "cm run: owner note: codexbar failed to read the {account} weekly gauge twice ({}). \
                     No new starts on {account} until the gauge reads again, even with push_through.",
                    one_line(error)
                );
            }
            Ok(_) if self.unread.remove(&account) => {
                tracing::info!(account, "cm run: {account} weekly gauge reads again");
            }
            _ => {}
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
            let account = match &reason {
                Reason::Weekly(account) => Some(account.as_str()),
                _ => None,
            };
            tracing::info!(lane, account, "cm run: {lane} held ({})", one_line(detail));
            self.lanes.insert(key, reason);
        }
    }

    pub(super) fn missing_ship(&mut self, lane: &str) {
        self.say(
            lane,
            Reason::MissingShip,
            "set checkout and logs in [lanes.ship], or use [repositories] and ship logs",
        );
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
