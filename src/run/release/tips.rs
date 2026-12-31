//! A tip can rule out a new merge. Only a full read can establish a zero count.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::{Class, Data, Failed, Release, Settings, forge, git, state};

struct Zero {
    settings: toml::Value,
    head: String,
    checked: Duration,
}

#[derive(Default)]
pub(in crate::run) struct Settled(BTreeMap<String, Zero>);

impl Settled {
    /// Forget a row before trying its full read. A failed read must get another turn
    /// even if main goes back to the last commit we counted.
    pub(in crate::run) fn begin(
        &mut self,
        rows: &[Release],
        table: Option<&Settings>,
        elapsed: Duration,
        cancelled: &AtomicBool,
    ) {
        let mut previous = std::mem::take(&mut self.0);
        let Some(table) = table.filter(|_| !rows.is_empty()) else {
            return;
        };
        let repos = rows
            .iter()
            .map(|r| r.repository.to_ascii_lowercase())
            .collect();
        let tips = match tips(repos, cancelled) {
            Ok(tips) => tips,
            Err(why) => {
                if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                    self.0 = previous;
                    return;
                }
                tracing::warn!("cm run: cannot check main tips, reading all releases: {why}");
                return;
            }
        };
        for (index, row) in rows.iter().enumerate() {
            if let Some(zero) = previous.remove(&row.name)
                && table.get(&row.name) == Some(&zero.settings)
                && !due(zero.checked, elapsed, index, rows.len())
                && let Some(tip) = tips.get(&row.repository.to_ascii_lowercase())
                && tip.as_str() == zero.head
            {
                self.0.insert(row.name.clone(), zero);
            }
        }
    }

    /// The journals are reloaded each pass. A pending write or webhook takes priority.
    pub(super) fn waiting(&mut self, row: &Release, files: &state::Files) -> bool {
        let kept = files.releases.get(&row.name);
        if kept.is_some_and(super::Kept::in_flight)
            || !row.plain(kept)
            || kept.is_some_and(|k| k.ended.iter().any(|e| e.untold.is_some()))
        {
            self.0.remove(&row.name);
            return false;
        }
        self.0.contains_key(&row.name)
    }

    pub(in crate::run) fn counted_zero(
        &mut self,
        name: &str,
        head: String,
        table: &mut Settings,
        checked: Duration,
    ) {
        if let Some(settings) = table.remove(name) {
            self.0.insert(
                name.to_owned(),
                Zero {
                    settings,
                    head,
                    checked,
                },
            );
        }
    }
}

/// Give each row a slot on a repeating half-hour clock. Leave the first ten minutes
/// after startup free of rechecks. A slow or missed pass still crosses the slot.
fn due(checked: Duration, elapsed: Duration, index: usize, count: usize) -> bool {
    const PERIOD: u64 = 30 * 60;
    let offset = (20 * 60 * index / count) as u64;
    let round = |time: Duration| (time.as_secs() + offset) / PERIOD;
    round(checked) != round(elapsed)
}

/// GitHub repository names are case insensitive. Number the aliases, since a
/// repository name need not be a GraphQL identifier.
fn tips(
    repos: BTreeSet<String>,
    cancelled: &AtomicBool,
) -> Result<BTreeMap<String, git::Oid>, Failed> {
    let mut query = String::from("query=query ReleaseTips {");
    for (i, repo) in repos.iter().enumerate() {
        let Some((owner, name)) = repo.split_once('/') else {
            continue;
        };
        let owner = serde_json::Value::from(owner);
        let name = serde_json::Value::from(name);
        query.push_str(&format!(
            r#" r{i}: repository(owner: {owner}, name: {name}) {{ main: ref(qualifiedName: "refs/heads/main") {{ target {{ oid }} }} }}"#
        ));
    }
    query.push_str(" }");
    let text = forge::read_until(Class::Local, &["api", "graphql", "-f", &query], cancelled)?;
    let data: Data<BTreeMap<String, serde_json::Value>> = forge::read(&text, "release tips")?;
    let mut tips = BTreeMap::new();
    for (i, repo) in repos.into_iter().enumerate() {
        let oid = data
            .data
            .get(&format!("r{i}"))
            .and_then(|r| r["main"]["target"]["oid"].as_str());
        if let Some(oid) = oid {
            match git::Oid::parse(oid) {
                Ok(tip) => {
                    tips.insert(repo, tip);
                }
                Err(why) => tracing::warn!("cm run: reading main of {repo}: {why}"),
            }
        }
    }
    Ok(tips)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_reads_are_staggered_and_repeat_after_thirty_minutes() {
        let minute = |m: u64| Duration::from_secs(m * 60);
        let mut seen = BTreeSet::new();
        for row in 0..12 {
            let mut last = Duration::ZERO;
            let mut reads = Vec::new();
            for m in 1..=60 {
                if due(last, minute(m), row, 12) {
                    last = minute(m);
                    reads.push(m);
                }
            }
            assert_eq!(reads.len(), 2);
            assert_eq!(reads[1] - reads[0], 30);
            assert!(seen.insert(reads[0]));
            assert!(due(Duration::ZERO, minute(31), row, 12));
        }
    }
}
