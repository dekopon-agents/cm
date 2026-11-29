use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::commands::is_pr_url;
use crate::forge::GithubRepo;
use crate::ledger::evidence_dir;
use crate::outcome::{Next, Violation};
use crate::state::same_commit;
use crate::store::{parse_target, relative, write_atomic};
use crate::verdict::{self, FindingType, is_id, is_location, is_sha};

const TITLE: &str = "# Review card\n\n";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Pr {
    repo: String,
    number: u64,
}

impl Pr {
    pub(crate) fn of(url: Option<&str>) -> Result<Option<Self>> {
        url.map(Self::parse).transpose()
    }

    fn parse(url: &str) -> Result<Self> {
        let number = url
            .rsplit('/')
            .next()
            .and_then(|number| number.parse::<u64>().ok())
            .filter(|number| *number != 0);
        let (Some(repo), Some(number)) =
            (GithubRepo::of_pr(url).filter(|_| is_pr_url(url)), number)
        else {
            bail!("cannot name the card for PR {url:?}");
        };
        Ok(Self {
            repo: repo.to_string().to_ascii_lowercase(),
            number,
        })
    }
}

impl fmt::Display for Pr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "https://github.com/{}/pull/{}", self.repo, self.number)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Index {
    pub(crate) step: String,
    pr: Option<String>,
    card: String,
    rounds: usize,
    head: String,
    sha256: String,
}

impl Index {
    pub(crate) fn path(&self) -> &str {
        &self.card
    }

    pub(crate) fn pr(&self) -> Result<Option<Pr>> {
        Pr::of(self.pr.as_deref())
    }
}

pub(crate) fn path(root: &Path, step: &str, pr: Option<&Pr>) -> Result<PathBuf> {
    let target = parse_target(step, true).map_err(anyhow::Error::msg)?;
    let name = match pr {
        Some(pr) => format!("card-{}-{}.md", pr.repo.replace('/', "~"), pr.number),
        None => "card.md".into(),
    };
    Ok(evidence_dir(root, &target).join("reviews").join(name))
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    Open,
    Followup,
    Fixed(String),
    Disputed(String),
}

impl Status {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "open" => Some(Self::Open),
            "follow-up" => Some(Self::Followup),
            _ => {
                if let Some(sha) = text.strip_prefix("fixed at ").filter(|sha| is_sha(sha)) {
                    Some(Self::Fixed(sha.to_owned()))
                } else {
                    text.strip_prefix("disputed: ")
                        .filter(|reason| clean_text(reason))
                        .map(|reason| Self::Disputed(reason.to_owned()))
                }
            }
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open => f.write_str("open"),
            Self::Followup => f.write_str("follow-up"),
            Self::Fixed(sha) => write!(f, "fixed at {sha}"),
            Self::Disputed(reason) => write!(f, "disputed: {reason}"),
        }
    }
}

fn clean_text(text: &str) -> bool {
    !text.is_empty() && text == text.trim() && !text.contains(|c: char| c.is_control() && c != '\t')
}

fn id_round(id: &str) -> Option<u32> {
    let (round, id) = id.strip_prefix('R')?.split_once('.')?;
    let number: u32 = round.parse().ok()?;
    (number > 0 && round == number.to_string() && is_id(id)).then_some(number)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Answer {
    pub(crate) at: String,
    pub(crate) status: Status,
}

impl Answer {
    pub(crate) fn parse(line: &str) -> Result<(String, Self)> {
        let mut fields = line.splitn(3, '|').map(str::trim);
        let id = fields.next().filter(|id| id_round(id).is_some());
        let at = fields.next().filter(|at| *at != "-" && is_location(at));
        let status = fields
            .next()
            .and_then(Status::parse)
            .filter(|status| *status != Status::Followup);
        match (id, at, status) {
            (Some(id), Some(at), Some(status)) => Ok((
                id.to_owned(),
                Self {
                    at: at.to_owned(),
                    status,
                },
            )),
            _ => bail!(
                "expected `answer: R<n>.<id> | <file:line> | <open|fixed at SHA|disputed: reason>`"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) id: String,
    pub(crate) kind: FindingType,
    pub(crate) at: String,
    pub(crate) status: Status,
    pub(crate) summary: String,
}

impl Entry {
    fn render(&self, text: &mut String) {
        use fmt::Write;
        writeln!(
            text,
            "- {} | {} | {} | {}",
            self.id,
            self.kind.name(),
            self.at,
            self.status
        )
        .unwrap();
        writeln!(text, "  Summary: {}", self.summary).unwrap();
    }

    fn parse(line: &str, summary: &str) -> Result<Self> {
        let fields: Vec<_> = line
            .strip_prefix("- ")
            .context("expected a finding")?
            .splitn(4, " | ")
            .collect();
        let [id, kind, at, status] = fields[..] else {
            bail!("expected id, class, location and status");
        };
        ensure!(id_round(id).is_some(), "invalid finding id {id:?}");
        let kind = FindingType::parse(kind).context("invalid finding class")?;
        ensure!(is_location(at) && clean_text(at), "invalid location {at:?}");
        let status = Status::parse(status).context("invalid finding status")?;
        let summary = summary
            .strip_prefix("  Summary: ")
            .filter(|text| clean_text(text))
            .context("expected a finding summary")?;
        Ok(Self {
            id: id.into(),
            kind,
            at: at.into(),
            status,
            summary: summary.into(),
        })
    }
}

#[derive(Debug)]
pub(crate) struct Round {
    pub(crate) number: u32,
    pub(crate) head: String,
    pub(crate) counted: bool,
    pub(crate) partless: Option<String>,
    pub(crate) findings: Vec<Entry>,
}

impl Round {
    fn render(&self, text: &mut String) {
        use fmt::Write;
        writeln!(text, "## R{} @{}", self.number, self.head).unwrap();
        writeln!(
            text,
            "Capped round: {}",
            if self.counted { "yes" } else { "no" }
        )
        .unwrap();
        writeln!(
            text,
            "Step report SHA-256: {}",
            self.partless.as_deref().unwrap_or("-")
        )
        .unwrap();
        for entry in &self.findings {
            entry.render(text);
        }
        text.push('\n');
    }

    fn parse(block: &str) -> Result<Self> {
        let mut lines = block.split('\n');
        let heading = lines
            .next()
            .and_then(|line| line.strip_prefix("## R"))
            .context("expected a round heading")?;
        let (number, head) = heading
            .split_once(" @")
            .context("expected a round number and head")?;
        let n: u32 = number.parse().context("invalid round number")?;
        ensure!(
            n > 0 && number == n.to_string() && is_sha(head),
            "invalid round number or head"
        );
        let counted = match lines.next() {
            Some("Capped round: yes") => true,
            Some("Capped round: no") => false,
            _ => bail!("expected `Capped round: yes` or `Capped round: no`"),
        };
        let partless = match lines
            .next()
            .and_then(|line| line.strip_prefix("Step report SHA-256: "))
        {
            Some("-") => None,
            Some(sha)
                if counted
                    && (sha == "unavailable"
                        || (sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()))) =>
            {
                Some(sha.into())
            }
            _ => bail!("invalid step report SHA-256"),
        };
        let mut findings = Vec::new();
        let mut ids = HashSet::new();
        while let Some(line) = lines.next() {
            let entry = Entry::parse(line, lines.next().context("missing finding summary")?)?;
            ensure!(
                id_round(&entry.id).is_some_and(|origin| origin <= n),
                "finding {} precedes its first round",
                entry.id
            );
            ensure!(
                ids.insert(entry.id.clone()),
                "duplicate finding {}",
                entry.id
            );
            findings.push(entry);
        }
        Ok(Self {
            number: n,
            head: head.to_owned(),
            counted,
            partless,
            findings,
        })
    }
}

pub(crate) struct Obligations {
    pub(crate) owed: BTreeSet<String>,
    pub(crate) answerable: BTreeMap<String, Entry>,
    pub(crate) open: BTreeMap<String, Entry>,
}

struct Standing {
    origin: usize,
    rank: usize,
    entry: Entry,
}

struct Standings<'a> {
    heads: Vec<&'a str>,
    by_id: BTreeMap<String, Standing>,
}

impl<'a> Standings<'a> {
    fn of(rounds: &'a [Round]) -> Self {
        let mut standings = Self {
            heads: Vec::new(),
            by_id: BTreeMap::new(),
        };
        for round in rounds {
            let rank = standings.rank(&round.head);
            if rank == standings.heads.len() {
                standings.heads.push(&round.head);
            }
            for entry in &round.findings {
                let standing =
                    standings
                        .by_id
                        .entry(entry.id.clone())
                        .or_insert_with(|| Standing {
                            origin: rank,
                            rank,
                            entry: entry.clone(),
                        });
                let open_wins =
                    standing.entry.status == Status::Open && entry.status != Status::Open;
                if rank > standing.rank || (rank == standing.rank && !open_wins) {
                    standing.rank = rank;
                    standing.entry = entry.clone();
                }
            }
        }
        standings
    }

    fn rank(&self, head: &str) -> usize {
        self.heads
            .iter()
            .position(|seen| same_commit(seen, head))
            .unwrap_or(self.heads.len())
    }

    fn open(&self) -> BTreeMap<String, Entry> {
        self.by_id
            .iter()
            .filter(|(_, standing)| standing.entry.status == Status::Open)
            .map(|(id, standing)| (id.clone(), standing.entry.clone()))
            .collect()
    }
}

pub(crate) struct Card {
    pub(crate) path: PathBuf,
    original_len: Option<usize>,
    text: String,
    pub(crate) rounds: Vec<Round>,
    ends: Vec<usize>,
}

impl Card {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            original_len: None,
            text: TITLE.to_owned(),
            rounds: Vec::new(),
            ends: Vec::new(),
        }
    }

    pub(crate) fn read(path: PathBuf) -> Result<Self> {
        ensure!(
            fs::symlink_metadata(&path)?.is_file(),
            "expected a regular file"
        );
        let text = fs::read_to_string(&path)?;
        let body = text
            .strip_prefix(TITLE)
            .context("expected the review card heading")?;
        ensure!(!body.is_empty(), "the card has no rounds");
        let mut card = Self::new(path);
        let mut offset = TITLE.len();
        for block in body.split_inclusive("\n\n") {
            let round = Round::parse(
                block
                    .strip_suffix("\n\n")
                    .context("incomplete round block")?,
            )
            .with_context(|| format!("round block {}", card.rounds.len() + 1))?;
            card.validate_round(&round)?;
            offset += block.len();
            card.ends.push(offset);
            card.rounds.push(round);
        }
        card.original_len = Some(text.len());
        card.text = text;
        Ok(card)
    }

    pub(crate) fn indexed(root: &Path, index: &Index) -> Result<(Option<Pr>, Self), Violation> {
        let bad_index = |error| {
            Violation::review_card(
                index.path(),
                &error,
                "restore the matching card index entry in .cm/verdicts.json",
            )
        };
        let pr = index.pr().map_err(bad_index)?;
        let unbound = path(root, &index.step, None).map_err(bad_index)?;
        let path = if pr.is_some() && relative(root, &unbound) == index.card {
            unbound
        } else {
            path(root, &index.step, pr.as_ref()).map_err(bad_index)?
        };
        if relative(root, &path) != index.card {
            return Err(bad_index(anyhow::anyhow!(
                "the index names an unexpected path"
            )));
        }
        let round = index
            .rounds
            .checked_sub(1)
            .ok_or_else(|| bad_index(anyhow::anyhow!("the index has no rounds")))?;
        let restore_card = |error| {
            Violation::review_card(
                index.path(),
                &error,
                "restore the recorded review card from campaign history",
            )
        };
        let card = Self::read(path).map_err(restore_card)?;
        let end = card
            .ends
            .get(round)
            .ok_or_else(|| restore_card(anyhow::anyhow!("the card is missing recorded rounds")))?;
        if digest(&card.text.as_bytes()[..*end]) != index.sha256 {
            return Err(restore_card(anyhow::anyhow!(
                "the card changes previously recorded bytes"
            )));
        }
        if card.rounds[round].head != index.head {
            return Err(bad_index(anyhow::anyhow!(
                "the index names a different head from the card"
            )));
        }
        card.verify_recorded(index)?;
        Ok((pr, card))
    }

    fn verify_recorded(&self, index: &Index) -> Result<(), Violation> {
        if self.rounds.len() != index.rounds {
            return Err(Violation::review_card(
                index.path(),
                &anyhow::anyhow!("the card has rounds outside its cm index"),
                "remove the unrecorded tail and submit the report through cm review record",
            ));
        }
        Ok(())
    }

    pub(crate) fn open(&self) -> BTreeMap<String, Entry> {
        Standings::of(&self.rounds).open()
    }

    pub(crate) fn obligations(&self, head: &str) -> Obligations {
        let first = self
            .rounds
            .iter()
            .position(|round| same_commit(&round.head, head))
            .unwrap_or(self.rounds.len());
        let mut answerable = Standings::of(&self.rounds[..first]).open();
        let mut owed: BTreeSet<_> = answerable.keys().cloned().collect();
        let now = Standings::of(&self.rounds);
        let rank = now.rank(head);
        let open = now.open();
        owed.extend(
            open.keys()
                .filter(|id| now.by_id[*id].origin < rank)
                .cloned(),
        );
        answerable.extend(open.clone());
        Obligations {
            owed,
            answerable,
            open,
        }
    }

    pub(crate) fn append(&mut self, round: Round) -> Result<()> {
        let mut block = String::new();
        round.render(&mut block);
        Round::parse(block.strip_suffix("\n\n").unwrap()).context("cannot render round")?;
        self.validate_round(&round)?;
        self.text.push_str(&block);
        self.ends.push(self.text.len());
        self.rounds.push(round);
        Ok(())
    }

    fn validate_round(&self, round: &Round) -> Result<()> {
        ensure!(
            self.rounds
                .last()
                .is_none_or(|previous| previous.number < round.number),
            "round R{} is out of order",
            round.number
        );
        let Obligations {
            answerable,
            mut open,
            ..
        } = self.obligations(&round.head);
        for finding in &round.findings {
            if id_round(&finding.id) != Some(round.number) {
                open.remove(&finding.id);
                let previous = answerable
                    .get(&finding.id)
                    .with_context(|| format!("finding {} was not open", finding.id))?;
                ensure!(
                    previous.kind == finding.kind && previous.summary == finding.summary,
                    "finding {} changes its class or summary",
                    finding.id
                );
            }
        }
        ensure!(open.is_empty(), "an earlier open finding is missing");
        Ok(())
    }

    pub(crate) fn index(&self, root: &Path, step: &str, pr: Option<&Pr>) -> Index {
        Index {
            step: step.to_owned(),
            pr: pr.map(Pr::to_string),
            card: relative(root, &self.path),
            rounds: self.rounds.len(),
            head: self.rounds.last().unwrap().head.clone(),
            sha256: digest(self.text.as_bytes()),
        }
    }

    pub(crate) fn changed(&self) -> bool {
        self.original_len != Some(self.text.len())
    }

    pub(crate) fn write(&self) -> Result<()> {
        write_atomic(&self.path, self.text.as_bytes())
    }

    pub(crate) fn restore(&self) -> Result<()> {
        match self.original_len {
            Some(len) => write_atomic(&self.path, &self.text.as_bytes()[..len]),
            None => fs::remove_file(&self.path).map_err(Into::into),
        }
    }
}

pub(crate) fn lint(root: &Path) -> Vec<Violation> {
    let verdicts = match verdict::load(root) {
        Ok(verdicts) => verdicts,
        Err(error) => {
            return vec![Violation::refuse(
                format!("{}/{}", crate::store::CM_DIR, verdict::VERDICTS),
                "review-card-unreadable",
                format!("cannot read the review card index: {error:#}"),
                Next::settled("restore the review card index before retrying"),
            )];
        }
    };
    verdicts
        .cards
        .iter()
        .filter_map(|index| Card::indexed(root, index).err())
        .collect()
}

pub(crate) fn ensure_missing(root: &Path, path: &Path) -> Result<(), Violation> {
    let (error, remedy) = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => (error.into(), "restore access to the review card path"),
        Ok(_) => (
            anyhow::anyhow!("the card exists without a cm index entry"),
            "restore the matching index entry in .cm/verdicts.json or move an unrecorded card aside",
        ),
    };
    Err(Violation::review_card(relative(root, path), &error, remedy))
}
