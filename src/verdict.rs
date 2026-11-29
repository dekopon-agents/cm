#![allow(deprecated)]
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::card::{self, Answer, Card, Entry, Round, Status};
use crate::evidence::CampaignFile;
use crate::forge::GithubRepo;
use crate::host::{Host, instant, stamp};
use crate::ledger::{
    QueueItem, add_queue_item, declared, evidence_dir, guard, item_heading, journal_line, one_line,
    read_existing,
};
use crate::outcome::{Next, Outcome, Violation};
use crate::state::Evidence;
use crate::state::same_commit;
use crate::store::{
    self, CM_DIR, Target, create_new, read_json, relative, write_atomic, write_json,
};

pub const VERDICTS: &str = "verdicts.json";
pub const BLOCK: &str = "cm-review";
pub const SCOPE: &str = "coordinator-scope.md";
pub const SCOPE_HEADING: &str = "## Coordinator scope and rulings";
pub const ASTRA_MODEL: &str = "gpt-6-astra";
pub const ASTRA_EFFORT: &str = "xhigh";
pub const ASTRA_REVIEWER: &str = "astra";
const RECEIPT: &str = "receipt.json";
const NON_CONVERGENCE: &str = "non-convergence";
const RULING: &str = "Fix passes: when a review round closes fewer blocking findings than it opens, or a finding marked fixed returns, one fresh independent reader (Opus, high effort) reviews the head; the PR or design escalates to the owner only if that round also fails to converge. A third FIX REQUIRED by count alone escalates nothing. The session cap of 10 passes stands.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingType {
    Contract,
    Guideline,
    Taste,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Introduced,
    Exposed,
    Inherited,
}

impl FindingType {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "contract" => Some(FindingType::Contract),
            "guideline" => Some(FindingType::Guideline),
            "taste" => Some(FindingType::Taste),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            FindingType::Contract => "contract",
            FindingType::Guideline => "guideline",
            FindingType::Taste => "taste",
        }
    }
}

impl Origin {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "introduced" => Some(Origin::Introduced),
            "exposed" => Some(Origin::Exposed),
            "inherited" => Some(Origin::Inherited),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Origin::Introduced => "introduced",
            Origin::Exposed => "exposed",
            Origin::Inherited => "inherited",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    Accept,
    FixRequired,
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Verdict::Accept => "ACCEPT",
            Verdict::FixRequired => "FIX REQUIRED",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: FindingType,
    pub origin: Origin,
    /// `<path>:<line>`, `<path>:<start>-<end>`, or `-` for a finding with no place in a file.
    pub at: String,
    pub summary: String,
}

impl Finding {
    pub fn blocks(&self) -> bool {
        match (self.kind, self.origin) {
            (FindingType::Contract, Origin::Introduced | Origin::Exposed) => true,
            (FindingType::Contract, Origin::Inherited)
            | (FindingType::Guideline | FindingType::Taste, _) => false,
        }
    }
}

/// A parsed `cm-review` block and the verdict line after it, if the report has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    answers: BTreeMap<String, Answer>,
    pub head: String,
    pub findings: Vec<Finding>,
    pub stated: Option<Verdict>,
}

impl Block {
    pub fn verdict(&self) -> Verdict {
        if self.findings.iter().any(Finding::blocks) {
            Verdict::FixRequired
        } else {
            Verdict::Accept
        }
    }
}

pub(crate) fn is_sha(text: &str) -> bool {
    (7..=40).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn is_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 32
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub(crate) fn is_location(text: &str) -> bool {
    if text == "-" {
        return true;
    }
    let Some((path, lines)) = text.rsplit_once(':') else {
        return false;
    };
    let number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    let lines_fit = match lines.split_once('-') {
        Some((start, end)) => number(start) && number(end),
        None => number(lines),
    };
    !path.is_empty() && !path.contains(char::is_whitespace) && lines_fit
}

fn verdict_line(line: &str) -> Option<Verdict> {
    let bare = line
        .trim()
        .trim_matches(|c: char| c == '*' || c == '`' || c.is_whitespace());
    match bare {
        "ACCEPT" => Some(Verdict::Accept),
        "FIX REQUIRED" => Some(Verdict::FixRequired),
        _ => None,
    }
}

/// A fence opener's marker (three or more backticks or tildes) and its info string.
fn fence(line: &str) -> Option<(String, &str)> {
    let trimmed = line.trim_start();
    let marker = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let count = trimmed.chars().take_while(|c| *c == marker).count();
    (count >= 3).then(|| (marker.to_string().repeat(count), trimmed[count..].trim()))
}

/// One problem with a report's `cm-review` block, at its 1-based line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockError {
    Missing {
        line: usize,
    },
    /// The report holds `count` `cm-review` blocks; `line` is where the second opens.
    Several {
        line: usize,
        count: usize,
    },
    Unclosed {
        line: usize,
    },
    /// Another fenced block opens after the `cm-review` block.
    FenceAfter {
        line: usize,
    },
    /// Text other than one verdict line follows the block.
    TextAfter {
        line: usize,
    },
    Confirm {
        line: usize,
        message: String,
    },
    SecondHead {
        line: usize,
    },
    NoHead {
        line: usize,
    },
    Sha {
        line: usize,
        sha: String,
    },
    /// A line that is neither `head:` nor a five-cell finding.
    Shape {
        line: usize,
        text: String,
    },
    Id {
        line: usize,
        id: String,
    },
    DuplicateId {
        line: usize,
        id: String,
    },
    Type {
        line: usize,
        kind: String,
    },
    Origin {
        line: usize,
        origin: String,
    },
    Location {
        line: usize,
        at: String,
    },
    EmptySummary {
        line: usize,
    },
}

impl BlockError {
    pub fn line(&self) -> usize {
        match self {
            BlockError::Missing { line }
            | BlockError::Several { line, .. }
            | BlockError::Unclosed { line }
            | BlockError::FenceAfter { line }
            | BlockError::TextAfter { line }
            | BlockError::Confirm { line, .. }
            | BlockError::SecondHead { line }
            | BlockError::NoHead { line }
            | BlockError::Sha { line, .. }
            | BlockError::Shape { line, .. }
            | BlockError::Id { line, .. }
            | BlockError::DuplicateId { line, .. }
            | BlockError::Type { line, .. }
            | BlockError::Origin { line, .. }
            | BlockError::Location { line, .. }
            | BlockError::EmptySummary { line } => *line,
        }
    }
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockError::Missing { .. } => write!(
                f,
                "the report has no ```{BLOCK} block; a review report ends with one"
            ),
            BlockError::Several { count, .. } => write!(
                f,
                "the report holds {count} ```{BLOCK} blocks; exactly one ends the report"
            ),
            BlockError::Unclosed { .. } => write!(f, "the ```{BLOCK} block is never closed"),
            BlockError::FenceAfter { .. } => write!(
                f,
                "a fenced block follows the ```{BLOCK} block, which ends the report"
            ),
            BlockError::TextAfter { .. } => write!(
                f,
                "text follows the ```{BLOCK} block; only the final ACCEPT or FIX REQUIRED line may"
            ),
            BlockError::Confirm { message, .. } => f.write_str(message),
            BlockError::SecondHead { .. } => f.write_str("a second `head:` line"),
            BlockError::NoHead { .. } => {
                write!(f, "the ```{BLOCK} block names no `head: <sha>`")
            }
            BlockError::Sha { sha, .. } => write!(f, "`{sha}` is not a commit SHA"),
            BlockError::Shape { text, .. } => write!(
                f,
                "`{text}` is not `head: <sha>` or `<id> | <type> | <origin> | <file:line> | <summary>`"
            ),
            BlockError::Id { id, .. } => {
                write!(f, "`{id}` is not an id of letters, digits, `-` and `_`")
            }
            BlockError::DuplicateId { id, .. } => write!(f, "a second finding `{id}`"),
            BlockError::Type { kind, .. } => {
                write!(f, "the type `{kind}` is not contract, guideline or taste")
            }
            BlockError::Origin { origin, .. } => write!(
                f,
                "the origin `{origin}` is not introduced, exposed or inherited"
            ),
            BlockError::Location { at, .. } => write!(
                f,
                "`{at}` is not <file>:<line>, <file>:<start>-<end> or `-`"
            ),
            BlockError::EmptySummary { .. } => f.write_str("the summary is empty"),
        }
    }
}

/// Parses the `cm-review` block that ends a report. The block is the report's last fenced block;
/// only blank lines and the final `ACCEPT` or `FIX REQUIRED` line may follow it. Every problem is
/// listed with its 1-based line.
pub fn parse_report(text: &str) -> Result<Block, Vec<BlockError>> {
    let lines: Vec<&str> = text.lines().collect();
    // (info, first body line, closing fence line) for every fenced block.
    let mut blocks: Vec<(String, usize, Option<usize>)> = Vec::new();
    let mut open: Option<(String, String, usize)> = None;
    for (index, line) in lines.iter().enumerate() {
        match &open {
            None => {
                if let Some((marker, info)) = fence(line) {
                    open = Some((marker, info.to_owned(), index));
                }
            }
            Some((marker, info, start)) => {
                let trimmed = line.trim();
                if trimmed.starts_with(marker.as_str())
                    && trimmed
                        .trim_start_matches(marker.chars().next().unwrap_or('`'))
                        .is_empty()
                {
                    blocks.push((info.clone(), start + 1, Some(index)));
                    open = None;
                }
            }
        }
    }
    if let Some((_, info, start)) = open {
        blocks.push((info, start + 1, None));
    }
    let ours: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter(|(_, (info, _, _))| info.split_whitespace().next() == Some(BLOCK))
        .map(|(index, _)| index)
        .collect();
    let index = match ours[..] {
        [] => {
            return Err(vec![BlockError::Missing {
                line: lines.len().max(1),
            }]);
        }
        [one] => one,
        _ => {
            return Err(vec![BlockError::Several {
                line: blocks[ours[1]].1,
                count: ours.len(),
            }]);
        }
    };
    let (_, first, close) = &blocks[index];
    let mut errors = Vec::new();
    let Some(close) = *close else {
        return Err(vec![BlockError::Unclosed { line: *first }]);
    };
    if index + 1 != blocks.len() {
        errors.push(BlockError::FenceAfter {
            line: blocks[index + 1].1,
        });
    }
    let after: Vec<(usize, &str)> = lines[close + 1..]
        .iter()
        .enumerate()
        .map(|(offset, line)| (close + 2 + offset, *line))
        .filter(|(_, line)| !line.trim().is_empty())
        .collect();
    let stated = match after[..] {
        [] => None,
        [(_, line)] if verdict_line(line).is_some() => verdict_line(line),
        [(number, _), ..] => {
            errors.push(BlockError::TextAfter { line: number });
            None
        }
    };
    let mut head = None;
    let mut head_line = false;
    let mut findings: Vec<Finding> = Vec::new();
    let mut confirm = false;
    let mut answers = BTreeMap::new();
    for (offset, line) in lines[*first..close].iter().enumerate() {
        let number = first + offset + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(sha) = line.strip_prefix("head:") {
            let sha = sha.trim();
            if head_line {
                errors.push(BlockError::SecondHead { line: number });
            } else if !is_sha(sha) {
                errors.push(BlockError::Sha {
                    line: number,
                    sha: sha.to_owned(),
                });
            } else {
                head = Some(sha.to_lowercase());
            }
            head_line = true;
            continue;
        }
        if line == "confirm:" {
            if std::mem::replace(&mut confirm, true) {
                errors.push(BlockError::Confirm {
                    line: number,
                    message: "a second confirm marker".into(),
                });
            }
            continue;
        }
        if let Some(answer) = line.strip_prefix("answer:") {
            if !confirm {
                errors.push(BlockError::Confirm {
                    line: number,
                    message: "an answer needs a preceding confirm marker".into(),
                });
            } else {
                match Answer::parse(answer) {
                    Ok((id, answer)) => {
                        if answers.insert(id.clone(), answer).is_some() {
                            errors.push(BlockError::Confirm {
                                line: number,
                                message: format!("a second answer for {id}"),
                            });
                        }
                    }
                    Err(error) => errors.push(BlockError::Confirm {
                        line: number,
                        message: error.to_string(),
                    }),
                }
            }
            continue;
        }
        let cells: Vec<&str> = line.splitn(5, '|').map(str::trim).collect();
        let [id, kind, origin, at, summary] = cells[..] else {
            errors.push(BlockError::Shape {
                line: number,
                text: line.to_owned(),
            });
            continue;
        };
        let mut fits = true;
        let mut bad = |error: BlockError| {
            errors.push(error);
            fits = false;
        };
        if !is_id(id) {
            bad(BlockError::Id {
                line: number,
                id: id.to_owned(),
            });
        } else if findings.iter().any(|finding| finding.id == id) {
            bad(BlockError::DuplicateId {
                line: number,
                id: id.to_owned(),
            });
        }
        let kind = FindingType::parse(kind);
        if kind.is_none() {
            bad(BlockError::Type {
                line: number,
                kind: cells[1].to_owned(),
            });
        }
        let origin = Origin::parse(origin);
        if origin.is_none() {
            bad(BlockError::Origin {
                line: number,
                origin: cells[2].to_owned(),
            });
        }
        if !is_location(at) {
            bad(BlockError::Location {
                line: number,
                at: at.to_owned(),
            });
        }
        if summary.is_empty() {
            bad(BlockError::EmptySummary { line: number });
        }
        if let (true, Some(kind), Some(origin)) = (fits, kind, origin) {
            findings.push(Finding {
                id: id.to_owned(),
                kind,
                origin,
                at: at.to_owned(),
                summary: summary.to_owned(),
            });
        }
    }
    if !head_line {
        errors.push(BlockError::NoHead { line: *first });
    }
    match (head, errors.is_empty()) {
        (Some(head), true) => Ok(Block {
            answers,
            head,
            findings,
            stated,
        }),
        _ => Err(errors),
    }
}

// The ledger: .cm/verdicts.json

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdicts {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) cards: Vec<card::Index>,
    pub reviews: Vec<Recorded>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_raises: Vec<CapRaise>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapRaise {
    pub step: String,
    pub by: u32,
    pub ruling: CampaignFile,
    pub at: String,
}

const BASE_CAP: usize = 10;
const REVIEW_ROUND_CAP: usize = 3;

fn review_cap(verdicts: &Verdicts, step: &str) -> usize {
    BASE_CAP
        + verdicts
            .cap_raises
            .iter()
            .filter(|raise| raise.step == step)
            .map(|raise| raise.by as usize)
            .sum::<usize>()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    pub number: u32,
    pub at: String,
    pub step: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    pub head: String,
    pub verdict: Verdict,
    /// The verdict line the report ends with, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stated: Option<Verdict>,
    /// The report as recorded, copied under the step's `evidence/reviews/`.
    pub report: CampaignFile,
    #[serde(default)]
    pub findings: Vec<Logged>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Logged {
    #[serde(flatten)]
    pub finding: Finding,
    pub blocking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<Resolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<Closed>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    pub at: String,
    pub by: By,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum By {
    Commit(String),
    Ruling(CampaignFile),
}

impl fmt::Display for By {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            By::Commit(sha) => write!(f, "commit {sha}"),
            By::Ruling(file) => write!(f, "ruling {file}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Closed {
    pub at: String,
    pub by: String,
}

impl Recorded {
    pub fn id(&self) -> String {
        format!("R{}", self.number)
    }

    pub fn key(&self, logged: &Logged) -> String {
        if is_id(&logged.finding.id) {
            format!("{}.{}", self.id(), logged.finding.id)
        } else {
            logged.finding.id.clone()
        }
    }

    pub fn unresolved(&self) -> Vec<&Logged> {
        self.findings
            .iter()
            .filter(|logged| logged.blocking && logged.resolution.is_none())
            .collect()
    }

    /// The review was of `head`; a report may name the head by a prefix of at least 7.
    pub fn at_head(&self, head: &str) -> bool {
        same_commit(&self.head, head)
    }
}

fn verdicts_path(root: &Path) -> PathBuf {
    root.join(CM_DIR).join(VERDICTS)
}

fn read_ledger(root: &Path) -> Result<Option<Verdicts>> {
    let path = verdicts_path(root);
    match fs::symlink_metadata(&path) {
        Ok(_) => read_json(&path).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn load(root: &Path) -> Result<Verdicts> {
    Ok(read_ledger(root)?.unwrap_or_default())
}

#[derive(Debug)]
struct Unclassified {
    id: String,
    reviewer: Option<String>,
    cause: String,
}

impl fmt::Display for Unclassified {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot classify {}: {}", self.id, self.cause)
    }
}

impl std::error::Error for Unclassified {}

#[derive(Debug)]
struct Unreadable {
    id: String,
    path: String,
    cause: io::Error,
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot read the report recorded as {} at {}: {}",
            self.id, self.path, self.cause
        )
    }
}

impl std::error::Error for Unreadable {}

fn recorded_text(root: &Path, review: &Recorded) -> Result<String> {
    fs::read_to_string(root.join(review.report.as_str())).map_err(|cause| {
        Unreadable {
            id: review.id(),
            path: review.report.to_string(),
            cause,
        }
        .into()
    })
}

fn history_refusal(full: &str, error: &anyhow::Error) -> Violation {
    let path = format!("{CM_DIR}/{VERDICTS}");
    let remedy = match (
        error.downcast_ref::<Unclassified>(),
        error.downcast_ref::<Unreadable>(),
    ) {
        (_, Some(copy)) => format!(
            "restore the report copy {} (recorded as {}) before retrying",
            copy.path, copy.id
        ),
        (Some(unclassified), None) => format!(
            "{} in {path} names {}, which cm cannot classify; correct that row's reviewer by hand to the model that wrote the report before retrying",
            unclassified.id,
            unclassified
                .reviewer
                .as_ref()
                .map_or("no reviewer".to_owned(), |name| format!(
                    "reviewer `{name}`"
                )),
        ),
        (None, None) => format!("restore readable review history in {path} before retrying"),
    };
    Violation::refuse(
        &path,
        "review-history-unreadable",
        format!("cannot read the review history for {full} from {path}: {error:#}"),
        Next::settled(remedy),
    )
}

// An absent ledger is an empty history only when no review was ever recorded.
fn absent_ledger_is_empty(root: &Path, target: Option<&Target>) -> Result<()> {
    let journal = fs::read_to_string(root.join(store::JOURNAL))?;
    let journaled = journal.lines().any(|line| {
        crate::journal::is_stamped(line)
            && line
                .split_once(" — ")
                .is_some_and(|(_, title)| title.starts_with("review record "))
    });
    let copied = match target {
        Some(target) => match fs::read_dir(evidence_dir(root, target).join("reviews")) {
            Ok(mut copies) => copies.next().transpose()?.is_some(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        },
        None => false,
    };
    if journaled || copied {
        anyhow::bail!("the ledger is missing and review history already exists");
    }
    Ok(())
}

// Every writer that saves the ledger loads it here, so none can replace history it cannot read
// with an empty one.
fn load_for_write(root: &Path, target: Option<&Target>) -> Result<Verdicts> {
    match read_ledger(root)? {
        Some(verdicts) => Ok(verdicts),
        None => absent_ledger_is_empty(root, target).map(|()| Verdicts::default()),
    }
}

fn save(root: &Path, verdicts: &Verdicts) -> Result<()> {
    fs::create_dir_all(root.join(CM_DIR))?;
    write_json(&verdicts_path(root), verdicts)
}

fn full_name(target: &Target) -> String {
    format!(
        "{}/{}",
        target.unit,
        target.step.as_deref().unwrap_or_default()
    )
}

fn blocking_count(review: &Recorded) -> usize {
    review
        .findings
        .iter()
        .filter(|finding| finding.blocking)
        .count()
}

fn previous_review<'a>(
    previous: &'a [Recorded],
    step: &str,
    pr: Option<&str>,
    part: Option<&str>,
    reviewer: Option<&str>,
) -> Option<&'a Recorded> {
    previous.iter().rev().find(|before| {
        before.step == step
            && before.pr.as_deref() == pr
            && before.part.as_deref() == part
            && before.reviewer.as_deref() == reviewer
    })
}

pub(crate) fn fresh_readers(verdicts: &Verdicts) -> Vec<&Recorded> {
    let mut previous = HashMap::new();
    let mut pending = HashMap::new();
    for review in &verdicts.reviews {
        let scope = (
            review.step.as_str(),
            review.pr.as_deref(),
            review.part.as_deref(),
        );
        let count = blocking_count(review);
        let before = previous.insert((scope, review.reviewer.as_deref()), count);
        if review.reviewer.as_deref() == Some("fresh-opus") {
            pending.remove(&scope);
        } else if before.is_some_and(|before| count > before) {
            pending.insert(scope, review);
        }
    }
    let mut pending: Vec<_> = pending.into_values().collect();
    pending.sort_by_key(|review| review.number);
    pending
}

fn fix_heads<'a>(reviews: impl Iterator<Item = &'a Recorded>) -> Vec<&'a str> {
    let mut heads: Vec<&str> = Vec::new();
    for review in reviews.filter(|review| review.verdict == Verdict::FixRequired) {
        if !heads.iter().any(|head| same_commit(head, &review.head)) {
            heads.push(review.head.as_str());
        }
    }
    heads
}

fn escalation_pending(root: &Path, step: &str) -> Result<bool> {
    let title = format!("{step}: non-converging fresh reader");
    Ok(
        read_existing(&root.join(crate::templates::QUEUE_FILE))?.is_some_and(|queue| {
            crate::markdown::headings(&queue).iter().any(|heading| {
                heading.level == 2
                    && heading
                        .text
                        .split_once(". ")
                        .is_some_and(|(_, text)| text == title)
            })
        }),
    )
}

fn capped_reviewer(reviewer: Option<&str>) -> Result<bool> {
    let name = reviewer.ok_or_else(|| anyhow::anyhow!("reviewer identity is missing"))?;
    if !store::is_name(name) {
        anyhow::bail!("reviewer `{name}` is not a valid reviewer name");
    }
    let name = name.to_ascii_lowercase();
    if name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part == ASTRA_REVIEWER)
        || name.starts_with("claude-")
        || name.starts_with("opus-")
    {
        return Ok(true);
    }
    match Family::reviewer(Some(&name)) {
        Some(Family::Claude) => Ok(true),
        Some(Family::Gpt) => Ok(false),
        None => anyhow::bail!("reviewer `{name}` has no known model family"),
    }
}

fn names_step(text: &str, step: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')))
        .any(|word| {
            let mut reference = word;
            loop {
                if store::parse_target(reference, true)
                    .is_ok_and(|target| full_name(&target) == step)
                {
                    return true;
                }
                if let Some(prose) = reference.strip_suffix('.') {
                    reference = prose;
                } else if let Some(inner) = reference
                    .strip_prefix('_')
                    .and_then(|inner| inner.strip_suffix('_'))
                {
                    reference = inner;
                } else {
                    return false;
                }
            }
        })
}

fn queue_names_step(root: &Path, step: &str) -> Result<bool> {
    let Some(queue) = read_existing(&root.join(crate::templates::QUEUE_FILE))? else {
        return Ok(false);
    };
    let lines: Vec<_> = queue.lines().collect();
    let mut headings = crate::markdown::headings(&queue)
        .into_iter()
        .filter(|heading| heading.level <= 2)
        .peekable();
    while let Some(heading) = headings.next() {
        let end = headings.peek().map_or(lines.len(), |next| next.line - 1);
        if heading.level == 2
            && item_heading(heading.text).is_some()
            && lines[heading.line - 1..end]
                .iter()
                .any(|line| names_step(line, step))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn step_pr(root: &Path, target: &Target, part: Option<&str>) -> Result<Option<String>> {
    let dir = root.join(&target.unit);
    if !store::is_unit(&dir) {
        return Ok(None);
    }
    Ok(store::load_unit(&dir)?
        .steps
        .get(target.step.as_deref().unwrap_or_default())
        .and_then(|step| match part {
            Some(part) => step.parts.get(part),
            None => Some(&step.track),
        })
        .and_then(|track| track.evidence.pr.clone()))
}

type StepCards = BTreeMap<Option<String>, Card>;

fn first_pr(verdicts: &Verdicts, step: &str, pr: &Option<String>) -> Option<String> {
    verdicts
        .reviews
        .iter()
        .filter(|row| row.step == step && row.pr.is_some())
        .min_by_key(|row| row.number)
        .map_or_else(|| pr.clone(), |row| row.pr.clone())
}

fn new_card(root: &Path, step: &str, pr: Option<&str>) -> Result<Card, Violation> {
    let path = card::path(root, step, pr).map_err(|error| {
        Violation::review_card(
            step,
            &error,
            "correct the step or PR reference that names the card",
        )
    })?;
    card::ensure_missing(root, &path)?;
    Ok(Card::new(path))
}

fn entry(id: String, finding: &Finding, status: Status) -> Entry {
    Entry {
        id,
        kind: finding.kind,
        at: finding.at.clone(),
        summary: finding.summary.clone(),
        status,
    }
}

fn resolution_status(logged: &Logged) -> Status {
    match logged.resolution.as_ref().map(|resolution| &resolution.by) {
        Some(By::Commit(sha)) => Status::Fixed(sha.clone()),
        Some(By::Ruling(file)) => Status::Disputed(format!("ruling {file}")),
        None => match &logged.closed {
            Some(closed) if is_sha(&closed.by) => Status::Fixed(closed.by.clone()),
            Some(closed) => Status::Disputed(closed.by.clone()),
            None => Status::Followup,
        },
    }
}

fn same_step_report(
    root: &Path,
    cards: &StepCards,
    reviews: &[Recorded],
    hash: &str,
    before: u32,
) -> Result<bool> {
    let mut matches = false;
    for round in cards
        .values()
        .flat_map(|card| &card.rounds)
        .filter(|round| round.number < before)
    {
        match round.partless.as_deref() {
            Some("unavailable") => {
                let review = reviews
                    .iter()
                    .find(|row| row.number == round.number)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "missing verdict row for legacy step report R{}",
                            round.number
                        )
                    })?;
                matches |= card::digest(recorded_text(root, review)?.as_bytes()) == hash;
            }
            Some(sha) => matches |= sha == hash,
            None => {}
        }
    }
    Ok(matches)
}

fn load_step_cards(
    root: &Path,
    step: &str,
    pr: &Option<String>,
    verdicts: &Verdicts,
) -> Result<StepCards, Violation> {
    let first_pr = first_pr(verdicts, step, pr);
    let bound = |pr: &Option<String>| pr.clone().or_else(|| first_pr.clone());
    let mut cards = StepCards::new();
    let mut paths = HashSet::new();
    for index in verdicts.cards.iter().filter(|index| index.step == step) {
        let card = Card::indexed(root, index)?;
        if !paths.insert(card.path.clone()) || cards.insert(bound(&index.pr), card).is_some() {
            return Err(Violation::review_card(
                index.path(),
                &anyhow::anyhow!("duplicate card in the index"),
                "restore unique card entries in .cm/verdicts.json",
            ));
        }
    }
    let mut legacy: Vec<_> = verdicts
        .reviews
        .iter()
        .filter(|row| row.step == step && !cards.contains_key(&bound(&row.pr)))
        .collect();
    legacy.sort_by_key(|row| row.number);
    for row in legacy {
        let key = bound(&row.pr);
        if !cards.contains_key(&key) {
            let card = new_card(root, step, key.as_deref())?;
            if !paths.insert(card.path.clone()) {
                return Err(Violation::review_card(
                    relative(root, &card.path),
                    &anyhow::anyhow!("different PRs have the same card path"),
                    "reconcile the conflicting PR references in the step's verdict history",
                ));
            }
            cards.insert(key.clone(), card);
        }
        let capped = capped_reviewer(row.reviewer.as_deref()).map_err(|error| {
            history_refusal(
                step,
                &Unclassified {
                    id: row.id(),
                    reviewer: row.reviewer.clone(),
                    cause: format!("{error:#}"),
                }
                .into(),
            )
        })?;
        let mut counted = capped;
        let mut partless = None;
        if capped {
            if row.part.is_none() {
                partless = Some(recorded_text(root, row).map_or_else(
                    |_| "unavailable".into(),
                    |text| card::digest(text.as_bytes()),
                ));
            } else {
                let text =
                    recorded_text(root, row).map_err(|error| history_refusal(step, &error))?;
                counted = !same_step_report(
                    root,
                    &cards,
                    &verdicts.reviews,
                    &card::digest(text.as_bytes()),
                    row.number,
                )
                .map_err(|error| history_refusal(step, &error))?;
            }
        }
        let card = cards.get_mut(&key).unwrap();
        let mut findings = card.open();
        let unresolved = row.unresolved();
        for logged in &row.findings {
            let status = if unresolved.contains(&logged) {
                Status::Open
            } else {
                resolution_status(logged)
            };
            let id = row.key(logged);
            findings.insert(id.clone(), entry(id, &logged.finding, status));
        }
        let findings = findings.into_values().collect();
        card.append(Round {
            number: row.number,
            head: row.head.clone(),
            counted,
            partless,
            findings,
        })
        .map_err(|error| {
            Violation::review_card(
                relative(root, &card.path),
                &error,
                "repair the legacy finding or round in .cm/verdicts.json before migrating it",
            )
        })?;
    }
    if !cards.contains_key(pr) {
        let card = new_card(root, step, pr.as_deref())?;
        if paths.contains(&card.path) {
            return Err(Violation::review_card(
                relative(root, &card.path),
                &anyhow::anyhow!("different PRs have the same card path"),
                "reconcile the step's current PR reference with its verdict history",
            ));
        }
        cards.insert(pr.clone(), card);
    }
    Ok(cards)
}

fn card_findings(
    block: &mut Block,
    card: &Card,
    reviews: &[Recorded],
    step: &str,
    number: u32,
) -> Result<Vec<Entry>, Vec<Violation>> {
    let baseline = card.baseline(&block.head);
    let mut open = card.open();
    let owed: BTreeSet<&String> = baseline
        .keys()
        .chain(open.keys().filter(|id| !card.raised_at(id, &block.head)))
        .collect();
    let violations: Vec<_> = owed
        .iter()
        .filter(|id| !block.answers.contains_key(**id))
        .map(|id| Violation::card_open_unanswered(step, id))
        .chain(
            block
                .answers
                .keys()
                .filter(|id| !baseline.contains_key(*id) && !open.contains_key(*id))
                .map(|id| Violation::card_answer_unknown(step, id)),
        )
        .collect();
    if !violations.is_empty() {
        return Err(violations);
    }
    let mut findings: Vec<_> = block
        .findings
        .iter()
        .map(|finding| {
            let status = if finding.blocks() {
                Status::Open
            } else {
                Status::Followup
            };
            entry(format!("R{number}.{}", finding.id), finding, status)
        })
        .collect();
    for (id, answer) in &block.answers {
        let mut entry = open.get(id).or_else(|| baseline.get(id)).cloned().unwrap();
        entry.at.clone_from(&answer.at);
        entry.status.clone_from(&answer.status);
        open.insert(id.clone(), entry);
        if answer.status == Status::Open {
            let (round, finding) = id.split_once('.').unwrap();
            let origin = reviews
                .iter()
                .find(|review| review.step == step && review.id() == round)
                .and_then(|review| {
                    review
                        .findings
                        .iter()
                        .find(|logged| logged.finding.id == finding)
                });
            let Some(origin) = origin else {
                return Err(vec![Violation::review_card(
                    card.path.display().to_string(),
                    &anyhow::anyhow!("missing verdict finding {id}"),
                    "restore the original finding in .cm/verdicts.json",
                )]);
            };
            if origin.blocking {
                let mut finding = origin.finding.clone();
                finding.id.clone_from(id);
                finding.at.clone_from(&answer.at);
                block.findings.push(finding);
            }
        }
    }
    findings.extend(open.into_values());
    Ok(findings)
}

fn save_record(
    root: &Path,
    verdicts: &mut Verdicts,
    step: &str,
    cards: &StepCards,
    report: &Path,
) -> Result<()> {
    let changed: Vec<_> = cards.iter().filter(|(_, card)| card.changed()).collect();
    let mut written = Vec::<&Card>::new();
    let result: Result<()> = (|| {
        for (pr, card) in changed {
            card.write()?;
            written.push(card);
            let index = card.index(root, step, pr.clone());
            if let Some(row) = verdicts
                .cards
                .iter_mut()
                .find(|row| row.path() == index.path())
            {
                *row = index;
            } else {
                verdicts.cards.push(index);
            }
        }
        save(root, verdicts)
    })();
    if let Err(mut error) = result {
        for card in written.into_iter().rev() {
            if let Err(restore) = card.restore() {
                error = error.context(format!("restoring {}: {restore:#}", card.path.display()));
            }
        }
        if let Err(remove) = fs::remove_file(report) {
            error = error.context(format!("removing {}: {remove}", report.display()));
        }
        return Err(error);
    }
    Ok(())
}

pub fn record(
    host: &dyn Host,
    root: &Path,
    target: &Target,
    report: &Path,
    reviewer: Option<&str>,
    part: Option<&str>,
) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    let journal_sound = violations.is_empty();
    let full = full_name(target);
    let mut non_convergence_block = false;
    if !declared(root, target)? {
        violations.push(Violation::new(
            &full,
            "step-unknown",
            "the step is not declared",
        ));
    } else {
        let unit = store::load_unit(&root.join(&target.unit))?;
        let step = &unit.steps[target.step.as_deref().unwrap_or_default()];
        non_convergence_block = matches!(&step.track.state,
            crate::state::Phase::Blocked(reason) if reason == NON_CONVERGENCE);
        if let Some(part) = part {
            if !step.parts.contains_key(part) {
                violations.push(Violation::new(
                    &full,
                    "part-unknown",
                    format!("the step declares no part `{part}`"),
                ));
            }
        } else if !step.parts.is_empty() {
            violations.push(Violation::new(
                &full,
                "review-part",
                "the step has parts; select the reviewed part with --part NAME",
            ));
        }
    }
    if let Some(kind) = reviewer.filter(|kind| !store::is_name(kind)) {
        violations.push(Violation::refuse(
            &full,
            "review-reviewer",
            format!("`{kind}` is not a name of letters, digits, `.`, `_` and `-`"),
            Next::settled("supply `--reviewer <astra|claude>` (or the model's own name, such as `fresh-opus`) with the report"),
        ));
    }
    let shown = report.display().to_string();
    let mut block = match fs::read_to_string(report) {
        Err(error) => {
            violations.push(Violation::new(
                &shown,
                "review-report",
                format!("cannot read the report: {error}"),
            ));
            None
        }
        Ok(text) => match parse_report(&text) {
            Ok(block) => Some((block, text)),
            Err(errors) => {
                violations.extend(errors.into_iter().map(|error| {
                    Violation::new(&shown, "review-block", error.to_string()).at(error.line())
                }));
                None
            }
        },
    };
    let mut verdicts = match load_for_write(root, Some(target)) {
        Ok(history) => history,
        Err(error) => {
            violations.push(history_refusal(&full, &error));
            return Ok(Outcome::refused(violations));
        }
    };
    let pr = step_pr(root, target, part)?;
    let number = verdicts
        .reviews
        .iter()
        .map(|review| review.number)
        .max()
        .unwrap_or(0)
        + 1;
    let name = match reviewer {
        Some(kind) => format!("R{number}-{kind}.md"),
        None => format!("R{number}.md"),
    };
    let copy = evidence_dir(root, target).join("reviews").join(name);
    let copy_rel = relative(root, &copy);
    if copy.exists() {
        violations.push(Violation::new(
            &copy_rel,
            "review-exists",
            "a report is already recorded at this path; .cm/verdicts.json is behind the step's evidence",
        ));
    }
    if let Some((_, text)) = &block
        // A report is recorded once per step, except that one recorded before the step had parts
        // may be recorded again for a part, so its receipt can bind there; a report recorded for
        // one part never serves another.
        && let Some(again) = verdicts.reviews.iter().find(|review| {
            review.step == full
                && (review.part.is_some()
                    || (review.part.as_deref() == part
                        // A review recorded before pr-open names no PR: it stands for this one.
                        && (review.pr.is_none() || pr.is_none() || review.pr == pr)))
                && fs::read_to_string(root.join(review.report.as_str()))
                    .ok()
                    .as_ref()
                    == Some(text)
        })
    {
        violations.push(Violation::new(
            &full,
            "review-duplicate",
            format!(
                "this report is already recorded as {} ({})",
                again.id(),
                again.report
            ),
        ));
    }
    if !violations.is_empty() {
        if journal_sound {
            journal_raises(root, &verdicts)?;
        }
        return Ok(Outcome::refused(violations));
    }
    let (review, report_text) = block.as_mut().unwrap();
    let mut cards = match load_step_cards(root, &full, &pr, &verdicts) {
        Ok(cards) => cards,
        Err(violation) => return Ok(Outcome::refused(vec![violation])),
    };
    let capped = match capped_reviewer(reviewer) {
        Ok(capped) => capped,
        Err(error) => {
            return Ok(Outcome::refused(vec![Violation::refuse(
                &full,
                "review-reviewer",
                format!("cannot count review rounds: {error}"),
                Next::settled(
                    "supply `--reviewer <astra|claude>` (or the model's own name, such as `fresh-opus`) with the report",
                ),
            )]));
        }
    };
    let hash = card::digest(report_text.as_bytes());
    let counted = capped
        && match part {
            Some(_) => match same_step_report(root, &cards, &verdicts.reviews, &hash, number) {
                Ok(rebound) => !rebound,
                Err(error) => return Ok(Outcome::refused(vec![history_refusal(&full, &error)])),
            },
            None => true,
        };
    let round = cards
        .values()
        .flat_map(|card| &card.rounds)
        .filter(|round| round.counted)
        .count()
        + usize::from(counted);
    if counted && round > REVIEW_ROUND_CAP {
        let queue = queue_names_step(root, &full);
        if !matches!(queue, Ok(true)) {
            return Ok(Outcome::refused(vec![Violation::review_round_cap(
                host.prefix(),
                &full,
                round,
                queue.err(),
            )]));
        }
    }
    let card = cards.get_mut(&pr).unwrap();
    let card_rows = match card_findings(review, card, &verdicts.reviews, &full, number) {
        Ok(rows) => rows,
        Err(violations) => return Ok(Outcome::refused(violations)),
    };
    if let Err(error) = card.append(Round {
        number,
        head: review.head.clone(),
        counted,
        partless: (counted && part.is_none()).then_some(hash),
        findings: card_rows,
    }) {
        return Ok(Outcome::refused(vec![Violation::review_card(
            relative(root, &card.path),
            &error,
            "correct the report finding or round named in the error",
        )]));
    }
    let card_rel = relative(root, &card.path);
    let heads = fix_heads(
        verdicts
            .reviews
            .iter()
            .filter(|review| review.step == full && review.pr == pr),
    );
    let new_pass = block.as_ref().is_some_and(|(block, _)| {
        block.verdict() == Verdict::FixRequired
            && !heads.iter().any(|head| same_commit(head, &block.head))
    });
    let passes = heads.len() + usize::from(new_pass);
    if journal_sound {
        journal_raises(root, &verdicts)?;
    }
    let cap = review_cap(&verdicts, &full);
    if new_pass && passes > cap {
        let message = if cap == BASE_CAP {
            "session cap of 10 passes; an 11th fix pass on the current PR is refused; an owner ruling raises it: `cm review cap-raise <step> --by <1-3> --ruling <file>`".to_owned()
        } else {
            format!(
                "session cap of {cap} passes (10 plus {} raised by owner ruling); fix pass {passes} on the current PR is refused; a further ruling raises it: `cm review cap-raise <step> --by <1-3> --ruling <file>`",
                cap - BASE_CAP
            )
        };
        violations.push(Violation::new(&full, "review-cap", message));
    }
    let Some((block, text)) = block.filter(|_| violations.is_empty()) else {
        return Ok(Outcome::refused(violations));
    };
    let verdict = block.verdict();
    let now = host.now();
    let part_heads =
        fix_heads(verdicts.reviews.iter().filter(|review| {
            review.step == full && review.pr == pr && review.part.as_deref() == part
        }));
    let rounds = part_heads.len()
        + usize::from(
            verdict == Verdict::FixRequired
                && !part_heads.iter().any(|head| same_commit(head, &block.head)),
        );
    let findings: Vec<Logged> = block
        .findings
        .iter()
        .map(|finding| Logged {
            blocking: finding.blocks(),
            finding: finding.clone(),
            resolution: None,
            closed: None,
        })
        .collect();
    let previous = if reviewer == Some("fresh-opus") {
        fresh_readers(&verdicts)
            .into_iter()
            .find(|review| review.step == full && review.pr == pr && review.part.as_deref() == part)
            .or_else(|| {
                verdicts.reviews.iter().rev().find(|review| {
                    review.step == full && review.pr == pr && review.part.as_deref() == part
                })
            })
            .map(|baseline| {
                verdicts
                    .reviews
                    .iter()
                    .filter(|review| {
                        review.step == full
                            && review.pr == pr
                            && review.part.as_deref() == part
                            && review.at_head(&baseline.head)
                    })
                    .max_by_key(|review| blocking_count(review))
                    .unwrap_or(baseline)
            })
    } else {
        previous_review(&verdicts.reviews, &full, pr.as_deref(), part, reviewer)
    };
    let converging = match previous {
        Some(before) => Some(
            findings.iter().filter(|finding| finding.blocking).count() <= blocking_count(before),
        ),
        None if reviewer == Some("fresh-opus") => None,
        None => Some(true),
    };
    let escalate = converging == Some(false) && reviewer == Some("fresh-opus");
    let mut queued = None;
    if escalate && !non_convergence_block && !escalation_pending(root, &full)? {
        let earlier = previous.expect("a non-converging review has a previous round");
        let title = format!("{full}: non-converging fresh reader");
        let context = format!(
            "{full}{} still fails to converge after an independent Opus read; the reports are `{}` and `{copy_rel}`. Ruling: {RULING}",
            part.map(|part| format!(" part {part}")).unwrap_or_default(),
            earlier.report,
        );
        let question = format!("Should {full} take another fix round, be re-scoped, or stop?");
        let item = QueueItem {
            title: &title,
            context: &context,
            question: &question,
            recommendation: "Read the reports; rule in the step's evidence/coordinator-scope.md, then `cm unblock` it or re-scope it",
        };
        let outcome = add_queue_item(host, root, &item, Vec::new())?;
        if !outcome.ok() {
            return Ok(outcome);
        }
        queued = outcome.fields.get("item").cloned();
    }
    fs::create_dir_all(copy.parent().unwrap_or(root))?;
    if !create_new(&copy, text.as_bytes())? {
        return Ok(Outcome::refused(vec![Violation::new(
            &copy_rel,
            "review-exists",
            "written meanwhile",
        )]));
    }
    let report_file = CampaignFile::resolve(root, &copy).map_err(anyhow::Error::from)?;
    let recorded = Recorded {
        number,
        at: instant(now),
        step: full.clone(),
        reviewer: reviewer.map(str::to_owned),
        pr: pr.clone(),
        part: part.map(str::to_owned),
        head: block.head.clone(),
        verdict,
        stated: block.stated,
        report: report_file.clone(),
        findings,
    };
    let id = recorded.id();
    let blocking: Vec<String> = recorded
        .findings
        .iter()
        .filter(|logged| logged.blocking)
        .map(|logged| recorded.key(logged))
        .collect();
    let followups: Vec<String> = recorded
        .findings
        .iter()
        .filter(|logged| !logged.blocking)
        .map(|logged| recorded.key(logged))
        .collect();
    verdicts.reviews.push(recorded);
    save_record(root, &mut verdicts, &full, &cards, &copy)?;
    let mut body = format!(
        "- report: `{copy_rel}` @{}{}\n",
        block.head,
        reviewer
            .map(|kind| format!(" by {kind}"))
            .unwrap_or_default()
    );
    if !blocking.is_empty() {
        body.push_str(&format!("- blocking: {}\n", blocking.join(", ")));
    }
    if !followups.is_empty() {
        body.push_str(&format!("- follow-ups: {}\n", followups.join(", ")));
    }
    let mismatch = block.stated.filter(|stated| *stated != verdict);
    if let Some(stated) = mismatch {
        body.push_str(&format!(
            "- the report says {stated}; cm computes {verdict} from its findings\n"
        ));
    }
    if let Some(part) = part {
        body.push_str(&format!("- part: {part}\n"));
    }
    if converging == Some(false) {
        body.push_str(&format!("- converging: false; ruling: “{RULING}”\n"));
    }
    let journal = journal_line(
        root,
        &stamp(now),
        &format!("review record {full} {id}: {verdict}"),
        &body,
    )?;
    let mut blocked = None;
    if escalate {
        let evidence = Evidence {
            file: Some(report_file),
            ..Evidence::default()
        };
        blocked = crate::commands::block_step(root, target, NON_CONVERGENCE, now, &evidence)?;
    }
    let mut outcome = Outcome::default();
    outcome.line(format!(
        "{id} {full} @{}: {verdict} ({} blocking, {} follow-up(s)); report {copy_rel}",
        block.head,
        blocking.len(),
        followups.len()
    ));
    if let Some(stated) = mismatch {
        outcome.line(format!(
            "the report says {stated}; cm computes {verdict}: only an introduced or exposed contract finding blocks"
        ));
    }
    if let Some(converging) = converging {
        outcome.line(format!("converging: {converging}"));
    }
    if escalate {
        outcome.line(format!(
            "non-converging fresh reader: {full}{}; owner-queue item {}",
            if blocked.is_some() {
                format!(" → blocked:{NON_CONVERGENCE}")
            } else {
                String::new()
            },
            queued
                .as_ref()
                .map_or_else(|| "—".to_owned(), Value::to_string)
        ));
    }
    outcome.field("id", id);
    outcome.field("verdict", verdict.to_string());
    outcome.field("head", block.head);
    outcome.field("report", copy_rel);
    outcome.field("card", card_rel);
    outcome.field("blocking", blocking);
    outcome.field("followups", followups);
    outcome.field("part", part.map(str::to_owned));
    outcome.field("converging", converging);
    outcome.field("rounds", rounds);
    outcome.field("passes", passes);
    outcome.field("owner_queue", queued.unwrap_or(Value::Null));
    outcome.field("blocked", blocked.is_some());
    outcome.field("journal", journal);
    Ok(outcome)
}

pub fn cap_raise(
    host: &dyn Host,
    root: &Path,
    target: &Target,
    by: u32,
    ruling: &Path,
) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    let mut verdicts = match load_for_write(root, Some(target)) {
        Ok(verdicts) => verdicts,
        Err(error) => {
            violations.push(history_refusal(&full_name(target), &error));
            return Ok(Outcome::refused(violations));
        }
    };
    let repaired = if violations.is_empty() {
        journal_raises(root, &verdicts)?
    } else {
        Vec::new()
    };
    let full = full_name(target);
    if !declared(root, target)? {
        violations.push(Violation::new(
            &full,
            "step-unknown",
            "the step is not declared",
        ));
    }
    let file = match CampaignFile::resolve(root, ruling) {
        Err(error) => {
            violations.push(Violation::new(&full, "cap-ruling", error.to_string()));
            None
        }
        Ok(file) if file.as_str().contains(['\n', '\r']) => {
            violations.push(Violation::new(
                &full,
                "cap-ruling",
                format!(
                    "`{}` holds a line break, which the journal cannot name; rename the ruling",
                    file.as_str().escape_default()
                ),
            ));
            None
        }
        Ok(file) => {
            if !committed_as_it_stands(root, &file) {
                violations.push(Violation::new(
                    &full,
                    "cap-ruling",
                    format!("`{file}` is not committed as it stands; commit the ruling, then raise the cap"),
                ));
            }
            if let Some(earlier) = verdicts
                .cap_raises
                .iter()
                .find(|raise| raise.ruling == file)
            {
                violations.push(Violation::new(
                    &full,
                    "cap-raise-done",
                    format!(
                        "`{file}` already raised the cap of {} by {} at {}",
                        earlier.step, earlier.by, earlier.at
                    ),
                ));
            }
            Some(file)
        }
    };
    let mut outcome = Outcome::default();
    for heading in &repaired {
        outcome.line(format!("journaled an earlier raise: {heading}"));
    }
    let Some(file) = file.filter(|_| violations.is_empty()) else {
        outcome.violations = violations;
        return Ok(outcome);
    };
    let now = host.now();
    verdicts.cap_raises.push(CapRaise {
        step: full.clone(),
        by,
        ruling: file.clone(),
        at: instant(now),
    });
    save(root, &verdicts)?;
    let (title, body, cap) = raise_entry(&verdicts.cap_raises, verdicts.cap_raises.len() - 1);
    let journal = journal_line(root, &stamp(now), &title, &body)?;
    outcome.line(format!(
        "{full}: review cap raised by {by} to {cap} passes by {file}"
    ));
    outcome.field("cap", cap);
    outcome.field("ruling", file.as_str());
    outcome.field("journal", journal);
    Ok(outcome)
}

// The ruling's HEAD entry is a regular-file blob whose bytes are the working file's.
fn committed_as_it_stands(root: &Path, file: &CampaignFile) -> bool {
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(root)
            .arg("--literal-pathspecs")
            .args(args)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| output.stdout)
    };
    let Some(listed) = git(&["ls-tree", "-z", "HEAD", "--", file.as_str()]) else {
        return false;
    };
    let entries: Vec<&[u8]> = listed
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .collect();
    let [entry] = entries[..] else {
        return false;
    };
    let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
        return false;
    };
    if &entry[tab + 1..] != file.as_str().as_bytes() {
        return false;
    }
    let fields: Vec<&[u8]> = entry[..tab].split(|byte| *byte == b' ').collect();
    let [mode, b"blob", id] = fields[..] else {
        return false;
    };
    if !matches!(mode, b"100644" | b"100755") {
        return false;
    }
    let Ok(id) = std::str::from_utf8(id) else {
        return false;
    };
    git(&["cat-file", "blob", id])
        .is_some_and(|recorded| fs::read(root.join(file.as_str())).is_ok_and(|now| now == recorded))
}

// Appends the journal entry of every saved raise that JOURNAL.md does not hold, oldest first,
// so a raise saved before a failed journal write is journaled before anything counts on it.
fn journal_raises(root: &Path, verdicts: &Verdicts) -> Result<Vec<String>> {
    let raises = &verdicts.cap_raises;
    if raises.is_empty() {
        return Ok(Vec::new());
    }
    let journal = fs::read_to_string(root.join(store::JOURNAL))?;
    let mut written = Vec::new();
    for (index, raise) in raises.iter().enumerate() {
        let (title, body, _) = raise_entry(raises, index);
        let stamp = crate::plan::instant(&raise.at).map_or_else(|| raise.at.clone(), stamp);
        if !journal.contains(&crate::journal::entry(&stamp, &title, Some(&body))) {
            written.push(journal_line(root, &stamp, &title, &body)?);
        }
    }
    Ok(written)
}

// The journal title and body of `raises[index]`, and the step's cap once it was saved.
fn raise_entry(raises: &[CapRaise], index: usize) -> (String, String, usize) {
    let raise = &raises[index];
    let cap = BASE_CAP
        + raises[..=index]
            .iter()
            .filter(|earlier| earlier.step == raise.step)
            .map(|earlier| earlier.by as usize)
            .sum::<usize>();
    (
        format!("review cap-raise {} +{}", raise.step, raise.by),
        format!("- ruling: {}\n- cap: {cap} passes\n", raise.ruling),
        cap,
    )
}

/// What `--by` names: a ruling file inside the campaign, else a commit SHA.
fn by_of(root: &Path, text: &str, path: &Path) -> Result<By, String> {
    if path.exists() {
        return CampaignFile::resolve(root, path)
            .map(By::Ruling)
            .map_err(|error| error.to_string());
    }
    if is_sha(text) {
        return Ok(By::Commit(text.to_lowercase()));
    }
    Err(format!(
        "`{text}` is neither a commit SHA nor a ruling file in the campaign"
    ))
}

/// `R<n>.<id>` names one finding and every copy carried from it; a bare `<id>` the latest holding it.
fn find(
    verdicts: &Verdicts,
    step: Option<&str>,
    id: &str,
) -> Option<(String, Vec<(usize, usize)>)> {
    let mut id = id;
    while let Some((round, rest)) = id.split_once('.')
        && rest.contains('.')
        && round
            .strip_prefix('R')
            .is_some_and(|number| number.parse::<u32>().is_ok())
    {
        id = rest;
    }
    let in_step = |review: &&Recorded| step.is_none_or(|step| review.step == step);
    let key = if id.contains('.') {
        id.to_owned()
    } else {
        verdicts
            .reviews
            .iter()
            .rev()
            .filter(in_step)
            .find_map(|review| {
                review
                    .findings
                    .iter()
                    .find(|logged| logged.finding.id == id)
                    .map(|logged| review.key(logged))
            })?
    };
    let occurrences: Vec<_> = verdicts
        .reviews
        .iter()
        .enumerate()
        .filter(|(_, review)| in_step(review))
        .flat_map(|(i, review)| {
            review
                .findings
                .iter()
                .enumerate()
                .filter(|(_, logged)| review.key(logged) == key)
                .map(move |(j, _)| (i, j))
        })
        .collect();
    (!occurrences.is_empty()).then_some((key, occurrences))
}

pub fn resolve(
    host: &dyn Host,
    root: &Path,
    target: &Target,
    id: &str,
    by: &str,
    by_path: &Path,
) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    let full = full_name(target);
    let mut verdicts = match load_for_write(root, Some(target)) {
        Ok(verdicts) => verdicts,
        Err(error) => {
            violations.push(history_refusal(&full, &error));
            return Ok(Outcome::refused(violations));
        }
    };
    let by = match by_of(root, by, by_path) {
        Ok(by) => Some(by),
        Err(message) => {
            violations.push(Violation::new(&full, "resolve-by", message));
            None
        }
    };
    let now = host.now();
    let Some((key, occurrences)) = find(&verdicts, Some(&full), id) else {
        violations.push(Violation::new(
            &full,
            "finding-unknown",
            format!("no recorded review of {full} holds a finding `{id}`"),
        ));
        return Ok(Outcome::refused(violations));
    };
    let blocking: Vec<_> = occurrences
        .into_iter()
        .filter(|&(i, j)| verdicts.reviews[i].findings[j].blocking)
        .collect();
    if blocking.is_empty() {
        violations.push(Violation::new(
            &full,
            "resolve-not-blocking",
            format!("{key} is a follow-up, not a blocking finding; close it with `cm followups close {key} --by …`"),
        ));
    }
    let outstanding: Vec<_> = blocking
        .iter()
        .copied()
        .filter(|&(i, j)| verdicts.reviews[i].findings[j].resolution.is_none())
        .collect();
    if let Some(done) = blocking
        .iter()
        .rev()
        .find_map(|&(i, j)| verdicts.reviews[i].findings[j].resolution.as_ref())
        .filter(|_| outstanding.is_empty())
    {
        violations.push(Violation::new(
            &full,
            "resolve-done",
            format!("{key} was resolved at {} by {}", done.at, done.by),
        ));
    }
    let Some(by) = by.filter(|_| violations.is_empty()) else {
        return Ok(Outcome::refused(violations));
    };
    let resolution = Resolution {
        at: instant(now),
        by: by.clone(),
    };
    for (i, j) in outstanding {
        verdicts.reviews[i].findings[j].resolution = Some(resolution.clone());
    }
    save(root, &verdicts)?;
    let journal = journal_line(
        root,
        &stamp(now),
        &format!("review resolve {full} {key}"),
        &format!("- by: {by}\n"),
    )?;
    let mut outcome = Outcome::default();
    outcome.line(format!("{key} resolved by {by}"));
    outcome.field("id", key);
    outcome.field("by", serde_json::to_value(&by)?);
    outcome.field("journal", journal);
    Ok(outcome)
}

// Follow-ups

fn followup_json(review: &Recorded, logged: &Logged) -> Value {
    json!({
        "id": review.key(logged),
        "step": review.step,
        "pr": review.pr,
        "head": review.head,
        "type": logged.finding.kind.name(),
        "origin": logged.finding.origin.name(),
        "at": logged.finding.at,
        "summary": logged.finding.summary,
        "status": if logged.closed.is_some() { "closed" } else { "open" },
        "closed": logged.closed.as_ref().map(|closed| json!({"at": closed.at, "by": closed.by})),
    })
}

fn pr_short(pr: Option<&str>) -> String {
    pr.and_then(|url| {
        let repo = GithubRepo::of_pr(url)?;
        let number = url.rsplit('/').next()?;
        Some(format!("{repo}#{number}"))
    })
    .unwrap_or_else(|| "—".to_owned())
}

/// Every non-blocking finding recorded in the campaign; `epoch` lists only the open ones, grouped
/// by repository as Markdown checklist lines for the epoch's cleanup PR.
pub fn followups(root: &Path, epoch: bool) -> Result<Outcome> {
    let verdicts = load(root)?;
    let all: Vec<(&Recorded, &Logged)> = verdicts
        .reviews
        .iter()
        .flat_map(|review| {
            review
                .findings
                .iter()
                .filter(|logged| !logged.blocking)
                .map(move |logged| (review, logged))
        })
        .filter(|(_, logged)| !epoch || logged.closed.is_none())
        .collect();
    let mut outcome = Outcome::default();
    if epoch {
        let mut repos: Vec<String> = all
            .iter()
            .map(|(review, _)| {
                review
                    .pr
                    .as_deref()
                    .and_then(GithubRepo::of_pr)
                    .map_or_else(|| "—".to_owned(), |repo| repo.to_string())
            })
            .collect();
        repos.sort();
        repos.dedup();
        for repo in &repos {
            outcome.line(format!("### {repo}"));
            outcome.line(String::new());
            for (review, logged) in all.iter().filter(|(review, _)| {
                review
                    .pr
                    .as_deref()
                    .and_then(GithubRepo::of_pr)
                    .map_or_else(|| "—".to_owned(), |repo| repo.to_string())
                    == *repo
            }) {
                outcome.line(format!(
                    "- [ ] `{}` ({}, {}): {} — {}, {} {}",
                    logged.finding.at,
                    logged.finding.kind.name(),
                    logged.finding.origin.name(),
                    logged.finding.summary,
                    review.key(logged),
                    review.step,
                    pr_short(review.pr.as_deref()),
                ));
            }
            outcome.line(String::new());
        }
    } else {
        for (review, logged) in &all {
            let status = logged.closed.as_ref().map_or_else(
                || "open".to_owned(),
                |closed| format!("closed ({})", closed.by),
            );
            outcome.line(format!(
                "{} {status} {} {} {}/{} {} — {}",
                review.key(logged),
                review.step,
                pr_short(review.pr.as_deref()),
                logged.finding.kind.name(),
                logged.finding.origin.name(),
                logged.finding.at,
                logged.finding.summary,
            ));
        }
    }
    if all.is_empty() {
        outcome.line(if epoch {
            "no open follow-ups"
        } else {
            "no follow-ups recorded"
        });
    }
    outcome.field(
        "followups",
        all.iter()
            .map(|(review, logged)| followup_json(review, logged))
            .collect::<Vec<_>>(),
    );
    Ok(outcome)
}

pub fn close_followup(host: &dyn Host, root: &Path, id: &str, by: &str) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    one_line("--by", by, &mut violations, VERDICTS);
    let mut verdicts = match load_for_write(root, None) {
        Ok(verdicts) => verdicts,
        Err(error) => {
            violations.push(history_refusal("the campaign", &error));
            return Ok(Outcome::refused(violations));
        }
    };
    let now = host.now();
    let Some((key, occurrences)) = id
        .contains('.')
        .then(|| find(&verdicts, None, id))
        .flatten()
    else {
        violations.push(Violation::new(
            VERDICTS,
            "finding-unknown",
            format!("`{id}` names no recorded follow-up; ids are R<n>.<finding>, as `cm followups` lists them"),
        ));
        return Ok(Outcome::refused(violations));
    };
    let (i, j) = occurrences[0];
    let logged = &mut verdicts.reviews[i].findings[j];
    if logged.blocking {
        violations.push(Violation::new(
            VERDICTS,
            "followup-blocking",
            format!("{key} is a blocking finding; resolve it with `cm review resolve <step> {key} --by …`"),
        ));
    }
    if let Some(closed) = &logged.closed {
        violations.push(Violation::new(
            VERDICTS,
            "followup-closed",
            format!("{key} was closed at {} by {}", closed.at, closed.by),
        ));
    }
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    logged.closed = Some(Closed {
        at: instant(now),
        by: by.trim().to_owned(),
    });
    save(root, &verdicts)?;
    let journal = journal_line(
        root,
        &stamp(now),
        &format!("followups close {key}"),
        &format!("- by: {}\n", by.trim()),
    )?;
    let mut outcome = Outcome::default();
    outcome.line(format!("{key} closed by {}", by.trim()));
    outcome.field("id", key);
    outcome.field("journal", journal);
    Ok(outcome)
}

// Briefs: <step>/evidence/coordinator-scope.md

pub fn scope_path(root: &Path, target: &Target) -> PathBuf {
    evidence_dir(root, target).join(SCOPE)
}

pub fn ruling(host: &dyn Host, root: &Path, target: &Target, text: &str) -> Result<Outcome> {
    let (_lock, mut violations) = guard(root)?;
    let full = full_name(target);
    if !declared(root, target)? {
        violations.push(Violation::new(
            &full,
            "step-unknown",
            "the step is not declared",
        ));
    }
    one_line("the ruling", text, &mut violations, &full);
    let path = scope_path(root, target);
    let rel = relative(root, &path);
    let current = read_existing(&path)?;
    if !violations.is_empty() {
        return Ok(Outcome::refused(violations));
    }
    let now = host.now();
    let at = stamp(now);
    let date = now.strftime("%Y-%m-%d").to_string();
    let mut next = current
        .clone()
        .unwrap_or_else(|| format!("# Scope and coordinator rulings: {full}\n\n"));
    if !next.ends_with('\n') {
        next.push('\n');
    }
    let line = format!("- {date}: {}", text.trim());
    next.push_str(&line);
    next.push('\n');
    fs::create_dir_all(evidence_dir(root, target))?;
    write_atomic(&path, next.as_bytes())?;
    let mut body = format!("- {rel}: `{line}`\n");
    if current.is_none() {
        body.push_str("- created the scope file\n");
    }
    let journal = journal_line(root, &at, &format!("ruling {full}"), &body)?;
    let mut outcome = Outcome::default();
    outcome.line(format!("{rel}: {line}"));
    outcome.field("path", rel);
    outcome.field("line", line);
    outcome.field("journal", journal);
    Ok(outcome)
}

/// The step's kickoff, then its scope file under [`SCOPE_HEADING`]: the brief the coordinator
/// hands every reviewer.
pub fn brief(root: &Path, target: &Target) -> Result<Outcome> {
    let full = full_name(target);
    let kickoff = root.join(&full).join("kickoff.md");
    let Some(kickoff_text) = read_existing(&kickoff)? else {
        return Ok(Outcome::refused(vec![Violation::new(
            &full,
            "packet-kickoff",
            "the step folder has no kickoff.md",
        )]));
    };
    let path = scope_path(root, target);
    let rel = relative(root, &path);
    let scope = read_existing(&path)?;
    let mut text = kickoff_text.trim_end().to_owned();
    text.push_str(&format!("\n\n{SCOPE_HEADING}\n\n"));
    match &scope {
        Some(scope) => text.push_str(scope.trim_end()),
        None => text.push_str(&format!(
            "No rulings are recorded for {full} (`{rel}` does not exist)."
        )),
    }
    let unit = root.join(&target.unit);
    let mut cards = Vec::new();
    if store::is_unit(&unit)
        && let Some(step) = store::load_unit(&unit)?
            .steps
            .get(target.step.as_deref().unwrap_or_default())
    {
        let tracks = if step.parts.is_empty() {
            vec![&step.track]
        } else {
            step.parts.values().collect()
        };
        let verdicts = load(root)?;
        for track in tracks {
            let pr = &track.evidence.pr;
            let first = first_pr(&verdicts, &full, pr);
            let bound = |pr: &Option<String>| pr.clone().or_else(|| first.clone());
            let rel = match verdicts
                .cards
                .iter()
                .find(|index| index.step == full && bound(&index.pr) == bound(pr))
            {
                Some(index) => index.path().to_owned(),
                None => relative(root, &card::path(root, &full, bound(pr).as_deref())?),
            };
            if !cards.contains(&rel) {
                cards.push(rel);
            }
        }
    }
    let mut outcome = Outcome::default();
    outcome.line(text.clone());
    for card in &cards {
        outcome.line(format!("Review card: {card}"));
    }
    outcome.field("brief", text);
    outcome.field("review_cards", cards);
    outcome.field("kickoff", relative(root, &kickoff));
    outcome.field("scope", scope.is_some().then_some(rel));
    Ok(outcome)
}

// The codex merge gate's review half: (a) an Astra receipt and (b) a resolved review at the head.

fn receipts(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            receipts(&path, out);
        } else if path.file_name().is_some_and(|name| name == RECEIPT) {
            out.push(path);
        }
    }
}

/// Why a receipt does not show a review that happened, as `astra-review.sh collect` judges it
/// before printing REVIEW_BLOCKED: the turn completed in a fresh, unforked one-turn thread.
fn unfinished(receipt: &Value) -> Option<&'static str> {
    let null = |pointer: &str| receipt.pointer(pointer) == Some(&Value::Null);
    if receipt.pointer("/turn/status").and_then(Value::as_str) != Some("completed") {
        Some("turn not completed")
    } else if !null("/thread_fresh/forkedFromId") || !null("/thread_fresh/parentThreadId") {
        Some("thread forked or has a parent")
    } else if receipt
        .pointer("/thread_fresh/turns_in_thread")
        .and_then(Value::as_u64)
        != Some(1)
    {
        Some("thread holds other than one turn")
    } else {
        None
    }
}

/// The SHA-256 of a recorded review's report copy, lower-case hex, as `sha256sum` prints it.
fn report_sha256(root: &Path, review: &Recorded) -> Option<String> {
    #[cfg(test)]
    tests::HASHES.with(|hashes| hashes.set(hashes.get() + 1));
    let mut report = fs::File::open(root.join(review.report.as_str())).ok()?;
    let mut hasher = Sha256::new();
    io::copy(&mut report, &mut hasher).ok()?;
    Some(
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// The step's evidence holds a receipt for a review of `head` that happened, whatever its model.
fn finished_receipt_at(root: &Path, target: &Target, head: &str) -> bool {
    let mut found = Vec::new();
    receipts(&evidence_dir(root, target), &mut found);
    found.iter().any(|path| {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|receipt| {
                receipt
                    .pointer("/head")
                    .and_then(Value::as_str)
                    .is_some_and(|at| same_commit(at, head))
                    && unfinished(&receipt).is_none()
            })
    })
}

/// Why the step does not hold an Astra review of `head` of `pr`: a receipt for a review that
/// happened at that head with effective gpt-6-astra/xhigh, and that review recorded with
/// `--reviewer astra` (whose verdict (b) then holds to ACCEPT or resolved). Every such receipt at
/// the head binds, each unbound one a gap; empty when all are recorded.
fn astra_gap(
    root: &Path,
    target: &Target,
    verdicts: &Verdicts,
    pr: Option<&str>,
    head: &str,
    part: Option<&str>,
) -> Vec<String> {
    let scope = part;
    let part = part
        .map(|part| format!(" --part={}", crate::commands::shell_word(part)))
        .unwrap_or_default();
    let mut found = Vec::new();
    receipts(&evidence_dir(root, target), &mut found);
    let repo = pr.and_then(GithubRepo::of_pr).map(|repo| repo.to_string());
    let number = pr.and_then(|url| url.rsplit('/').next()?.parse::<u64>().ok());
    let step = full_name(target);
    let mut astra: Option<Vec<(&Recorded, Option<String>)>> = None;
    let mut seen = Vec::new();
    let mut finished = 0;
    let mut unbound = Vec::new();
    for path in &found {
        let rel = relative(root, path);
        let Ok(text) = fs::read_to_string(path) else {
            seen.push(format!("{rel} (unreadable)"));
            continue;
        };
        let Ok(receipt) = serde_json::from_str::<Value>(&text) else {
            seen.push(format!("{rel} (not JSON)"));
            continue;
        };
        let text_at = |pointer: &str| receipt.pointer(pointer).and_then(Value::as_str);
        let model = text_at("/effective/model");
        let effort = text_at("/effective/effort");
        let at = text_at("/head");
        let same_repo = repo
            .as_deref()
            .is_none_or(|repo| text_at("/repo").is_none_or(|found| found == repo));
        let same_pr = number.is_none_or(|number| {
            receipt
                .get("pr")
                .is_none_or(|found| found.as_u64() == Some(number))
        });
        let matches = model == Some(ASTRA_MODEL)
            && effort == Some(ASTRA_EFFORT)
            && at.is_some_and(|at| same_commit(at, head))
            && same_repo
            && same_pr;
        match (matches, unfinished(&receipt)) {
            (true, None) => {
                finished += 1;
                let Some(want) = text_at("/report_sha256").map(str::to_lowercase) else {
                    unbound.push(format!(
                        "{rel} names no report_sha256, so no recorded report is bound to it"
                    ));
                    continue;
                };
                let astra = astra.get_or_insert_with(|| {
                    verdicts
                        .reviews
                        .iter()
                        // Bound to this PR and part, as every review the gate reads.
                        .filter(|review| {
                            review.step == step
                                && review.at_head(head)
                                && review.reviewer.as_deref() == Some(ASTRA_REVIEWER)
                                && review.part.as_deref() == scope
                                && review
                                    .pr
                                    .as_deref()
                                    .is_none_or(|recorded| pr.is_none_or(|pr| recorded == pr))
                        })
                        .map(|review| (review, report_sha256(root, review)))
                        .collect()
                });
                if astra
                    .iter()
                    .any(|(_, sha256)| sha256.as_deref() == Some(want.as_str()))
                {
                    continue;
                }
                let report = relative(root, &path.with_file_name("report.md"));
                unbound.push(if astra.is_empty() {
                    format!(
                        "{rel} records the Astra review at {head}, but it is not recorded; `cm review record {step} {report} --reviewer {ASTRA_REVIEWER}{part}`"
                    )
                } else {
                    format!(
                        "{rel} receipts a report with sha256 {want}, but no Astra review recorded at {head} ({}) is that report; `cm review record {step} {report} --reviewer {ASTRA_REVIEWER}{part}`",
                        astra
                            .iter()
                            .map(|(review, _)| review.id())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                });
            }
            (true, Some(why)) => seen.push(format!("{rel} (the review did not happen: {why})")),
            (false, _) => seen.push(format!(
                "{rel} (effective {}/{}, head {})",
                model.unwrap_or("—"),
                effort.unwrap_or("—"),
                at.unwrap_or("—")
            )),
        }
    }
    if finished > 0 {
        return unbound;
    }
    vec![if seen.is_empty() {
        format!(
            "no Astra receipt.json under {}",
            relative(root, &evidence_dir(root, target))
        )
    } else {
        format!(
            "no Astra receipt at {head} with effective {ASTRA_MODEL}/{ASTRA_EFFORT}; found {}",
            seen.join(", ")
        )
    }]
}

/// Why the recorded reviews do not clear `head`; `None` when at least one review was recorded
/// there and each is ACCEPT or has every blocking finding resolved.
/// The model family a `--reviewer` name belongs to: Codex models (`astra`, `sol`, `terra`,
/// `gpt-*`) or Claude models (`claude`, `opus`, `fresh-opus`, `fable`, `sonnet`, `haiku`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Gpt,
    Claude,
}

impl Family {
    pub fn reviewer(name: Option<&str>) -> Option<Family> {
        let name = name?.to_ascii_lowercase();
        if ["astra", "sol", "terra"].contains(&name.as_str()) || name.starts_with("gpt") {
            Some(Family::Gpt)
        } else if ["claude", "opus", "fresh-opus", "fable", "sonnet", "haiku"]
            .contains(&name.as_str())
        {
            Some(Family::Claude)
        } else {
            None
        }
    }
}

/// A lane a model builds in: its PRs need both families' verdicts, Astra's and a Claude
/// reviewer's, whichever family wrote them.
pub fn model_lane(lane: Option<crate::state::Lane>) -> bool {
    use crate::state::Lane;
    matches!(
        lane,
        Some(Lane::Codex | Lane::ClaudeCloud | Lane::Fable | Lane::Coordinator)
    )
}

/// The reviews recorded for this PR of this step or part at `head`: a review binds to the part
/// it was recorded for and, when it names one, its PR, so two parts never share a verdict.
fn reviews_at<'a>(
    verdicts: &'a Verdicts,
    step: &str,
    head: &str,
    pr: Option<&str>,
    part: Option<&str>,
) -> Vec<&'a Recorded> {
    verdicts
        .reviews
        .iter()
        .filter(|review| {
            review.step == step
                && review.at_head(head)
                && review.part.as_deref() == part
                && review
                    .pr
                    .as_deref()
                    .is_none_or(|recorded| pr.is_none_or(|pr| recorded == pr))
        })
        .collect()
}

/// The verdicts a model lane's head needs (owner, 2026-11-25): an explicit ACCEPT from Astra
/// and one from a Claude reviewer. A FIX REQUIRED whose findings were resolved is no ACCEPT.
fn missing_accepts(at_head: &[&Recorded]) -> Vec<&'static str> {
    let accepted = |family: &dyn Fn(&Recorded) -> bool| {
        at_head.iter().any(|review| {
            review.verdict == Verdict::Accept
                && review.stated == Some(Verdict::Accept)
                && family(review)
        })
    };
    let mut missing = Vec::new();
    if !accepted(&|review| review.reviewer.as_deref() == Some(ASTRA_REVIEWER)) {
        missing.push(ASTRA_REVIEWER);
    }
    if !accepted(&|review| Family::reviewer(review.reviewer.as_deref()) == Some(Family::Claude)) {
        missing.push("claude");
    }
    missing
}

/// The verdicts a head still needs: on a model lane, Astra's and a Claude reviewer's ACCEPT; on
/// any other lane, any one review.
pub fn missing_reviews(
    verdicts: &Verdicts,
    step: &str,
    head: &str,
    pr: Option<&str>,
    part: Option<&str>,
    model: bool,
) -> Vec<&'static str> {
    let at_head = reviews_at(verdicts, step, head, pr, part);
    if model {
        missing_accepts(&at_head)
    } else if at_head.is_empty() {
        vec!["any"]
    } else {
        Vec::new()
    }
}

fn review_gap(
    verdicts: &Verdicts,
    step: &str,
    head: &str,
    pr: Option<&str>,
    part: Option<&str>,
    model: bool,
) -> Option<String> {
    let at_head = reviews_at(verdicts, step, head, pr, part);
    let part = part
        .map(|part| format!(" --part={}", crate::commands::shell_word(part)))
        .unwrap_or_default();
    if at_head.is_empty() {
        return Some(format!(
            "no review of {head} is recorded; `cm review record {step} <report> --reviewer <astra|claude>{part}`"
        ));
    }
    let open: Vec<String> = at_head
        .iter()
        .flat_map(|review| {
            review
                .unresolved()
                .into_iter()
                .map(move |logged| review.key(logged))
        })
        .collect();
    if !open.is_empty() {
        return Some(format!(
            "the review at {head} is FIX REQUIRED and {} unresolved; `cm review resolve {step} <id> --by <commit|ruling-file>`",
            open.join(", ")
        ));
    }
    // On a model lane both families accept the head explicitly: Astra and a Claude reviewer,
    // each with a computed and a stated ACCEPT.
    let missing: Vec<&str> = if model {
        missing_accepts(&at_head)
    } else {
        Vec::new()
    };
    (!missing.is_empty()).then(|| {
        format!(
            "no {} ACCEPT of {head} is recorded; a model lane's head needs an ACCEPT from Astra and from a Claude reviewer, and a resolved FIX REQUIRED is not one; `cm review record {step} <report> --reviewer <{}>{part}`",
            missing.join(" or "),
            missing.join("|")
        )
    })
}

/// Where the gate may walk a PR's history: a checkout holding its commits, and the base branch's
/// tip (GitHub's, else `origin/HEAD` in the checkout).
pub struct Lineage<'a> {
    pub repo: &'a Path,
    pub base: Option<&'a str>,
}

const MAX_UPDATES: usize = 100;

fn git_out(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub(crate) fn is_ancestor(repo: &Path, ancestor: &str, of: &str) -> Option<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", ancestor, of])
        .output()
        .ok()?;
    match output.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Why a commit on the walk back from the head is not a clean update from the base branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanUpdateError {
    /// git could not read the commit, or its remerge diff, in the checkout.
    Unreadable {
        commit: String,
        repo: PathBuf,
    },
    NotMerge {
        commit: String,
    },
    /// The merge's second parent is not on the base branch.
    OffBase {
        commit: String,
        parent: String,
        base: String,
    },
    /// The merge's `git show --remerge-diff` is not empty: it resolved conflicts.
    Conflicts {
        commit: String,
    },
    /// The walk passed this many clean updates without reaching a reviewed commit.
    TooLong {
        limit: usize,
    },
    /// The base tip already contains the head (the PR merged into it, or it is the base), so
    /// "on the base branch" says nothing about the head's own commits; the walk does not run.
    BaseContainsHead {
        head: String,
        base: String,
    },
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

impl fmt::Display for CleanUpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CleanUpdateError::Unreadable { commit, repo } => {
                write!(f, "cannot read {} in {}", short(commit), repo.display())
            }
            CleanUpdateError::NotMerge { commit } => {
                write!(f, "{} is not a merge from the base branch", short(commit))
            }
            CleanUpdateError::OffBase {
                commit,
                parent,
                base,
            } => write!(
                f,
                "{} merges {} which is not on the base branch {base}",
                short(commit),
                short(parent)
            ),
            CleanUpdateError::Conflicts { commit } => write!(
                f,
                "{} resolved merge conflicts; it needs its own review",
                short(commit)
            ),
            CleanUpdateError::TooLong { limit } => write!(f, "more than {limit} updates"),
            CleanUpdateError::BaseContainsHead { head, base } => write!(
                f,
                "the base {base} already contains {}, so no merge can be told apart from the PR's own commits",
                short(head)
            ),
        }
    }
}

/// `commit`'s first parent when it is a clean update from the base branch: a merge whose second
/// parent is on `base` and whose `git show --remerge-diff` is empty (no conflict resolved).
pub fn clean_update(repo: &Path, commit: &str, base: &str) -> Result<String, CleanUpdateError> {
    let unreadable = || CleanUpdateError::Unreadable {
        commit: commit.to_owned(),
        repo: repo.to_path_buf(),
    };
    let line =
        git_out(repo, &["rev-list", "--parents", "-n", "1", commit]).ok_or_else(unreadable)?;
    let parents: Vec<&str> = line.split_whitespace().skip(1).collect();
    let [first, second] = parents[..] else {
        return Err(CleanUpdateError::NotMerge {
            commit: commit.to_owned(),
        });
    };
    if !is_ancestor(repo, second, base).unwrap_or(false) {
        return Err(CleanUpdateError::OffBase {
            commit: commit.to_owned(),
            parent: second.to_owned(),
            base: base.to_owned(),
        });
    }
    match git_out(repo, &["show", "--remerge-diff", "--format=", commit]) {
        Some(diff) if diff.is_empty() => Ok(first.to_owned()),
        Some(_) => Err(CleanUpdateError::Conflicts {
            commit: commit.to_owned(),
        }),
        None => Err(unreadable()),
    }
}

/// The gate's (a) and (b) for a codex step about to merge at `head`.
pub struct Cleared {
    /// Each unmet condition; empty when the gate's review half holds.
    pub gaps: Vec<String>,
    /// The reviewed head the gate took, when it is an earlier commit than `head` and every
    /// commit since is a clean update from the base branch.
    pub reviewed: Option<String>,
    /// Why the walk back from the head stopped short of a reviewed commit, when it did.
    pub stop: Option<CleanUpdateError>,
}

/// The gate's (a) and (b) at `head`, or, with `lineage`, at the nearest earlier head on its
/// first-parent chain where both hold and every first-parent commit after it is a clean update
/// from the base branch: a clean update needs no review beyond green CI on the new head.
pub fn merge_gaps(
    root: &Path,
    target: &Target,
    part: Option<&str>,
    pr: Option<&str>,
    head: &str,
    lineage: Option<&Lineage>,
) -> Result<Cleared> {
    let verdicts = load(root)?;
    let model = model_lane(
        store::load_unit(&root.join(&target.unit))
            .ok()
            .and_then(|unit| unit.steps.get(target.step.as_deref()?)?.lane),
    );
    // (a)'s Astra receipt binds model lanes only; any other lane needs any one cleared review.
    let gaps_at = |at: &str| -> Vec<String> {
        let astra = if model {
            astra_gap(root, target, &verdicts, pr, at, part)
        } else {
            Vec::new()
        };
        astra
            .into_iter()
            .chain(review_gap(
                &verdicts,
                &full_name(target),
                at,
                pr,
                part,
                model,
            ))
            .collect()
    };
    let gaps = gaps_at(head);
    // The clean-update rule only skips a review nobody did: a review recorded at a commit, or a
    // finished receipt for it, binds there and is never outweighed by an earlier ACCEPT.
    let reviewed_at = |at: &str| {
        let step = full_name(target);
        verdicts
            .reviews
            .iter()
            .any(|review| review.step == step && review.at_head(at))
            || finished_receipt_at(root, target, at)
    };
    let Some(lineage) = lineage.filter(|_| !gaps.is_empty() && !reviewed_at(head)) else {
        return Ok(Cleared {
            gaps,
            reviewed: None,
            stop: None,
        });
    };
    let repo = lineage.repo;
    let base = lineage.base.unwrap_or("origin/HEAD");
    let Some(mut at) = git_out(
        repo,
        &["rev-parse", "--verify", &format!("{head}^{{commit}}")],
    ) else {
        return Ok(Cleared {
            gaps,
            reviewed: None,
            stop: None,
        });
    };
    let mut gaps = gaps;
    let mut why = CleanUpdateError::TooLong { limit: MAX_UPDATES };
    if is_ancestor(repo, &at, base).unwrap_or(false) {
        why = CleanUpdateError::BaseContainsHead {
            head: at.clone(),
            base: base.to_owned(),
        };
    } else {
        for _ in 0..MAX_UPDATES {
            match clean_update(repo, &at, base) {
                Ok(parent) => at = parent,
                Err(reason) => {
                    why = reason;
                    break;
                }
            }
            if reviewed_at(&at) {
                let earlier = gaps_at(&at);
                if earlier.is_empty() {
                    return Ok(Cleared {
                        gaps: Vec::new(),
                        reviewed: Some(at),
                        stop: None,
                    });
                }
                gaps.push(format!(
                    "the nearest reviewed commit before {head}, {at}, joined to it by clean updates, does not clear: {}",
                    earlier.join("; ")
                ));
                return Ok(Cleared {
                    gaps,
                    reviewed: None,
                    stop: None,
                });
            }
        }
    }
    let step = full_name(target);
    let earlier = verdicts
        .reviews
        .iter()
        .any(|review| review.step == step && !review.at_head(head));
    if earlier {
        gaps.push(format!(
            "no reviewed head before {head} is joined to it by clean updates from the base branch: {why}"
        ));
    }
    Ok(Cleared {
        gaps,
        reviewed: None,
        stop: Some(why),
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        pub(super) static HASHES: Cell<usize> = const { Cell::new(0) };
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn report(block: &str, tail: &str) -> String {
        format!("# Review\n\nFindings follow.\n\n```{BLOCK}\n{block}```\n{tail}")
    }

    #[test]
    fn step_references_survive_prose_formatting_without_matching_longer_identifiers() {
        let step = "01-review/unit/build";
        for (form, expected) in [
            ("{step}", true),
            ("Another review for {step}.", true),
            ("{step},", true),
            ("({step});", true),
            ("\"{step}\"!", true),
            ("[{step}](https://example.com)", true),
            ("*{step}*", true),
            ("**{step}**.", true),
            ("_{step}_", true),
            ("__{step}__.", true),
            ("___{step}.___", true),
            ("`{step}`", true),
            ("``{step}``.", true),
            ("**`/{step}/`**.", true),
            ("/{step}", true),
            ("{step}/", true),
            ("//{step}//.", true),
            ("_/{step}/_.", true),
            ("_{step}/._", true),
            ("{step}-other", false),
            ("_{step}-other_", false),
            ("{step}_other", false),
            ("{step}.other.", false),
            ("{step}other", false),
            ("{step}_", false),
            ("prefix-{step}", false),
            ("prefix/{step}", false),
            ("{step}/child", false),
            ("01-review/other/build", false),
            ("build", false),
            ("No step reference.", false),
        ] {
            let text = form.replace("{step}", step);
            assert_eq!(names_step(&text, step), expected, "{text}");
        }
        for step in [
            "01-review/unit/build.",
            "01-review/unit_name/build_test",
            "01-review/unit.v2/_build_.",
        ] {
            for form in [
                "{step}",
                "Another review for {step}.",
                "Another review for {step}...",
                "__`/{step}/`__.",
                "_{step}_",
                "__{step}.__.",
            ] {
                let text = form.replace("{step}", step);
                assert!(names_step(&text, step), "{text}");
            }
        }
    }

    #[test]
    fn only_an_introduced_or_exposed_contract_finding_blocks() {
        let text = report(
            &format!(
                "head: {SHA}\nF1 | contract | inherited | src/a.rs:3 | old bug\nF2 | guideline | introduced | src/b.rs:4-9 | naming | with a pipe\nF3 | taste | exposed | - | style\n"
            ),
            "\nACCEPT\n",
        );
        let block = parse_report(&text).unwrap();
        assert_eq!(block.verdict(), Verdict::Accept);
        assert_eq!(block.stated, Some(Verdict::Accept));
        assert_eq!(block.findings[1].summary, "naming | with a pipe");
        let exposed = report(
            &format!("head: {SHA}\nF1 | contract | exposed | src/a.rs:3 | now reachable\n"),
            "\n**FIX REQUIRED**\n",
        );
        let block = parse_report(&exposed).unwrap();
        assert_eq!(block.verdict(), Verdict::FixRequired);
        assert_eq!(block.stated, Some(Verdict::FixRequired));
        assert_eq!(
            parse_report(&report(&format!("head: {SHA}\n"), ""))
                .unwrap()
                .verdict(),
            Verdict::Accept
        );
    }

    #[test]
    fn a_malformed_block_lists_every_problem() {
        let errors = |text: &str| parse_report(text).unwrap_err();
        assert_eq!(
            errors("# Review\n\nACCEPT\n"),
            [BlockError::Missing { line: 3 }]
        );
        assert_eq!(
            errors(&report(
                "F1 | contract | new | src/a.rs | x\nF1 | flaw | introduced | src/a.rs:1 |\nhead: nope\nhead: abcdef1\n",
                "",
            )),
            [
                BlockError::Origin {
                    line: 6,
                    origin: "new".into()
                },
                BlockError::Location {
                    line: 6,
                    at: "src/a.rs".into()
                },
                BlockError::Type {
                    line: 7,
                    kind: "flaw".into()
                },
                BlockError::EmptySummary { line: 7 },
                BlockError::Sha {
                    line: 8,
                    sha: "nope".into()
                },
                BlockError::SecondHead { line: 9 },
            ]
        );
        assert_eq!(
            errors(&report(
                &format!(
                    "head: {SHA}\nF1 | taste | introduced | - | x\nF1 | taste | introduced | - | y\nF 2 | taste | introduced | - | z\n"
                ),
                "",
            )),
            [
                BlockError::DuplicateId {
                    line: 8,
                    id: "F1".into()
                },
                BlockError::Id {
                    line: 9,
                    id: "F 2".into()
                },
            ]
        );
        assert_eq!(
            errors(&report("F1 | taste | introduced | - | x\n", "")),
            [BlockError::NoHead { line: 5 }]
        );
        assert_eq!(
            errors(&report(
                &format!("head: {SHA}\n"),
                "\nMore prose.\nACCEPT\n"
            )),
            [BlockError::TextAfter { line: 9 }]
        );
        assert_eq!(
            errors(&format!(
                "{}\n```sh\nls\n```\n",
                report(&format!("head: {SHA}\n"), "")
            )),
            [
                BlockError::FenceAfter { line: 9 },
                BlockError::TextAfter { line: 9 }
            ]
        );
        assert_eq!(
            errors(&format!("```{BLOCK}\nhead: {SHA}\n")),
            [BlockError::Unclosed { line: 1 }]
        );
        let two = format!(
            "{}{}",
            report(&format!("head: {SHA}\n"), ""),
            report(&format!("head: {SHA}\n"), "")
        );
        assert_eq!(errors(&two), [BlockError::Several { line: 12, count: 2 }]);
        assert_eq!(
            errors(&report(
                &format!("head: {SHA}\nF1 contract introduced\n"),
                ""
            )),
            [BlockError::Shape {
                line: 7,
                text: "F1 contract introduced".into()
            }]
        );
    }

    #[test]
    fn other_fenced_blocks_may_come_before_it() {
        let text = format!(
            "Run:\n\n```console\n$ cargo test\n```\n\n````{BLOCK}\nhead: {}\n````\n",
            &SHA[..8]
        );
        let block = parse_report(&text).unwrap();
        assert_eq!(block.head, &SHA[..8]);
        assert_eq!(block.stated, None);
    }

    #[test]
    fn astra_gap_hashes_each_eligible_report_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = Target {
            unit: "01-a/u".to_owned(),
            step: Some("S1".to_owned()),
        };
        let evidence = evidence_dir(root, &target);
        let mut reviews = Vec::new();
        for (number, name) in [(1, "a"), (2, "b")] {
            let copy = evidence.join("reviews").join(format!("R{number}-astra.md"));
            fs::create_dir_all(copy.parent().unwrap()).unwrap();
            fs::write(&copy, format!("report {name}\n")).unwrap();
            let sha256: String = Sha256::digest(format!("report {name}\n"))
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let receipt = evidence.join(name).join(RECEIPT);
            fs::create_dir_all(receipt.parent().unwrap()).unwrap();
            fs::write(
                &receipt,
                json!({
                    "head": SHA,
                    "effective": {"model": ASTRA_MODEL, "effort": ASTRA_EFFORT},
                    "turn": {"status": "completed"},
                    "thread_fresh": {"forkedFromId": null, "parentThreadId": null, "turns_in_thread": 1},
                    "report_sha256": sha256,
                })
                .to_string(),
            )
            .unwrap();
            reviews.push(Recorded {
                number,
                at: "2026-10-25T00:00:00Z".to_owned(),
                step: full_name(&target),
                reviewer: Some(ASTRA_REVIEWER.to_owned()),
                pr: None,
                part: None,
                head: SHA.to_owned(),
                verdict: Verdict::Accept,
                stated: None,
                report: CampaignFile::resolve(root, &copy).unwrap(),
                findings: Vec::new(),
            });
        }
        let verdicts = Verdicts {
            reviews,
            ..Verdicts::default()
        };
        HASHES.with(|hashes| hashes.set(0));
        assert!(astra_gap(root, &target, &verdicts, None, SHA, None).is_empty());
        assert_eq!(HASHES.with(Cell::get), 2);
    }
}
