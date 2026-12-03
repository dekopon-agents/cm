#![allow(deprecated)]
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::commands::closed;
use crate::epoch::EPOCH;
use crate::host::{Host, instant, stamp};
use crate::journal;
use crate::markdown::headings;
use crate::outcome::{Outcome, Violation};
use crate::render;
use crate::store::{self, Target, is_name, lock, write_atomic};
use crate::sync::CARD;
use crate::templates::{self, LOOP_WITHHELD, MAC_LANE, MAC_LANE_FILE, QUEUE_FILE};

pub const FEEDBACK: &str = "FEEDBACK.md";

/// Takes the lock and refuses a closed campaign or a journal cm did not write.
pub(crate) fn guard(root: &Path) -> Result<(store::Lock, Vec<Violation>)> {
    let held = lock(root)?;
    let campaign = store::load_campaign(root)?;
    let mut violations = journal::check(root, &campaign);
    violations.extend(closed(root, &campaign));
    Ok((held, violations))
}

pub(crate) fn one_line(field: &str, text: &str, out: &mut Vec<Violation>, path: &str) {
    if text.trim().is_empty() || text.contains(['\n', '\r']) {
        out.push(Violation::new(
            path,
            "ledger-field",
            format!("{field} is one non-empty line"),
        ));
    }
}

/// A body may hold no heading of a level the ledger itself writes.
fn plain_body(path: &str, body: &str, deepest: usize, out: &mut Vec<Violation>) {
    if let Some(heading) = headings(body)
        .iter()
        .find(|heading| heading.level <= deepest)
    {
        out.push(Violation::new(
            path,
            "ledger-body",
            format!(
                "the body may not hold a heading of level {deepest} or above: `{}`",
                heading.text
            ),
        ));
    }
}

/// A ledger file's text, `None` only when it is absent: an unreadable file is an error, never
/// an empty ledger to rewrite.
pub(crate) fn read_existing(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Writes `current`, the file's text as read under the lock, with `text` appended.
fn append(path: &Path, current: &str, text: &str) -> Result<()> {
    let mut current = current.to_owned();
    while !current.is_empty() && !current.ends_with("\n\n") {
        current.push('\n');
    }
    current.push_str(text);
    write_atomic(path, current.as_bytes())
}

pub(crate) fn journal_line(root: &Path, at: &str, title: &str, body: &str) -> Result<String> {
    journal::append(root, &journal::entry(at, title, Some(body)))?;
    Ok(journal::heading(at, title))
}

// FEEDBACK.md

/// One id-bearing heading: `### FB-d-001 · urgent · …` or `### FB-d-011 follow-up · …`.
pub struct FeedbackHeading {
    pub line: usize,
    pub id: String,
    pub follow_up: bool,
}

fn feedback_id(word: &str) -> Option<(char, u32)> {
    let rest = word.strip_prefix("FB-")?;
    let (letter, number) = rest.split_once('-')?;
    let mut chars = letter.chars();
    let letter = chars
        .next()
        .filter(|c| c.is_ascii_lowercase() && chars.next().is_none())?;
    (number.len() >= 3 && number.bytes().all(|b| b.is_ascii_digit()))
        .then(|| number.parse().ok().map(|number| (letter, number)))
        .flatten()
}

pub fn feedback_headings(text: &str) -> Vec<FeedbackHeading> {
    headings(text)
        .into_iter()
        .filter_map(|heading| {
            let mut words = heading.text.split_whitespace();
            let id = words.next().filter(|word| feedback_id(word).is_some())?;
            Some(FeedbackHeading {
                line: heading.line,
                id: id.to_owned(),
                follow_up: words.next() == Some("follow-up"),
            })
        })
        .collect()
}

pub(crate) fn missing_command_entry(root: &Path, what: &str) -> Option<String> {
    let text = fs::read_to_string(root.join(FEEDBACK)).ok()?;
    let wanted = format!("missing command: {}", what.trim());
    headings(&text)
        .into_iter()
        .filter(|heading| heading.level == 3)
        .find_map(|heading| {
            let [id, _urgency, title] = heading
                .text
                .splitn(3, " · ")
                .collect::<Vec<_>>()
                .try_into()
                .ok()?;
            let id = id.trim();
            (feedback_id(id).is_some() && title.trim() == wanted).then(|| id.to_owned())
        })
}

pub fn lint_feedback(root: &Path) -> Vec<Violation> {
    let Ok(text) = fs::read_to_string(root.join(FEEDBACK)) else {
        return Vec::new();
    };
    let found = feedback_headings(&text);
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for heading in found.iter().filter(|heading| !heading.follow_up) {
        if !seen.insert(heading.id.as_str()) {
            out.push(
                Violation::new(
                    FEEDBACK,
                    "feedback-id-duplicate",
                    format!("{} names a second entry; ids are unique", heading.id),
                )
                .at(heading.line),
            );
        }
    }
    for heading in found.iter().filter(|heading| heading.follow_up) {
        if !seen.contains(heading.id.as_str()) {
            out.push(
                Violation::new(
                    FEEDBACK,
                    "feedback-follow-up-unknown",
                    format!("the follow-up names {}, which no entry has", heading.id),
                )
                .at(heading.line),
            );
        }
    }
    out
}

fn sequence(root: &Path) -> Option<char> {
    let text = fs::read_to_string(root.join(EPOCH)).ok()?;
    let mut lines = text.lines();
    (lines.next()? == "---").then_some(())?;
    lines
        .take_while(|line| *line != "---")
        .find_map(|line| line.strip_prefix("sequence:"))
        .map(|value| value.trim().trim_matches(['"', '\'']))
        .and_then(|value| {
            let mut chars = value.chars();
            chars
                .next()
                .filter(|c| c.is_ascii_lowercase() && chars.next().is_none())
        })
}

pub struct Feedback<'a> {
    pub title: &'a str,
    pub urgency: Option<&'a str>,
    pub follow_up: Option<&'a str>,
    pub disposition: Option<&'a str>,
    pub body: &'a str,
}

pub const URGENCIES: [&str; 2] = ["urgent", "queued"];
pub const DISPOSITIONS: [&str; 5] = ["proposed", "accepted", "applied", "deferred", "rejected"];

pub fn feedback(host: &dyn Host, root: &Path, entry: &Feedback) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    one_line("the title", entry.title, &mut violations, FEEDBACK);
    let body = entry.body.trim();
    plain_body(FEEDBACK, body, 3, &mut violations);
    if crate::markdown::unterminated_fence(body) {
        violations.push(Violation::new(
            FEEDBACK,
            "feedback-body-fence",
            "the body must close every Markdown fence before the next entry",
        ));
    }
    if let Some(urgency) = entry.urgency.filter(|urgency| !URGENCIES.contains(urgency)) {
        violations.push(Violation::new(
            FEEDBACK,
            "feedback-urgency",
            format!("`{urgency}` is not urgent or queued"),
        ));
    }
    if entry.body.trim().is_empty() {
        violations.push(Violation::new(
            FEEDBACK,
            "feedback-empty",
            "the body is empty; say what happened in --body-file",
        ));
    }
    let text = read_existing(&root.join(FEEDBACK))?.unwrap_or_else(|| "# Feedback\n".into());
    let found = feedback_headings(&text);
    let heading = match (entry.follow_up, entry.disposition, entry.urgency) {
        (Some(id), Some(disposition), urgency) => {
            if !DISPOSITIONS.contains(&disposition) {
                violations.push(Violation::new(
                    FEEDBACK,
                    "feedback-disposition",
                    format!("`{disposition}` is not one of {}", DISPOSITIONS.join(", ")),
                ));
            }
            if !found
                .iter()
                .any(|heading| !heading.follow_up && heading.id == id)
            {
                violations.push(Violation::new(
                    FEEDBACK,
                    "feedback-follow-up-unknown",
                    format!("{id} names no entry in FEEDBACK.md"),
                ));
            }
            let urgency = urgency
                .map(|urgency| format!(" · {urgency}"))
                .unwrap_or_default();
            (
                id.to_owned(),
                format!(
                    "### {id} follow-up{urgency} · {disposition}: {}",
                    entry.title.trim()
                ),
            )
        }
        (None, None, Some(urgency)) => match sequence(root) {
            None => {
                violations.push(Violation::new(
                    EPOCH,
                    "feedback-sequence",
                    "EPOCH.md's front matter has no one-letter `sequence:`; ids are FB-<sequence>-NNN",
                ));
                (String::new(), String::new())
            }
            Some(letter) => {
                let last = found
                    .iter()
                    .filter_map(|heading| feedback_id(&heading.id))
                    .filter(|(found, _)| *found == letter)
                    .map(|(_, number)| number)
                    .max()
                    .unwrap_or(0);
                let id = format!("FB-{letter}-{:03}", last + 1);
                let heading = format!("### {id} · {urgency} · {}", entry.title.trim());
                (id, heading)
            }
        },
        _ => {
            violations.push(Violation::new(
                FEEDBACK,
                "feedback-usage",
                "an entry takes --urgency; a follow-up takes --follow-up <id> and --disposition",
            ));
            (String::new(), String::new())
        }
    };
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let (id, heading) = heading;
    let at = stamp(host.now());
    let text_out = format!("{heading}\n\nLogged {at} by `cm feedback`.\n\n{}\n", body);
    append(&root.join(FEEDBACK), &text, &text_out)?;
    let kind = if entry.follow_up.is_some() {
        "feedback follow-up"
    } else {
        "feedback"
    };
    let journal = journal_line(
        root,
        &at,
        &format!("{kind} {id}: {}", entry.title.trim()),
        &format!("- {FEEDBACK}: `{}`\n", heading.trim_start_matches("### ")),
    )?;
    let mut outcome = Outcome::default();
    outcome.line(heading.trim_start_matches("### ").to_owned());
    outcome.field("id", id);
    outcome.field("journal", journal);
    Ok(outcome)
}

// OWNER-QUEUE.md

fn queue_items(text: &str) -> Vec<String> {
    headings(text)
        .into_iter()
        .filter(|heading| heading.level == 2)
        .map(|heading| heading.text.to_owned())
        .collect()
}

pub(crate) fn unread_owner_queue(root: &Path) -> Result<Vec<String>> {
    let Ok(text) = fs::read_to_string(root.join(QUEUE_FILE)) else {
        return Ok(Vec::new());
    };
    if !templates::owner_queue(&text).is_empty() {
        return Ok(Vec::new());
    }
    let campaign = store::load_campaign(root)?;
    let read: HashSet<&str> = campaign
        .owner_queue_read
        .as_ref()
        .into_iter()
        .flat_map(|read| read.items.iter().map(String::as_str))
        .collect();
    Ok(queue_items(&text)
        .into_iter()
        .filter(|heading| !read.contains(heading.as_str()))
        .collect())
}

pub(crate) fn owner_queue_refusal(root: &Path, target: &str) -> Result<Option<Violation>> {
    let items = unread_owner_queue(root)?;
    Ok((!items.is_empty()).then(|| {
        Violation::new(
            QUEUE_FILE,
            "owner-queue-unread",
            format!(
                "{target} waits for `cm owner-queue read`: {}",
                items.join(", ")
            ),
        )
    }))
}

pub(crate) fn owner_queue_banner(root: &Path, outcome: &mut Outcome) -> Result<()> {
    let items = unread_owner_queue(root)?;
    if !items.is_empty() {
        outcome.line(format!(
            "NEW OWNER-QUEUE since last read: {}",
            items.join(", ")
        ));
    }
    outcome.field("owner_queue_unread", serde_json::json!(items));
    Ok(())
}

pub(crate) fn owner_queue_read(host: &dyn Host, root: &Path) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    let Some(text) = read_existing(&root.join(QUEUE_FILE))? else {
        violations.push(Violation::new(
            QUEUE_FILE,
            "missing-file",
            "restore OWNER-QUEUE.md before acknowledging a read",
        ));
        return Ok(Outcome::refused(violations));
    };
    violations.extend(templates::owner_queue(&text));
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let now = host.now();
    let at = instant(now);
    let items = queue_items(&text);
    let body = items
        .iter()
        .map(|item| format!("- {item}\n"))
        .collect::<String>();
    // Journal first: a failed journal write must never clear the unread refusal.
    let journal = journal_line(root, &stamp(now), "owner-queue read", &body)?;
    let mut campaign = store::load_campaign(root)?;
    campaign.schema = crate::state::SCHEMA;
    campaign.owner_queue_read = Some(crate::state::OwnerQueueRead {
        at: at.clone(),
        items: items.clone(),
    });
    store::write_json(&store::state_path(root), &campaign)?;
    let mut outcome = Outcome::default();
    outcome.line(text.clone());
    outcome.line(format!("acknowledged owner queue at {at}"));
    outcome.field("queue", text);
    outcome.field("acknowledged", serde_json::json!(items));
    outcome.field("at", at);
    outcome.field("journal", journal);
    Ok(outcome)
}

fn item_number(text: &str) -> Option<u32> {
    text.split_once(". ")?.0.parse().ok()
}

/// An owner-queue item number: ASCII digits naming a positive `u32`. The one parser for queue
/// headings, `owner-queue:N` block conditions, their checks and their lint.
pub(crate) fn queue_item_number(text: &str) -> Option<u32> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse::<u32>().ok())
        .flatten()
        .filter(|number| *number > 0)
}

/// A second-level OWNER-QUEUE.md heading in cm's `N. <title>` form.
pub(crate) fn item_heading(text: &str) -> Option<u32> {
    let (number, title) = text.split_once(". ")?;
    queue_item_number(number).filter(|_| !title.trim().is_empty())
}

/// The numbers of the items open in OWNER-QUEUE.md.
pub(crate) fn open_items(root: &Path) -> std::collections::BTreeSet<u32> {
    open_titles(root).into_keys().collect()
}

pub(crate) fn open_titles(root: &Path) -> std::collections::BTreeMap<u32, String> {
    fs::read_to_string(root.join(QUEUE_FILE))
        .map(|text| {
            headings(&text)
                .iter()
                .filter(|heading| heading.level == 2)
                .filter_map(|heading| {
                    let number = item_heading(heading.text)?;
                    let title = heading.text.split_once(". ")?.1.trim().to_owned();
                    Some((number, title))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// When each owner-queue item was answered or struck, from the journal's titles.
fn closed_items(root: &Path) -> std::collections::BTreeMap<u32, String> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(text) = fs::read_to_string(root.join(store::JOURNAL)) else {
        return out;
    };
    for line in text.lines().filter(|line| journal::is_stamped(line)) {
        let Some((stamp, title)) = line
            .strip_prefix("## ")
            .and_then(|line| line.split_once(" — "))
        else {
            continue;
        };
        if let Some((action, item)) = title
            .strip_prefix("owner-queue ")
            .and_then(|text| text.split_once(' '))
            && matches!(action, "answer" | "strike")
            && let Some(number) = item_number(item)
        {
            out.insert(number, stamp.to_owned());
        }
    }
    out
}

/// OWNER-QUEUE.md's items are cm's `## N. <title>` headings with unique numbers
/// (`owner-queue-heading`), and every `blocked:until:owner-queue:N` names an item that is open
/// or was closed after the block (`owner-queue-dangling`): one closed before it, or never
/// filed, holds nothing.
pub(crate) fn lint_owner_queue_items(root: &Path, units: &crate::plan::Units) -> Vec<Violation> {
    let mut out = Vec::new();
    if let Ok(text) = fs::read_to_string(root.join(QUEUE_FILE)) {
        let mut seen = HashSet::new();
        for heading in headings(&text).iter().filter(|heading| heading.level == 2) {
            match item_heading(heading.text) {
                None => out.push(
                    Violation::new(
                        QUEUE_FILE,
                        "owner-queue-heading",
                        format!(
                            "`## {}` is not cm's `## N. <title>`; file items with `cm owner-queue add`",
                            heading.text
                        ),
                    )
                    .at(heading.line),
                ),
                Some(number) if !seen.insert(number) => out.push(
                    Violation::new(
                        QUEUE_FILE,
                        "owner-queue-heading",
                        format!("item {number} appears more than once"),
                    )
                    .at(heading.line),
                ),
                Some(_) => {}
            }
        }
    }
    let open = open_items(root);
    let closed = closed_items(root);
    for (unit_name, unit) in units {
        for (name, step) in &unit.steps {
            let tracks = std::iter::once((None, &step.track))
                .chain(step.parts.iter().map(|(part, track)| (Some(part), track)));
            for (part, track) in tracks {
                let crate::state::Phase::Blocked(reason) = &track.state else {
                    continue;
                };
                let Some(text) = reason.strip_prefix("until:owner-queue:") else {
                    continue;
                };
                let target = part.map_or_else(
                    || format!("{unit_name}/{name}"),
                    |part| format!("{unit_name}/{name}#{part}"),
                );
                let Some(number) = queue_item_number(text) else {
                    out.push(Violation::new(
                        &target,
                        "owner-queue-dangling",
                        format!(
                            "blocked:{reason} names no item: `{text}` is not a positive item number"
                        ),
                    ));
                    continue;
                };
                let since = crate::plan::instant(&track.since);
                let why = match closed.get(&number) {
                    _ if open.contains(&number) => continue,
                    // The close heading has minute precision, so a close in the
                    // block's minute still satisfies the gate.
                    Some(at)
                        if since.is_none_or(|since| {
                            crate::plan::instant(at)
                                .is_some_and(|at| since.duration_since(at).as_secs() < 60)
                        }) =>
                    {
                        continue;
                    }
                    Some(at) => format!("item {number} was closed at {at}, before the block"),
                    None => format!("item {number} was never filed"),
                };
                out.push(Violation::new(
                    &target,
                    "owner-queue-dangling",
                    format!(
                        "blocked:{reason} holds nothing: {why}; file the question with `cm owner-queue add <title> … --block {unit_name}/{name}`"
                    ),
                ));
            }
        }
    }
    out
}

/// The RESUME.md banner with its fenced `/loop` replaced by the withheld line; `Ok(None)` when it
/// already carries that line, `Err` when RESUME.md opens with no `>` banner.
fn withhold(resume: &str) -> Result<Option<String>, ()> {
    let lines: Vec<&str> = resume.lines().collect();
    let start = lines
        .iter()
        .position(|line| !line.trim().is_empty())
        .filter(|start| lines[*start].starts_with('>'))
        .ok_or(())?;
    let end = start
        + lines[start..]
            .iter()
            .take_while(|line| line.starts_with('>'))
            .count();
    if lines[start..end]
        .iter()
        .any(|line| line.contains(LOOP_WITHHELD))
    {
        return Ok(None);
    }
    let fence: Vec<usize> = (start..end)
        .filter(|index| lines[*index][1..].trim_start().starts_with("```"))
        .collect();
    let withheld = format!("> {LOOP_WITHHELD}");
    let mut out: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
    match fence[..] {
        [open, close, ..] => {
            out.splice(open..=close, [withheld]);
        }
        _ => {
            out.splice(end..end, [">".to_owned(), withheld]);
        }
    }
    let mut text = out.join("\n");
    if resume.ends_with('\n') {
        text.push('\n');
    }
    Ok(Some(text))
}

pub struct QueueItem<'a> {
    pub title: &'a str,
    pub context: &'a str,
    pub question: &'a str,
    pub recommendation: &'a str,
}

pub fn owner_queue_add(host: &dyn Host, root: &Path, item: &QueueItem) -> Result<Outcome> {
    owner_queue_add_blocking(host, root, item, None)
}

/// `cm owner-queue add … --block <step>`: under one lock, files the item with the next number and
/// blocks the step on it (`blocked:until:owner-queue:N`) through `cm advance`'s own move. Nothing
/// is written unless both hold.
pub fn owner_queue_add_blocking(
    host: &dyn Host,
    root: &Path,
    item: &QueueItem,
    block: Option<&Target>,
) -> Result<Outcome> {
    let (_lock, violations) = guard(root)?;
    let prepared = match prepare_queue_item(root, item, violations)? {
        Ok(prepared) => prepared,
        Err(refused) => return Ok(refused),
    };
    let mut blocked = None;
    if let Some(target) = block {
        let to = crate::state::Phase::Blocked(format!("until:owner-queue:{}", prepared.number));
        let outcome = crate::commands::advance_held(
            host,
            root,
            target,
            crate::commands::Advance {
                to: &to,
                given: &crate::state::Evidence::default(),
                file: None,
                repo: None,
                part: None,
                by: &[],
            },
            &crate::commands::MergeGate::default(),
            Some(&crate::commands::Held {
                pending: prepared.number,
            }),
        )?;
        if !outcome.ok() {
            return Ok(outcome);
        }
        blocked = Some(outcome);
    }
    let mut outcome = write_queue_item(host, root, prepared)?;
    if let Some(blocked) = blocked {
        outcome.lines.extend(blocked.lines);
        outcome.field("blocked", blocked.fields.get("target").cloned());
    }
    render::refresh_card(root, host.now(), &mut outcome);
    Ok(outcome)
}

/// `cm owner-queue add` for a caller that already holds the lock and has run `guard`; refuses
/// with `violations` plus its own when there is any.
pub(crate) fn add_queue_item(
    host: &dyn Host,
    root: &Path,
    item: &QueueItem,
    violations: Vec<Violation>,
) -> Result<Outcome> {
    match prepare_queue_item(root, item, violations)? {
        Ok(prepared) => write_queue_item(host, root, prepared),
        Err(refused) => Ok(refused),
    }
}

struct PreparedItem {
    number: u32,
    title: String,
    queue: String,
    entry: String,
    withheld: Option<String>,
}

/// Checks an item and takes its number without writing anything.
fn prepare_queue_item(
    root: &Path,
    item: &QueueItem,
    mut violations: Vec<Violation>,
) -> Result<Result<PreparedItem, Outcome>> {
    let recommendation = item.recommendation.trim();
    let prefix = "Recommendation:";
    let recommendation = if recommendation
        .get(..prefix.len())
        .is_some_and(|text| text.eq_ignore_ascii_case(prefix))
    {
        recommendation[prefix.len()..].trim()
    } else {
        recommendation
    };
    for (field, text) in [
        ("the title", item.title),
        ("--context", item.context),
        ("--question", item.question),
        ("--recommendation", item.recommendation),
    ] {
        one_line(field, text, &mut violations, QUEUE_FILE);
    }
    if recommendation.is_empty() && !item.recommendation.trim().is_empty() {
        one_line(
            "--recommendation",
            recommendation,
            &mut violations,
            QUEUE_FILE,
        );
    }
    let missing = |name: &str| Violation::new(name, "missing-file", "run `cm init` to write it");
    let Some(queue) = read_existing(&root.join(QUEUE_FILE))? else {
        violations.push(missing(QUEUE_FILE));
        return Ok(Err(Outcome::refused(violations)));
    };
    let Some(resume) = read_existing(&root.join("RESUME.md"))? else {
        violations.push(missing("RESUME.md"));
        return Ok(Err(Outcome::refused(violations)));
    };
    let withheld = match withhold(&resume) {
        Ok(withheld) => withheld,
        Err(()) => {
            violations.push(Violation::new(
                "RESUME.md",
                "resume-banner",
                format!("RESUME.md opens with no `>` banner to carry `{LOOP_WITHHELD}`; restore the banner first"),
            ));
            None
        }
    };
    if !violations.is_empty() {
        return Ok(Err(Outcome::refused(violations)));
    }
    let mut last = headings(&queue)
        .iter()
        .filter(|heading| heading.level == 2)
        .filter_map(|heading| item_number(heading.text))
        .max()
        .unwrap_or(0);
    let history = BufReader::new(fs::File::open(root.join(store::JOURNAL))?);
    for line in history.lines() {
        let line = line?;
        if journal::is_stamped(&line)
            && let Some((_, title)) = line.split_once(" — ")
            && let Some((action, item)) = title
                .strip_prefix("owner-queue ")
                .and_then(|text| text.split_once(' '))
            && matches!(action, "add" | "answer" | "strike")
            && let Some(number) = item_number(item)
        {
            last = last.max(number);
        }
    }
    let Some(number) = last.checked_add(1) else {
        return Ok(Err(Outcome::refused(vec![Violation::new(
            QUEUE_FILE,
            "owner-queue-number-exhausted",
            "the highest owner-queue item is u32::MAX; no new item number is available",
        )])));
    };
    let title = format!("{number}. {}", item.title.trim());
    let entry = format!(
        "## {title}\n\nContext: {}\n{}\nRecommendation: {}\nAnswer:\n",
        item.context.trim(),
        item.question.trim(),
        recommendation
    );
    Ok(Ok(PreparedItem {
        number,
        title,
        queue,
        entry,
        withheld,
    }))
}

fn write_queue_item(host: &dyn Host, root: &Path, prepared: PreparedItem) -> Result<Outcome> {
    let PreparedItem {
        number,
        title,
        queue,
        entry,
        withheld,
    } = prepared;
    append(&root.join(QUEUE_FILE), &queue, &entry)?;
    if let Some(text) = &withheld {
        write_atomic(&root.join("RESUME.md"), text.as_bytes())?;
    }
    let at = stamp(host.now());
    let mut body = format!("- {QUEUE_FILE}: `## {title}`\n");
    if withheld.is_some() {
        body.push_str(&format!("- RESUME.md banner: {LOOP_WITHHELD}\n"));
    }
    let journal = journal_line(root, &at, &format!("owner-queue add {title}"), &body)?;
    let mut outcome = Outcome::default();
    outcome.line(format!("## {title}"));
    outcome.field("item", number);
    outcome.field("journal", journal);
    Ok(outcome)
}

pub fn owner_queue_answer(
    host: &dyn Host,
    root: &Path,
    number: u32,
    body: &str,
) -> Result<Outcome> {
    update_queue_item(host, root, number, QueueUpdate::Answer, body)
}

pub fn owner_queue_strike(
    host: &dyn Host,
    root: &Path,
    number: u32,
    reason: &str,
) -> Result<Outcome> {
    update_queue_item(host, root, number, QueueUpdate::Strike, reason)
}

pub fn owner_queue_edit(host: &dyn Host, root: &Path, number: u32, body: &str) -> Result<Outcome> {
    update_queue_item(host, root, number, QueueUpdate::Edit, body)
}

enum QueueUpdate {
    Answer,
    Strike,
    Edit,
}

fn update_queue_item(
    host: &dyn Host,
    root: &Path,
    number: u32,
    update: QueueUpdate,
    body: &str,
) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    let body = body.trim();
    if body.is_empty() {
        violations.push(Violation::new(
            QUEUE_FILE,
            "owner-queue-empty",
            "the answer, reason or replacement body must not be empty",
        ));
    }
    let action = match update {
        QueueUpdate::Answer => {
            if let Err(message) = journal::validate("answer", Some(body)) {
                violations.push(Violation::new(QUEUE_FILE, "ledger-body", message));
            }
            "answer"
        }
        QueueUpdate::Strike => {
            one_line("--reason", body, &mut violations, QUEUE_FILE);
            "strike"
        }
        QueueUpdate::Edit => {
            plain_body(QUEUE_FILE, body, 2, &mut violations);
            "edit"
        }
    };
    if !matches!(update, QueueUpdate::Strike) && crate::markdown::unterminated_fence(body) {
        violations.push(Violation::new(
            QUEUE_FILE,
            "owner-queue-body-fence",
            "the body must close every Markdown fence before the next entry",
        ));
    }
    let Some(queue) = read_existing(&root.join(QUEUE_FILE))? else {
        violations.push(Violation::new(
            QUEUE_FILE,
            "missing-file",
            "run `cm init` to write it",
        ));
        return Ok(Outcome::refused(violations));
    };
    let found = headings(&queue);
    let Some((index, heading)) = found
        .iter()
        .enumerate()
        .find(|(_, heading)| heading.level == 2 && item_number(heading.text) == Some(number))
    else {
        violations.push(Violation::new(
            QUEUE_FILE,
            "owner-queue-unknown",
            format!("item {number} names no open item in {QUEUE_FILE}"),
        ));
        return Ok(Outcome::refused(violations));
    };
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let offset = |line| {
        queue
            .split_inclusive('\n')
            .take(line)
            .map(str::len)
            .sum::<usize>()
    };
    let start = offset(heading.line - 1);
    let body_start = offset(heading.line);
    let end = found[index + 1..]
        .iter()
        .find(|heading| heading.level <= 2)
        .map_or(queue.len(), |heading| offset(heading.line - 1));
    let mut next = queue.clone();
    if matches!(update, QueueUpdate::Edit) {
        let newline = if queue[..body_start].ends_with('\n') {
            ""
        } else {
            "\n"
        };
        next.replace_range(body_start..end, &format!("{newline}\n{body}\n\n"));
        let edited = format!("# Owner queue\n\n## {}\n\n{body}\n", heading.text);
        violations.extend(
            templates::owner_queue(&edited)
                .into_iter()
                .map(|violation| violation.at(heading.line)),
        );
    } else {
        next.replace_range(start..end, "");
    }
    let drained = !templates::queue_open(&next);
    let resume = if drained {
        match read_existing(&root.join("RESUME.md"))? {
            Some(resume) => {
                let lines: Vec<&str> = resume.split_inclusive('\n').collect();
                let start = lines
                    .iter()
                    .position(|line| !line.trim().is_empty())
                    .unwrap_or(0);
                let end = start
                    + lines[start..]
                        .iter()
                        .take_while(|line| line.starts_with('>'))
                        .count();
                Some(
                    lines
                        .iter()
                        .enumerate()
                        .filter_map(|(index, line)| {
                            (!(start..end).contains(&index) || !line.contains(LOOP_WITHHELD))
                                .then_some(*line)
                        })
                        .collect::<String>(),
                )
            }
            None => {
                violations.push(Violation::new(
                    "RESUME.md",
                    "missing-file",
                    "run `cm init` to write it",
                ));
                None
            }
        }
    } else {
        None
    };
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let mut journal_body = format!("- {QUEUE_FILE}: `## {}`\n", heading.text);
    if !matches!(update, QueueUpdate::Edit) {
        journal_body.push_str("\nRemoved item:\n\n");
        for line in queue[start..end].split_inclusive('\n') {
            if line.trim().is_empty() {
                journal_body.push_str(">\n");
            } else {
                journal_body.push_str("> ");
                journal_body.push_str(line);
            }
        }
        if !journal_body.ends_with('\n') {
            journal_body.push('\n');
        }
    }
    match update {
        QueueUpdate::Answer => journal_body.push_str(&format!("\nAnswer:\n{body}\n")),
        QueueUpdate::Strike => journal_body.push_str(&format!("\nReason: {body}\n")),
        QueueUpdate::Edit => {}
    }
    let now = host.now();
    let at = stamp(now);
    let failed_write = |path, rule, error: anyhow::Error| {
        Outcome::refused(vec![Violation::new(
            path,
            rule,
            format!(
                "owner-queue {action} {number} failed; the item remains in the queue: {error:#}"
            ),
        )])
    };
    let journal = match journal_line(
        root,
        &at,
        &format!("owner-queue {action} {}", heading.text),
        &journal_body,
    ) {
        Ok(journal) => journal,
        Err(error) => {
            return Ok(failed_write(
                store::JOURNAL,
                "owner-queue-journal-write",
                error,
            ));
        }
    };
    if let Err(error) = write_atomic(&root.join(QUEUE_FILE), next.as_bytes()) {
        return Ok(failed_write(QUEUE_FILE, "owner-queue-write", error));
    }
    if let Some(resume) = resume
        && let Err(error) = write_atomic(&root.join("RESUME.md"), resume.as_bytes())
    {
        return Ok(Outcome::refused(vec![Violation::new(
            "RESUME.md",
            "owner-queue-resume-write",
            format!(
                "owner-queue {action} {number} failed; the item was already removed and journaled; updating RESUME.md failed: {error:#}"
            ),
        )]));
    }
    let mut outcome = Outcome::default();
    outcome.line(format!("owner-queue {action} {}", heading.text));
    outcome.field("item", number);
    outcome.field("journal", journal);
    outcome.field("queue_drained", drained);
    if drained {
        let next = "OWNER-QUEUE is drained. The session must print the `/loop` command that resumes the campaign.";
        outcome.line(next);
        outcome.field("next", next);
    }
    if !matches!(update, QueueUpdate::Edit) {
        render::refresh_card(root, now, &mut outcome);
    }
    Ok(outcome)
}

pub(crate) fn lint_card(
    root: &Path,
    now: jiff::Timestamp,
    units: &crate::plan::Units,
) -> Option<String> {
    match read_existing(&root.join(CARD)) {
        Ok(Some(text)) if render::card_differs(root, now, units, &text) => Some(format!(
            "card-stale: {CARD} differs from the render of current state; run `cm sync`"
        )),
        Err(error) => Some(format!("card-stale: {error:#}")),
        Ok(_) => None,
    }
}

// MAC-LANE.md

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacState {
    Open,
    Held,
    Running,
    Partial,
    Done,
    Withdrawn,
}

impl MacState {
    pub fn name(self) -> &'static str {
        match self {
            MacState::Open => "open",
            MacState::Held => "held",
            MacState::Running => "running",
            MacState::Partial => "partial",
            MacState::Done => "done",
            MacState::Withdrawn => "withdrawn",
        }
    }

    pub fn open(self) -> bool {
        match self {
            MacState::Open | MacState::Held | MacState::Running | MacState::Partial => true,
            MacState::Done | MacState::Withdrawn => false,
        }
    }
}

pub struct MacItem {
    pub line: usize,
    pub number: u32,
    pub state: MacState,
    pub title: String,
    step: Option<String>,
    head: usize,
    status_end: Option<usize>,
}

// Body-file continuation lines start with four spaces. The tab marks a generated link.
const MAC_STEP_LINE: &str = "\tStep: `";

fn list_number(line: &str) -> Option<(usize, Result<u32, String>)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (number, rest) = line.split_once('.')?;
    if number.is_empty()
        || !number.bytes().all(|byte| byte.is_ascii_digit())
        || !(rest.starts_with(' ') || rest.is_empty())
    {
        return None;
    }
    let head = number.len() + 1 + rest.len() - rest.trim_start_matches([' ', '\t']).len();
    let parsed = number.parse::<u32>().map_err(|_| {
        format!(
            "item number `{number}` is outside the supported range 0..={}",
            u32::MAX
        )
    });
    Some((head, parsed))
}

fn bold(text: &str) -> Option<(usize, usize)> {
    let start = text.find("**")?;
    let end = start + 2 + text[start + 2..].find("**")? + 2;
    Some((start, end))
}

fn mac_status(span: &str) -> Option<MacState> {
    let word = span.split(|c: char| !c.is_ascii_alphabetic()).next()?;
    match word {
        "PARTIAL" => Some(MacState::Partial),
        "DONE" => Some(MacState::Done),
        "WITHDRAWN" => Some(MacState::Withdrawn),
        "HELD" => Some(MacState::Held),
        "RUNNING" => Some(MacState::Running),
        "Receipt" if span.contains("held") => Some(MacState::Held),
        "Receipt" => Some(MacState::Open),
        _ => None,
    }
}

// A partial receipt is part of the status, not part of the original instructions.
fn partial_end(text: &str, close: usize) -> usize {
    let Some(receipt) = text[close..].strip_prefix(" (") else {
        return close;
    };
    let mut escaped = false;
    let mut depth = 1;
    for (offset, ch) in receipt.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let end = close + 2 + offset + 1;
                    return end + usize::from(text[end..].starts_with('.'));
                }
            }
            '\n' | '\r' => break,
            _ => {}
        }
    }
    close
}

pub fn mac_lane_items(text: &str) -> Result<Vec<MacItem>, Vec<Violation>> {
    let mut starts = Vec::new();
    let mut violations = Vec::new();
    let mut offset = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if let Some((head, number)) = list_number(line) {
            match number {
                Ok(number) => starts.push((index + 1, offset, offset + head, number)),
                Err(message) => violations
                    .push(Violation::new(MAC_LANE_FILE, "mac-lane-number", message).at(index + 1)),
            }
        }
        offset += line.len();
    }
    if !violations.is_empty() {
        return Err(violations);
    }
    Ok(starts
        .iter()
        .enumerate()
        .map(|(index, &(line, _, head, number))| {
            let end = starts.get(index + 1).map_or(text.len(), |next| next.1);
            let item = &text[head..end];
            let status = bold(item)
                .filter(|(open, _)| *open == 0)
                .and_then(|(_, close)| Some((mac_status(&item[2..close - 2])?, close)));
            let (state, rest) = match status {
                Some((MacState::Partial, close)) => {
                    (MacState::Partial, &item[partial_end(item, close)..])
                }
                Some((state, close)) => (state, &item[close..]),
                None => (MacState::Open, item),
            };
            let title = bold(rest).map_or_else(
                || rest.lines().next().unwrap_or_default(),
                |(open, close)| &rest[open + 2..close - 2],
            );
            MacItem {
                line,
                number,
                state,
                title: title
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .trim_end_matches(['.', ':'])
                    .to_owned(),
                step: item.lines().find_map(|line| {
                    let step = line.strip_prefix(MAC_STEP_LINE)?.strip_suffix('`')?;
                    store::parse_target(step, true).ok()?;
                    Some(step.to_owned())
                }),
                head,
                status_end: status.map(|(state, close)| {
                    let close = if state == MacState::Partial {
                        partial_end(item, close)
                    } else {
                        close
                    };
                    head + close + usize::from(item[close..].starts_with(' '))
                }),
            }
        })
        .collect())
}

pub fn mac_lane_open(root: &Path) -> Result<Vec<MacItem>> {
    let text = read_existing(&root.join(MAC_LANE_FILE))?.unwrap_or_default();
    let items = mac_lane_items(&text)
        .map_err(|violations| anyhow::Error::msg(violations.into_iter().next().unwrap()))?;
    Ok(items.into_iter().filter(|item| item.state.open()).collect())
}

pub(crate) fn mac_lane_complete(root: &Path, number: u32) -> bool {
    let Ok(Some(text)) = read_existing(&root.join(MAC_LANE_FILE)) else {
        return false;
    };
    let Ok(items) = mac_lane_items(&text) else {
        return false;
    };
    let mut matches = items.iter().filter(|item| item.number == number);
    let Some(item) = matches.next() else {
        return false;
    };
    matches.next().is_none()
        && item.state == MacState::Done
        && text[item.head..]
            .strip_prefix("**DONE ")
            .and_then(|status| status.split_once("**"))
            .map(|(date, _)| date.strip_suffix(':').unwrap_or(date))
            .is_some_and(|date| date.parse::<jiff::civil::Date>().is_ok())
}

pub fn lint_mac_lane(root: &Path) -> Vec<Violation> {
    let text = match read_existing(&root.join(MAC_LANE_FILE)) {
        Ok(Some(text)) => text,
        Ok(None) => return Vec::new(),
        Err(error) => {
            return vec![Violation::new(
                MAC_LANE_FILE,
                "mac-lane-unreadable",
                format!("{error:#}; restore readable MAC-LANE.md before continuing"),
            )];
        }
    };
    let items = match mac_lane_items(&text) {
        Ok(items) => items,
        Err(violations) => return violations,
    };
    let mut out = Vec::new();
    let mut last = 0_u32;
    for item in items {
        if last.checked_add(1) != Some(item.number) {
            let place = match last {
                0 => "the first item".to_owned(),
                last => format!("the item after {last}"),
            };
            out.push(
                Violation::new(
                    MAC_LANE_FILE,
                    "mac-lane-number",
                    format!(
                        "{place} is numbered {}; items run 1, 2, 3… in order",
                        item.number
                    ),
                )
                .at(item.line),
            );
        }
        last = item.number;
    }
    out
}

pub fn mac_lane_add(host: &dyn Host, root: &Path, title: &str, body: &str) -> Result<Outcome> {
    mac_lane_add_with_step(host, root, title, body, None)
}

pub(crate) fn mac_lane_add_with_step(
    host: &dyn Host,
    root: &Path,
    title: &str,
    body: &str,
    target: Option<&Target>,
) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    one_line("the title", title, &mut violations, MAC_LANE_FILE);
    if title.contains("**") || mac_status(title.trim()).is_some() {
        violations.push(Violation::new(
            MAC_LANE_FILE,
            "mac-lane-title",
            "the title may not hold `**` or begin with a Mac lane status word",
        ));
    }
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let path = root.join(MAC_LANE_FILE);
    let mut text = read_existing(&path)?.unwrap_or_else(|| MAC_LANE.to_owned());
    let items = match mac_lane_items(&text) {
        Ok(items) => items,
        Err(violations) => return Ok(Outcome::refused(violations)),
    };
    let Some(number) = items
        .iter()
        .map(|item| item.number)
        .max()
        .unwrap_or(0)
        .checked_add(1)
    else {
        return Ok(Outcome::refused(vec![Violation::new(
            MAC_LANE_FILE,
            "mac-lane-number",
            "the next item number exceeds the supported range; renumber the items first",
        )]));
    };
    let linked = if let Some(target) = target {
        let name = target.step.as_deref().unwrap_or_default();
        let full = format!("{}/{name}", target.unit);
        let dir = root.join(&target.unit);
        let declared = store::is_unit(&dir)
            && store::load_unit(&dir)?
                .steps
                .get(name)
                .is_some_and(|step| step.lane.is_some());
        if !declared {
            return Ok(Outcome::refused(vec![Violation::new(
                &full,
                "step-unknown",
                "the step is not declared",
            )]));
        }
        Some(full)
    } else {
        None
    };
    let title = title.trim();
    let mut entry = format!("{number}. **{title}**");
    for (index, line) in body.trim().lines().enumerate() {
        if index == 0 {
            entry.push(' ');
        } else if line.trim().is_empty() {
            entry.push('\n');
            continue;
        } else {
            entry.push_str("\n    ");
        }
        entry.push_str(line.trim_end());
    }
    entry.push('\n');
    if let Some(full) = &linked {
        entry.push_str(&format!("{MAC_STEP_LINE}{full}`\n"));
    }
    if items.is_empty() {
        append(&path, &text, &entry)?;
    } else {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&entry);
        write_atomic(&path, text.as_bytes())?;
    }
    let mut outcome = Outcome::default();
    let mut journal_body = format!("- {MAC_LANE_FILE}: `{number}. **{title}**`\n");
    if let Some(full) = linked {
        journal_body.push_str(&format!("- step: `{full}`\n"));
        outcome.field("step", full);
    }
    let now = host.now();
    let at = stamp(now);
    let journal = journal_line(
        root,
        &at,
        &format!("mac-lane add {number}. {title}"),
        &journal_body,
    )?;
    outcome.line(format!("{number}. {title}"));
    outcome.field("item", number);
    outcome.field("journal", journal);
    render::refresh_card(root, now, &mut outcome);
    Ok(outcome)
}

pub fn mac_lane_done(host: &dyn Host, root: &Path, number: u32, receipt: &str) -> Result<Outcome> {
    mac_lane_stamp(host, root, number, receipt, MacState::Done)
}

pub(crate) fn mac_lane_partial(
    host: &dyn Host,
    root: &Path,
    number: u32,
    receipt: &str,
) -> Result<Outcome> {
    mac_lane_stamp(host, root, number, receipt, MacState::Partial)
}

fn mac_lane_stamp(
    host: &dyn Host,
    root: &Path,
    number: u32,
    receipt: &str,
    state: MacState,
) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    one_line("--receipt", receipt, &mut violations, MAC_LANE_FILE);
    let path = root.join(MAC_LANE_FILE);
    let text = read_existing(&path)?.unwrap_or_default();
    let items = match mac_lane_items(&text) {
        Ok(items) => items,
        Err(violations) => return Ok(Outcome::refused(violations)),
    };
    let found: Vec<&MacItem> = items.iter().filter(|item| item.number == number).collect();
    let item = match found[..] {
        [item] if item.state.open() => Some(item),
        [item] => {
            violations.push(
                Violation::new(
                    MAC_LANE_FILE,
                    "mac-lane-closed",
                    format!("item {number} is already {}", item.state.name()),
                )
                .at(item.line),
            );
            None
        }
        [] => {
            violations.push(Violation::new(
                MAC_LANE_FILE,
                "mac-lane-item",
                format!("MAC-LANE.md has no item {number}"),
            ));
            None
        }
        _ => {
            violations.push(Violation::new(
                MAC_LANE_FILE,
                "mac-lane-number",
                format!("MAC-LANE.md numbers more than one item {number}; renumber them first"),
            ));
            None
        }
    };
    let Some(item) = item.filter(|_| violations.is_empty()) else {
        return Ok(Outcome::refused(violations));
    };
    let now = host.now();
    let date = now.strftime("%Y-%m-%d").to_string();
    let receipt = if state == MacState::Partial {
        receipt
            .trim()
            .replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)")
    } else {
        receipt.trim().to_owned()
    };
    let status = format!("**{} {date}** ({receipt}). ", state.name().to_uppercase());
    let mut out = text[..item.head].to_owned();
    if out.ends_with('.') {
        out.push(' ');
    }
    let rest = &text[item.status_end.unwrap_or(item.head)..];
    let trimmed = rest.trim_start_matches([' ', '\t']);
    if trimmed.is_empty() || trimmed.starts_with(['\r', '\n']) {
        out.push_str(status.trim_end());
        out.push_str(trimmed);
    } else {
        out.push_str(&status);
        out.push_str(rest);
    }
    let label = if item.title.is_empty() {
        number.to_string()
    } else {
        format!("{number}. {}", item.title)
    };
    write_atomic(&path, out.as_bytes())?;
    let at = stamp(now);
    let journal = journal_line(
        root,
        &at,
        &format!("mac-lane {} {label}", state.name()),
        &format!("- {MAC_LANE_FILE}: `{number}. {}`\n", status.trim_end()),
    )?;
    let mut outcome = Outcome::default();
    outcome.line(format!("{label}: {}", status.trim_end()));
    outcome.field("item", number);
    outcome.field("journal", journal);
    render::refresh_card(root, now, &mut outcome);
    Ok(outcome)
}

pub fn mac_lane_list(root: &Path) -> Result<Outcome> {
    let open = match mac_lane_open(root) {
        Ok(open) => open,
        Err(error) => return Ok(Outcome::refused(vec![error.downcast::<Violation>()?])),
    };
    let mut outcome = Outcome::default();
    let mut items = Vec::new();
    for item in &open {
        let mut line = format!("{}. {} ({})", item.number, item.title, item.state.name());
        let mut fields = serde_json::json!({
            "item": item.number,
            "state": item.state.name(),
            "title": item.title,
        });
        if let Some(step) = &item.step {
            line.push_str(&format!(" — {step}"));
            fields["step"] = serde_json::json!(step);
        }
        outcome.line(line);
        items.push(fields);
    }
    if open.is_empty() {
        outcome.line("no open Mac lane item");
    }
    outcome.field("items", items);
    Ok(outcome)
}

// <step>/evidence/<NAME>.md

pub fn evidence_dir(root: &Path, target: &Target) -> PathBuf {
    root.join(&target.unit)
        .join(target.step.as_deref().unwrap_or_default())
        .join("evidence")
}

/// The step's one evidence file, when it has exactly one.
pub fn single_evidence(root: &Path, target: &Target) -> Option<PathBuf> {
    let files: Vec<PathBuf> = fs::read_dir(evidence_dir(root, target))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    match &files[..] {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// The target names a step declared in its unit's state.
pub(crate) fn declared(root: &Path, target: &Target) -> Result<bool> {
    let dir = root.join(&target.unit);
    Ok(store::is_unit(&dir)
        && store::load_unit(&dir)?
            .steps
            .contains_key(target.step.as_deref().unwrap_or_default()))
}

pub fn evidence(
    host: &dyn Host,
    root: &Path,
    target: &Target,
    name: &str,
    body: &str,
) -> Result<Outcome> {
    evidence_pinned(host, root, target, name, body, &PinArgs::default())
}

#[derive(Default)]
pub struct PinArgs<'a> {
    pub candidate: Option<&'a str>,
    pub harness: Option<&'a str>,
}

pub fn evidence_pinned(
    host: &dyn Host,
    root: &Path,
    target: &Target,
    name: &str,
    body: &str,
    pin: &PinArgs,
) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    let full = format!(
        "{}/{}",
        target.unit,
        target.step.as_deref().unwrap_or_default()
    );
    if !declared(root, target)? {
        violations.push(Violation::new(
            &full,
            "step-unknown",
            "the step is not declared",
        ));
    }
    if !is_name(name) || name.ends_with(".md") {
        violations.push(Violation::new(
            &full,
            "evidence-name",
            format!("`{name}` is not a name of letters, digits, `.`, `_` and `-` (cm adds `.md`)"),
        ));
    }
    if body.trim().is_empty() {
        violations.push(Violation::new(&full, "evidence-empty", "the body is empty"));
    }
    let path = evidence_dir(root, target).join(format!("{name}.md"));
    let rel = store::relative(root, &path);
    if path.exists() {
        violations.push(Violation::new(
            &rel,
            "evidence-exists",
            "evidence is written once; pick a new --name",
        ));
    }
    let units = crate::plan::load_units(root)?;
    let mut revision = |flag: &str, text: Option<&str>| {
        text.and_then(|text| {
            crate::holds::revision(root, &units, &target.unit, flag, text)
                .map_err(|refused| violations.push(refused))
                .ok()
        })
    };
    let candidate = revision("--candidate", pin.candidate);
    let harness = revision("--harness", pin.harness);
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    fs::create_dir_all(evidence_dir(root, target))?;
    let mut text = body.trim_end().to_owned();
    text.push('\n');
    if !store::create_new(&path, text.as_bytes())? {
        return Ok(Outcome::refused(vec![Violation::new(
            &rel,
            "evidence-exists",
            "written meanwhile",
        )]));
    }
    let now = host.now();
    let mut body = format!("- written: `{rel}`\n");
    let mut outcome = Outcome::default();
    if let Some(candidate) = candidate {
        let file = crate::evidence::CampaignFile::resolve(root, &path)?;
        let dir = root.join(&target.unit);
        let mut unit = store::load_unit(&dir)?;
        if let Some(step) = unit
            .steps
            .get_mut(target.step.as_deref().unwrap_or_default())
        {
            body.push_str(&format!(
                "- pinned: candidate {candidate}{}\n",
                harness
                    .as_ref()
                    .map(|harness| format!(", harness {harness}"))
                    .unwrap_or_default()
            ));
            outcome.field("candidate", candidate.to_string());
            outcome.field("harness", harness.as_ref().map(ToString::to_string));
            step.pins
                .push(crate::holds::pin(file, candidate, harness, &instant(now)));
            crate::commands::write_unit(&dir, &unit)?;
        }
    }
    let journal = journal_line(root, &stamp(now), &format!("evidence {full}"), &body)?;
    outcome.line(format!("wrote {rel}"));
    outcome.field("path", rel);
    outcome.field("journal", journal);
    Ok(outcome)
}
