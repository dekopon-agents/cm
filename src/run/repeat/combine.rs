//! One pair per standing pass. The published file reserves its name even after a
//! refusal. Only a saved, unanswered request may reuse it.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use progenitor_client::ClientInfo;
use serde::{Deserialize, Serialize};

use super::{Config, Interrupt, Settings, named};
use crate::adjudicate::card_id;
use crate::api::{
    self,
    types::{self, EventView, RoleView, StateView, StateWord, VerdictWord},
};
use crate::card_files::{CardFiles, card_path};
use crate::error::Error;
use crate::id::{Id, same};
use crate::plan::{self, Header, call, with};
use crate::tokens::Token;
use crate::{git, line, setup};

const PENDING: &str = "pending.json";

pub(super) struct Turn {
    _lock: File,
    dir: PathBuf,
    client: api::Client,
    full: Vec<String>,
    blocked: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    card: Id,
    body: types::SupersedeBody,
}

impl super::Pass<'_> {
    pub(in crate::run) fn selection_client(
        &self,
        epoch: &Id,
        role: &str,
    ) -> Result<api::Client, Error> {
        if self.combine.is_some() {
            api::direct(&Token::read(epoch, role)?)
        } else {
            with(epoch, role)
        }
    }

    /// Once a read came from another API, switching back cannot make this pass safe to join.
    pub(in crate::run) fn restrict_combine_to(&mut self, client: &api::Client) {
        self.combine = self
            .combine
            .take()
            .filter(|turn| turn.client.baseurl() == client.baseurl());
    }
}

impl Turn {
    /// Before demand, even if the originals have left the queue or the setting changed.
    pub(super) async fn begin(
        epoch: &Id,
        dir: &Path,
        config: Option<&Config>,
    ) -> Result<Option<Self>, Error> {
        let directory = |base: &str| dir.join("combine").join(git::sha256(base.as_bytes()));
        if !config.is_some_and(|c| c.runner.lanes.values().any(|l| l.combine)) {
            // A disabled loop needs no token unless it owes this API a replay.
            let pending = directory(&api::base()?).join(PENDING);
            if !pending
                .try_exists()
                .map_err(|why| Error::io(&pending, why))?
            {
                return Ok(None);
            }
        }
        let client = api::direct(&Token::read(epoch, "combinator")?)?;
        // The configured address can change between the check and opening the client.
        let dir = directory(client.baseurl());
        let Some(lock) = named::hold_pass(&dir, "combine.lock")? else {
            return Ok(None);
        };
        let turn = Self {
            _lock: lock,
            dir,
            client,
            full: Vec::new(),
            blocked: BTreeSet::new(),
        };
        if let Some((_, request)) = setup::read(&turn.dir.join(PENDING))? {
            turn.send(epoch, request).await?;
            return Ok(None);
        }
        Ok(Some(turn))
    }

    async fn send(&self, epoch: &Id, request: Request) -> Result<(), Error> {
        let Request { card, body } = request;
        match call!(
            self.client,
            supersede_cards,
            epoch.as_str(),
            card.as_str(),
            &body
        ) {
            Ok(written) => {
                let types::Receipt::Superseded(receipt) = written.receipt else {
                    return Err(Error::BadReply {
                        operation: "supersede_cards",
                        why: "expected a supersede receipt".into(),
                    });
                };
                let names = receipt
                    .replaced
                    .iter()
                    .map(plan::replaced_id)
                    .collect::<Vec<_>>();
                tracing::info!("cm run: joined {} as {card}", names.join(" and "));
            }
            Err(why @ (Error::Refused(_) | Error::Token(_) | Error::Upgrade { .. })) => {
                tracing::warn!("cm run: {card} refused: {why}")
            }
            Err(why) => return Err(why),
        }
        let pending = self.dir.join(PENDING);
        fs::remove_file(&pending).map_err(|why| Error::io(&pending, why))
    }

    pub(super) fn observe(
        &mut self,
        settings: &Settings,
        lanes: &[types::LaneDemand],
        board: &[types::CardLine],
    ) {
        for row in lanes {
            if row.capacity_left == Some(0) && settings.lane(&row.lane).is_some_and(|l| l.combine) {
                self.full.push(row.lane.clone());
            }
        }
        for card in board {
            for wait in &card.waits_on {
                self.blocked.insert(card.card.to_ascii_lowercase());
                self.blocked.insert(wait.card.to_ascii_lowercase());
            }
        }
    }

    pub(super) async fn join(
        self,
        epoch: &Id,
        read: &api::Client,
        files: &CardFiles,
        paths: &BTreeSet<String>,
        interrupt: &mut Interrupt,
    ) -> Result<(), Error> {
        for lane in &self.full {
            let pair = tokio::select! {
                biased;
                _ = interrupt.rest(std::time::Duration::MAX) => return Ok(()),
                result = self.pair(epoch, lane, read, files, paths) => result?,
            };
            if let Some([a, b]) = pair {
                if interrupt.halted().await {
                    break;
                }
                let request = publish(epoch, lane, files, a, b)?;
                let pending = self.dir.join(PENDING);
                setup::prepared(&self.dir, &request)?
                    .persist(&pending)
                    .map_err(|why| Error::io(&pending, why.error))?;
                return self.send(epoch, request).await;
            }
        }
        Ok(())
    }

    async fn pair(
        &self,
        epoch: &Id,
        lane: &str,
        read: &api::Client,
        files: &CardFiles,
        paths: &BTreeSet<String>,
    ) -> Result<Option<[Part; 2]>, Error> {
        let queue = call!(read, get_queue, epoch.as_str(), lane)?;
        if queue.cards.len() < 2 {
            return Ok(None);
        }
        let mut first = Vec::<Part>::new();
        let mut best = None;
        for row in queue.cards {
            if row.seat.band != types::BandWord::Work
                || !matches!(row.hold, Some(types::HoldView::FullHold(_)))
                || self.blocked.contains(&row.card.to_ascii_lowercase())
            {
                continue;
            }
            let id = card_id(&row.card)?;
            let part = match part(epoch, lane, read, files, &id).await {
                Ok(Some(part)) => part,
                Ok(None) => continue,
                Err(why) if why.retried() => return Err(why),
                Err(why) => {
                    tracing::warn!("cm run: combine: {id}: {why}");
                    continue;
                }
            };
            // Once a pair fits, only an earlier first card can improve it.
            if let Some(i) = first
                .iter()
                .position(|a| same(&a.repo, &part.repo) && a.importance == part.importance)
            {
                best = Some([first.remove(i), part]);
                first.truncate(i);
                if first.is_empty() {
                    break;
                }
            } else if best.is_none()
                && !paths.contains(&card_path(epoch, &format!("{}-combo", part.id)))
            {
                first.push(part);
            }
        }
        Ok(best)
    }
}

struct Part {
    id: Id,
    pin: types::Pin,
    repo: String,
    importance: &'static str,
    classes: Vec<String>,
    text: String,
}

async fn part(
    epoch: &Id,
    lane: &str,
    read: &api::Client,
    files: &CardFiles,
    id: &Id,
) -> Result<Option<Part>, Error> {
    let card = call!(read, get_card, epoch.as_str(), id.as_str())?;
    let detail = &card.detail;
    let RoleView::WorkView(work) = &detail.role else {
        return Ok(None);
    };
    if card.line.state != StateWord::Planned
        || !same(&card.line.lane, lane)
        || !card.line.waits_on.is_empty()
        || plan::claimed(&card).is_some()
        || detail.version.is_some_and(|v| v > 1)
        || detail.follows.is_some()
        || detail.replaces.is_some()
        || work.model.is_some()
        || !accepted(epoch, read, &card, work).await?
    {
        return Ok(None);
    }
    let (repo, text) = files.registered(epoch, id, &work.file)?;
    let header = Header::read(&text).map_err(|why| Error::Input(why.to_string()))?;
    if header.follows.is_some()
        || header.adopt.is_some()
        || header.model.is_some()
        || header.replaces.is_some()
    {
        return Ok(None);
    }
    let importance = plan::importance(&text)
        .map_err(|given| Error::Input(format!("unknown Importance {given}")))?;
    Ok(Some(Part {
        id: id.clone(),
        pin: work.file.clone(),
        repo,
        importance,
        classes: header.classes,
        text,
    }))
}

fn tiny(findings: &[types::FindingView]) -> bool {
    findings
        .iter()
        .flat_map(|f| f.text.lines())
        .any(|line| line.trim() == "size: tiny")
}

async fn accepted(
    epoch: &Id,
    read: &api::Client,
    card: &types::CardView,
    work: &types::RoleViewWorkView,
) -> Result<bool, Error> {
    if let Some(check) = plan::covering_check(card, &work.file) {
        return Ok(tiny(&check.findings));
    }
    let Some(name) = &work.preflight else {
        return Ok(false);
    };
    let gate = call!(read, get_card, epoch.as_str(), name)?;
    if !matches!(&gate.detail.role, RoleView::PreflightView(pre) if pre.pin == work.pin)
        || !gate
            .line
            .subject
            .as_ref()
            .is_some_and(|s| same(s, &card.line.card))
        || !matches!(&gate.detail.standing, StateView::JudgedView(j) if j.verdict == VerdictWord::Accept)
    {
        return Ok(false);
    }
    Ok(gate
        .history
        .iter()
        .rev()
        .find_map(|e| match &e.event {
            Some(EventView::VerdictView(v)) if same(&v.card, name) => Some(v),
            _ => None,
        })
        .is_some_and(|v| v.verdict == VerdictWord::Accept && tiny(&v.findings)))
}

fn publish(epoch: &Id, lane: &str, files: &CardFiles, a: Part, b: Part) -> Result<Request, Error> {
    files.check_destination()?;
    let card = format!("{}-combo", a.id)
        .parse::<Id>()
        .map_err(Error::Input)?;
    let classes: BTreeSet<_> = a.classes.into_iter().chain(b.classes).collect();
    let header = toml::to_string(&serde_json::json!({
        "name": line::card_name(epoch, card.as_str()),
        "title": format!("{} and {}", a.id, b.id),
        "lane": lane, "repo": a.repo, "classes": classes,
        "relies_on": [], "replaces": [a.id, b.id],
    }))
    .map_err(|why| Error::Input(why.to_string()))?;
    let text = format!(
        "+++\n{header}+++\n\nImportance: {}.\n\nA declared combo of 2 parts.\n\nEach part's acceptance still stands.\n\n## {}\n\n{}\n\n## {}\n\n{}",
        a.importance, a.id, a.text, b.id, b.text
    );
    let file = git::put_on_main(&files.root, &card_path(epoch, card.as_str()), &text)?;
    Ok(Request {
        card,
        body: types::SupersedeBody {
            file,
            lane: lane.to_owned(),
            follows: None,
            replaces: vec![a.pin, b.pin],
            reason: "Join two tiny cards waiting on a full lane".into(),
        },
    })
}
