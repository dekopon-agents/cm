//! Evidence missing from a checkout or run history is unknown, never a
//! measurement of zero. Only positive evidence puts an answer in the aged group.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::{
    CardFiles, Client, Ctx, Error, Id, api, call, git, named_table, parse_table, same, setting,
    types, wishes,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use types::{StudyLine, StudyRevision};

/// The endpoint's time bound is inclusive. Keep only the ids needed to
/// deduplicate pages and let a count stop at its target.
pub(super) async fn runs(
    read: &Client,
    epoch: &Id,
    lane: &str,
    since: u64,
    mut visit: impl FnMut(&types::Run) -> bool,
) -> Result<(), Error> {
    let mut after = None;
    let mut cursors = BTreeSet::new();
    let mut seen = BTreeSet::new();
    loop {
        let page = call!(
            read,
            list_runs,
            epoch.as_str(),
            after.as_deref(),
            None,
            None,
            Some(since),
            Some(lane)
        )?;
        for run in page.runs {
            if same(&run.epoch, epoch.as_str())
                && same(&run.stage, lane)
                && run.ended >= since
                && seen.insert(run.id.clone())
                && !visit(&run)
            {
                return Ok(());
            }
        }
        let Some(next) = page.next else {
            return Ok(());
        };
        if !cursors.insert(next.clone()) {
            return Err(Error::BadReply {
                operation: "list_runs",
                why: "repeated page cursor".into(),
            });
        }
        if cursors.len() == super::MAX_PAGES {
            return Err(Error::Input(format!(
                "stopped after {} pages of {lane} runs",
                cursors.len()
            )));
        }
        after = Some(next);
    }
}

struct Main {
    root: PathBuf,
    tip: git::Oid,
    lanes: Option<String>,
}

impl Main {
    fn read(ctx: &Ctx, lanes: Option<&Path>) -> Result<Self, Error> {
        // Only a read may fall back to the current checkout.
        let named = named_table(ctx, lanes)?;
        let path = match &named {
            Some(path) => path.clone(),
            None => git::folder(Path::new("."))?.0.join("lanes.toml"),
        };
        let root = CardFiles::beside(&path)?.root;
        let tip = git::card_tip(&root)?;
        let (_, relative) = git::locate(&path)?;
        let lanes = (named.is_some() || git::files(&root, &tip, &relative)?.contains(&relative))
            .then_some(relative);
        Ok(Self { root, tip, lanes })
    }

    fn rule(&self, name: &str, commit: &str) -> Result<String, Error> {
        let oid = git::Oid::parse(commit).map_err(Error::Input)?;
        let path = if let Some(lanes) = &self.lanes {
            let file = git::revision(&self.root, lanes, &oid)?;
            let table = parse_table(&file.text, &format!("{oid}:{lanes}"))?;
            table
                .recipes
                .iter()
                .find(|r| same(&format!("{}/{}", r.kind, r.id), name))
                .map(|r| r.path.clone())
                .ok_or_else(|| Error::Input(format!("no [files] entry for {name}")))?
        } else {
            let id = name.strip_prefix("rule/").unwrap_or(name);
            let file = format!("{id}.md");
            let matches: Vec<_> = git::files(&self.root, &oid, "")?
                .into_iter()
                .filter(|p| p.rsplit('/').next() == Some(&file))
                .collect();
            match matches.as_slice() {
                [path] => path.clone(),
                _ => {
                    return Err(Error::Input(format!(
                        "no unique {file} at {oid}. Give --lanes FILE"
                    )));
                }
            }
        };
        Ok(git::revision(&self.root, &path, &oid)?.text)
    }
}

/// A moved word isn't new. Each occurrence in the old text can account for
/// one occurrence in the new text.
fn new_words(old: &str, new: &str) -> (usize, usize) {
    let mut left = HashMap::new();
    for word in old.split_whitespace() {
        *left.entry(word).or_insert(0usize) += 1;
    }
    let (mut added, mut total) = (0, 0);
    for word in new.split_whitespace() {
        total += 1;
        match left.get_mut(word) {
            Some(n) if *n > 0 => *n -= 1,
            _ => added += 1,
        }
    }
    (added, total)
}

#[derive(Default, Serialize)]
struct Comparison {
    reasons: Vec<String>,
    unavailable: Vec<String>,
}

// Re-registering the same answer with an edited header keeps the original
// evidence. Missing values on either side must remain visible as well.
fn settings(rev: &StudyRevision) -> BTreeSet<&String> {
    rev.steers
        .iter()
        .chain(rev.current.steers.keys())
        .chain(rev.kept.iter().flat_map(|v| v.steers.keys()))
        .collect()
}

fn recipes(rev: &StudyRevision) -> BTreeSet<&String> {
    rev.rests_on
        .iter()
        .chain(rev.current.rests_on.keys())
        .chain(rev.kept.iter().flat_map(|v| v.rests_on.keys()))
        .collect()
}

impl Comparison {
    fn compare(rev: &StudyRevision, main: &Result<Main, Error>) -> Self {
        let mut out = Self::default();
        if rev.answer.is_none() {
            out.reasons.push("no answer yet".into());
        }
        if let Some(due) = &rev.due {
            match instant(due) {
                Ok(at) if at.passed() => out.reasons.push(format!("due {due}")),
                Ok(_) => {}
                Err(why) => out.unavailable.push(format!("due date {due}: {why}")),
            }
        }
        if rev.answer.is_none() {
            return out;
        }
        let Some(kept) = &rev.kept else {
            out.unavailable.push("saved comparison".into());
            return out;
        };
        for key in settings(rev) {
            match (kept.steers.get(key), rev.current.steers.get(key)) {
                (Some(a), Some(b)) if a != b => {
                    out.reasons.push(format!("{key} changed from {a} to {b}"))
                }
                (Some(_), Some(_)) => {}
                _ => out.unavailable.push(key.clone()),
            }
        }
        for key in recipes(rev) {
            let (Some(a), Some(b)) = (kept.rests_on.get(key), rev.current.rests_on.get(key)) else {
                out.unavailable.push(key.clone());
                continue;
            };
            if a == b || !key.starts_with("rule/") {
                continue;
            }
            let texts =
                |main: &Main| -> Result<_, Error> { Ok((main.rule(key, a)?, main.rule(key, b)?)) };
            match main
                .as_ref()
                .map_err(ToString::to_string)
                .and_then(|m| texts(m).map_err(|why| why.to_string()))
            {
                Err(why) => out.unavailable.push(format!("{key}: {why}")),
                Ok((old, new)) => {
                    let (added, total) = new_words(&old, &new);
                    if added > 0 && added * 10 >= total {
                        out.reasons
                            .push(format!("{key} has {added}/{total} new words"));
                    }
                }
            }
        }
        out
    }

    fn plain(&self) -> String {
        let mut reasons = self.reasons.clone();
        if reasons.is_empty() && self.unavailable.is_empty() {
            reasons.push("current".into());
        }
        reasons.extend(
            self.unavailable
                .iter()
                .map(|what| format!("{what} unavailable")),
        );
        crate::reason::one_line(&reasons.join(", "))
    }
}

enum Instant {
    Day(time::Date),
    Time(OffsetDateTime),
}

impl Instant {
    fn passed(&self) -> bool {
        let now = OffsetDateTime::now_utc();
        match self {
            Self::Day(day) => *day < now.date(),
            Self::Time(at) => *at < now,
        }
    }

    fn first_second(&self) -> u64 {
        let at = match self {
            Self::Day(day) => day.midnight().assume_utc(),
            Self::Time(at) => *at,
        };
        // Runs have whole-second timestamps. Round the inclusive lower
        // bound up when the study specifies a fractional second.
        (at.unix_timestamp() + i64::from(at.nanosecond() != 0)).max(0) as u64
    }
}

fn instant(text: &str) -> Result<Instant, time::error::Parse> {
    if text.len() == 10 {
        return time::Date::parse(text, &time::format_description::well_known::Iso8601::DATE)
            .map(Instant::Day);
    }
    // A TOML local datetime has no offset. Treat it as UTC like a bare date.
    if text
        .get(10..)
        .is_some_and(|tail| !tail.contains(['+', '-', 'Z', 'z']))
    {
        OffsetDateTime::parse(&format!("{text}Z"), &Rfc3339).map(Instant::Time)
    } else {
        OffsetDateTime::parse(text, &Rfc3339).map(Instant::Time)
    }
}

#[derive(Default)]
struct Mean {
    n: u64,
    sum: f64,
    correction: f64,
}

#[derive(Default)]
struct Costs {
    models: BTreeMap<String, [Mean; 2]>,
}

const TWO_DAYS: u64 = 2 * 86400;

impl Costs {
    fn add(&mut self, run: &types::Run, answer: u64) {
        if let Some(cost) = run.cost_usd
            && run.ended >= answer.saturating_sub(TWO_DAYS)
        {
            let side = usize::from(run.ended >= answer);
            let mean = &mut self.models.entry(run.model.clone()).or_default()[side];
            mean.n += 1;
            // Compensate for rounding when many equal prices add up
            // exactly to the inclusive ratio boundary.
            let value = cost - mean.correction;
            let sum = mean.sum + value;
            mean.correction = (sum - mean.sum) - value;
            mean.sum = sum;
        }
    }

    fn report(self, lane: &str, out: &mut Comparison) {
        let mut sampled = false;
        for (model, [before, after]) in self.models {
            if before.n < 8 || after.n < 8 {
                continue;
            }
            sampled = true;
            let a = before.sum / before.n as f64;
            let b = after.sum / after.n as f64;
            // The input prices and their means are rounded to binary floats.
            // Allow rounding at equality (for example 4.15 * 1.4 and 5.81).
            let high = a.max(b);
            let cutoff = 1.4 * a.min(b);
            if a != b && high >= cutoff - 4. * f64::EPSILON * cutoff {
                out.reasons.push(format!(
                    "{lane} {model} cost per run changed from ${a:.4} to ${b:.4}"
                ));
            }
        }
        if !sampled {
            out.unavailable.push(format!(
                "{lane} cost (need 8 priced runs per side for the same model)"
            ));
        }
    }
}

// One paged read per lane, shared across studies and historical revisions.
async fn comparisons(
    read: &Client,
    epoch: &Id,
    main: &Result<Main, Error>,
    revisions: &[&StudyRevision],
) -> Vec<Comparison> {
    let mut results = Vec::new();
    let mut lanes = BTreeMap::<&str, Vec<_>>::new();
    for (i, rev) in revisions.iter().enumerate() {
        results.push(Comparison::compare(rev, main));
        let Some(answered) = &rev.answered else {
            continue;
        };
        let answer = match instant(answered) {
            Ok(at) => at.first_second(),
            Err(why) => {
                results[i]
                    .unavailable
                    .push(format!("answer date {answered}: {why}"));
                continue;
            }
        };
        let mut names: BTreeSet<_> = settings(rev)
            .into_iter()
            .filter_map(|s| setting(s).map(|(lane, _)| lane))
            .collect();
        if let Some(enough) = &rev.enough {
            names.insert(&enough.lane);
        }
        for lane in names {
            lanes
                .entry(lane)
                .or_default()
                .push((i, answer, Costs::default()));
        }
    }
    for (lane, mut samples) in lanes {
        let Some(first) = samples.iter().map(|(_, at, _)| *at).min() else {
            continue;
        };
        let result = runs(read, epoch, lane, first.saturating_sub(TWO_DAYS), |run| {
            for (_, at, cost) in &mut samples {
                cost.add(run, *at);
            }
            true
        })
        .await;
        for (i, _, cost) in samples {
            match &result {
                Ok(()) => cost.report(lane, &mut results[i]),
                Err(why) => results[i].unavailable.push(format!("{lane} cost: {why}")),
            }
        }
    }
    results
}

#[derive(Serialize)]
struct Row<'a> {
    #[serde(flatten)]
    line: &'a StudyLine,
    #[serde(flatten)]
    comparison: Comparison,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<String>,
}

pub(super) async fn list(
    ctx: &Ctx,
    read: &Client,
    epoch: &Id,
    studies: types::Studies,
    lanes: Option<&Path>,
) -> Result<(), Error> {
    if studies.studies.is_empty() && !ctx.json {
        return Ok(());
    }
    let main = Main::read(ctx, lanes);
    let mut pending = match &main {
        Ok(main) => wishes::pending(read, epoch, &main.root, &main.tip, &studies).await,
        Err(why) => Err(Error::Input(why.to_string())),
    }
    .unwrap_or_else(|why| {
        eprintln!("cm: pending requests unavailable: {why}");
        BTreeMap::new()
    });
    let revs: Vec<_> = studies.studies.iter().map(|s| &s.newest).collect();
    let comparisons = comparisons(read, epoch, &main, &revs).await;
    let mut rows: Vec<_> = studies
        .studies
        .iter()
        .zip(comparisons)
        .map(|(line, comparison)| Row {
            line,
            comparison,
            pending: pending.remove(&line.study.to_ascii_lowercase()),
        })
        .collect();
    rows.sort_by(|a, b| {
        a.comparison
            .reasons
            .is_empty()
            .cmp(&b.comparison.reasons.is_empty())
            .then_with(|| {
                b.line
                    .newest
                    .share
                    .unwrap_or(0.)
                    .total_cmp(&a.line.newest.share.unwrap_or(0.))
            })
            .then_with(|| a.line.study.cmp(&b.line.study))
    });
    #[derive(Serialize)]
    struct Report<'a> {
        studies: Vec<Row<'a>>,
    }
    let report = Report { studies: rows };
    ctx.show(&report, || {
        report
            .studies
            .iter()
            .map(|row| {
                let pending = row
                    .pending
                    .as_ref()
                    .map(|s| format!(" — pending {s}"))
                    .unwrap_or_default();
                format!(
                    "{} — {} — {}{pending}",
                    row.line.study,
                    crate::reason::one_line(&row.line.newest.asks),
                    row.comparison.plain()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}

pub(super) async fn show(
    ctx: &Ctx,
    read: &Client,
    epoch: &Id,
    view: types::StudyView,
    lanes: Option<&Path>,
) -> Result<(), Error> {
    let main = Main::read(ctx, lanes);
    let revs: Vec<_> = view.revisions.iter().collect();
    let comparisons = comparisons(read, epoch, &main, &revs).await;
    ctx.show(&view, || {
        let mut rows = vec![format!("{} — {}", view.line.study, view.line.newest.asks)];
        for (rev, comparison) in revs.iter().zip(comparisons) {
            rows.push(format!(
                "{} {} by {} at {}\n{}\n{}",
                rev.commit,
                rev.path,
                rev.by,
                crate::line::utc(rev.at),
                rev.text,
                comparison.plain()
            ));
            if let Some(answer) = &rev.answer {
                rows.push(format!(
                    "Answer {}: {answer}",
                    rev.answered.as_deref().unwrap_or("-")
                ));
            }
            for key in settings(rev).into_iter().chain(recipes(rev)) {
                let value = |v: &types::StudyValues| {
                    v.steers.get(key).or_else(|| v.rests_on.get(key)).cloned()
                };
                let old = rev
                    .kept
                    .as_ref()
                    .and_then(value)
                    .unwrap_or_else(|| "unavailable".into());
                let now = value(&rev.current).unwrap_or_else(|| "unavailable".into());
                rows.push(format!("{key} kept {old}, current {now}"));
            }
        }
        for card in &view.line.cards {
            rows.push(format!("{}/{} {}", card.epoch, card.card, card.state));
        }
        rows.join("\n")
    })
}
