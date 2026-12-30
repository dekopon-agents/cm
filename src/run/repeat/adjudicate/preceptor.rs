//! One blind reader at a time. Its start spends the slot even if it leaves no answer.
use std::collections::BTreeSet;
use std::io::Read;

use super::*;
use crate::card_files::CardFiles;
use crate::origins::Origins;
use crate::run::{start_read, wait::Reader};
use crate::{forecast, git, setup, worktree};

pub(in crate::run::repeat) const STAGE: &str = "preceptor";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::repeat) struct Table {
    prompt: PathBuf,
    pub(in crate::run::repeat) harness: String,
    model: String,
    effort: String,
    lanes: Vec<Id>,
    per_day: usize,
}

impl Table {
    pub(in crate::run::repeat) fn duty<'a>(&self, config: &'a Config) -> Result<Duty<'a>, String> {
        let kit = (&*self.harness, &*self.model, &*self.effort);
        let mut problems = Vec::new();
        if self.lanes.is_empty() {
            problems.push("give at least one lane".to_owned());
        }
        for lane in &self.lanes {
            if config.table.row(lane.as_str()).is_none() {
                problems.push(format!("unknown lane {lane}"));
            }
        }
        if let Err(e) = fs::read_to_string(&self.prompt) {
            problems.push(format!("prompt {}: {e}", self.prompt.display()));
        }
        match Duty::reader(config, STAGE, STAGE, Ok(&self.prompt), kit) {
            Ok(duty) if problems.is_empty() => return Ok(duty),
            Ok(_) => {}
            Err(why) => problems.push(why),
        }
        Err(problems.join(", "))
    }

    fn eligible(&self, line: &types::CardLine) -> bool {
        line.state == types::StateWord::Planned
            && line.subject.is_none()
            && line.subject_lane.is_none()
            && self
                .lanes
                .iter()
                .any(|lane| same(lane.as_str(), &line.lane))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Task {
    pub(super) file: types::Pin,
    pub(super) generation: u64,
    pub(super) key: PathBuf,
    lanes: PathBuf,
    origins: Origins,
}

impl Pass<'_> {
    pub(in crate::run) async fn precept(
        &mut self,
        epoch: &Id,
        events: &types::Events,
    ) -> Result<(), Error> {
        let Ok(config) = self.config else {
            return Ok(());
        };
        let Some(table) = &config.runner.preceptor else {
            self.notices.status.preceptor = None;
            return Ok(());
        };
        let duty = table.duty(config).map_err(Error::Input)?;
        let Some(_pass) = super::super::named::hold_pass(&duty.logs, PASS_LOCK)? else {
            return Ok(());
        };
        let started = starts(&duty.logs)?;
        let mine = |s: &&Started| same(&s.record.epoch, epoch.as_str());
        let status = self.notices.status.preceptor.get_or_insert_default();
        let reader = |s: &Started| -> Result<Reader, Error> {
            let cost = setup::read(&duty.logs.join(format!("{}.cost", s.launch)))?;
            Ok(Reader {
                card: s.record.card.clone(),
                launch: s.launch.clone(),
                cost_usd: cost.and_then(|(_, cost)| cost),
            })
        };
        let mut history = started.iter().filter(mine);
        status.active = history
            .clone()
            .find(|s| s.running)
            .map(reader)
            .transpose()?;
        let completed = history.rfind(|s| !s.running).map(reader).transpose()?;
        if let Some(last) = &completed
            && status
                .last_completed
                .as_ref()
                .is_none_or(|s| s.launch != last.launch)
        {
            tracing::info!(
                card = last.card,
                cost_usd = ?last.cost_usd,
                "cm run: preceptor: ended {}",
                last.launch
            );
        }
        status.last_completed = completed;
        if started.iter().any(|s| s.running) || self.halted().await {
            return Ok(());
        }
        // A killed worker or exhausted retry window can leave an unacknowledged body.
        for s in started.iter().filter(mine) {
            let launch: Id = s.launch.parse().map_err(Error::Input)?;
            let pending = duty.sessions.join(format!("{launch}.pending"));
            if let Some((_, body)) = setup::read(&pending)? {
                deliver(epoch, &s.record.card, &body, &pending).await?;
                break;
            }
        }
        let now = tokens::now();
        let times: Vec<_> = started.iter().map(|s| s.record.at).collect();
        if times
            .iter()
            .filter(|at| now.saturating_sub(**at) < 24 * HOUR)
            .count()
            >= table.per_day
            || recent(&times, now).count() >= duty.ceiling
            || self.spend_held()
        {
            return Ok(());
        }
        let read = with(epoch, "read")?;
        let board = start_read(async || call!(read, get_board, epoch.as_str(), None)).await?;
        let mut excluded: BTreeSet<_> = started
            .iter()
            .filter(mine)
            .map(|s| s.record.card.to_ascii_lowercase())
            .collect();
        let mut opened = BTreeMap::new();
        for row in &events.entries {
            for card in &row.opened {
                opened.entry(card.to_ascii_lowercase()).or_insert(row.seq);
            }
            match &row.receipt {
                Some(types::Receipt::ClaimedCard(r)) => {
                    excluded.insert(r.card.to_ascii_lowercase());
                }
                Some(types::Receipt::Created(r)) => {
                    opened.insert(r.card.to_ascii_lowercase(), row.seq);
                }
                Some(types::Receipt::Superseded(r)) => {
                    opened.insert(r.card.to_ascii_lowercase(), row.seq);
                }
                _ => {}
            }
        }
        let mut cards: Vec<_> = board
            .cards
            .into_iter()
            .filter(|line| {
                table.eligible(line) && !excluded.contains(&line.card.to_ascii_lowercase())
            })
            .collect();
        if cards.is_empty() {
            return Ok(());
        }
        cards.sort_by_key(|line| {
            opened
                .get(&line.card.to_ascii_lowercase())
                .copied()
                .unwrap_or(u64::MAX)
        });
        let sealed: BTreeSet<_> = forecast::rows(epoch, |row| row.file.hash)
            .await?
            .into_iter()
            .collect();
        for line in cards {
            if self.halted().await {
                break;
            }
            let view = call!(read, get_card, epoch.as_str(), &line.card)?;
            let types::RoleView::WorkView(work) = view.detail.role else {
                continue;
            };
            let claimed = view.history.iter().any(|row| {
                matches!(&row.receipt, Some(types::Receipt::ClaimedCard(r)) if same(&r.card, &line.card))
            });
            if claimed || !table.eligible(&view.line) || sealed.contains(&work.file.hash) {
                continue;
            }
            let permission = match self.reader_permission(epoch, &duty, &times).await {
                Ok(grant) => grant,
                Err(why) => {
                    if let Some(why) = why {
                        tracing::info!("cm run: preceptor held ({why})");
                    }
                    break;
                }
            };
            let absolute = |path: &Path| std::path::absolute(path).map_err(|e| Error::io(path, e));
            let task = Task {
                file: work.file,
                generation: view.detail.generation,
                key: absolute(self.key)?,
                lanes: absolute(&config.lanes)?,
                origins: config.origins.clone(),
            };
            let record = Record::new(epoch, &line.card, None, tokens::now());
            let launch = start(
                (epoch, self.cm),
                self.key,
                (&duty, &permission),
                record,
                Some(task),
                self.refusals,
            )?;
            self.started_on(&permission);
            tracing::info!(card=line.card, %launch, "cm run: preceptor: started {launch} for {}",line.card);
            self.notices.status.preceptor.get_or_insert_default().active = Some(Reader {
                card: line.card,
                launch: launch.to_string(),
                cost_usd: None,
            });
            break;
        }
        Ok(())
    }
}

impl Task {
    pub(super) fn prepare(
        &self,
        epoch: &Id,
        card: &Id,
        dir: &Path,
    ) -> Result<(String, String), Error> {
        let (repo, text) = CardFiles::beside(&self.lanes)?.registered(epoch, card, &self.file)?;
        let commit = worktree::draft_checkout(dir, &self.origins.of(&repo), None)?;
        git::git(dir, &["remote", "remove", "origin"])?;
        // Never accept a result or a packet path supplied by the checkout.
        let cm = dir.join(".cm");
        fs::create_dir(&cm).map_err(|e| Error::io(&cm, e))?;
        Ok((text, commit.to_string()))
    }

    pub(super) fn save(
        &self,
        worker: &AdjudicateWorker,
        commit: String,
        session: Option<String>,
    ) -> Result<Pending, Error> {
        let body = types::ForecastBody {
            commit,
            hash: self.file.hash.clone(),
            model: worker.kit.model.clone(),
            effort: worker.kit.effort.clone(),
            session: session.unwrap_or_else(|| worker.launch.to_string()),
            forecast: answer()?,
        };
        let root = Path::new("..");
        let path = root.join(format!("{}.pending", worker.launch));
        setup::prepared(root, &body)?
            .persist(&path)
            .map_err(|e| Error::io(&path, e.error))?;
        Ok(Pending { path, body })
    }
}

pub(super) struct Pending {
    path: PathBuf,
    body: types::ForecastBody,
}

impl Pending {
    pub(super) async fn seal(self, epoch: &Id, card: &Id) -> Result<(), Error> {
        api::patiently(|| Ok(deliver(epoch, card.as_str(), &self.body, &self.path))).await
    }
}

async fn deliver(
    epoch: &Id,
    card: &str,
    body: &types::ForecastBody,
    pending: &Path,
) -> Result<(), Error> {
    let sent = call!(
        with(epoch, "run")?,
        seal_forecast,
        epoch.as_str(),
        card,
        body
    );
    if sent.is_ok() || matches!(sent, Err(Error::Refused(_))) {
        fs::remove_file(pending).map_err(|e| Error::io(pending, e))?;
    }
    sent.map(drop)
}

fn answer() -> Result<serde_json::Map<String, serde_json::Value>, Error> {
    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    enum Answer {
        Forecast {
            forecast: String,
            first_failure: String,
            confidence: f64,
            falsifier: String,
        },
        Abstain {},
    }
    let path = Path::new(worktree::RESULT);
    let bad = |why: &str| Error::Input(format!("preceptor: invalid result ({why})"));
    if !fs::symlink_metadata(path)
        .map_err(|e| Error::io(path, e))?
        .is_file()
    {
        return Err(bad("expected a regular file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(32769).read_to_end(&mut bytes))
        .map_err(|e| Error::io(path, e))?;
    if bytes.len() > 32768 {
        return Err(bad("larger than 32768 bytes"));
    }
    // A serde diagnostic may quote the answer. Keep only the location and category.
    let invalid = |e: serde_json::Error| {
        bad(&format!(
            "{:?} at {}:{}",
            e.classify(),
            e.line(),
            e.column()
        ))
    };
    let answer: Answer = serde_json::from_slice(&bytes).map_err(invalid)?;
    if let Answer::Forecast {
        forecast,
        first_failure,
        confidence,
        falsifier,
    } = &answer
        && (!(0.0..=1.0).contains(confidence)
            || [forecast, first_failure, falsifier]
                .iter()
                .any(|s| s.trim().is_empty()))
    {
        return Err(bad("expected nonempty text and confidence from 0 to 1"));
    }
    serde_json::from_slice(&bytes).map_err(invalid)
}
