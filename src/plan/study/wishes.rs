//! A pending request lives on planning main, outside the scanner. The commit
//! that removes it is also the first time its card is visible to any scanner.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Client, Ctx, Error, Id, api, call, git, same, types, with};
use crate::line::card_name;

const LOOP_PREFIX: &str = "study-run-";
const SLOTS: usize = 2;

fn prefix(epoch: &Id) -> String {
    format!("store/factory/study-wishes/{epoch}/")
}

fn path(epoch: &Id, study: &Id) -> String {
    format!(
        "{}{}.json",
        prefix(epoch),
        study.as_str().to_ascii_lowercase()
    )
}

fn card_path(epoch: &Id, card: &str) -> String {
    format!("store/factory/cards/{epoch}/{card}.md")
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wish {
    study: Id,
    request: Id,
    at: u64,
    after: Vec<Id>,
    reason: String,
    commit: String,
    enough: types::EnoughRuns,
}

impl Wish {
    fn card(&self) -> String {
        format!("{LOOP_PREFIX}{}", self.request)
    }
}

pub(super) fn withdraw(ctx: &Ctx, root: &Path, epoch: &Id, study: &Id) -> Result<(), Error> {
    let tip = git::card_tip(root)?;
    let path = path(epoch, study);
    if !git::files(root, &tip, &prefix(epoch))?.contains(&path) {
        return Err(Error::Input(format!(
            "no pending request for {study}. Check cm study list"
        )));
    }
    let commit = git::consume_wishes(root, &tip, &[path], &[])?;
    ctx.answer(&serde_json::json!({"withdrawn":study,"commit":commit}))
}

pub(super) async fn request(
    ctx: &Ctx,
    root: &Path,
    epoch: &Id,
    line: types::StudyLine,
    after: Vec<Id>,
    reason: String,
) -> Result<(), Error> {
    let study: Id = line.study.parse().map_err(Error::Input)?;
    let rev = line.newest;
    if let Some(enough) = rev.enough {
        let wish = Wish {
            study,
            request: Id::random().map_err(|why| Error::Input(format!("no randomness: {why}")))?,
            at: crate::tokens::now(),
            after,
            reason,
            commit: rev.commit,
            enough,
        };
        let path = path(epoch, &wish.study);
        let text =
            serde_json::to_string_pretty(&wish).map_err(|why| Error::Input(why.to_string()))?;
        let file = git::put_on_main(root, &path, &text).map_err(|why| {
            Error::Input(format!(
                "{why}. Check cm study list. Withdraw an existing request with cm study again {} --drop",
                wish.study
            ))
        })?;
        return ctx.answer(
            &serde_json::json!({"pending":wish.study,"card":wish.card(),"commit":file.commit}),
        );
    }
    let plan = with(epoch, "plan")?;
    // A retry after an uncertain push or reply must find the same file.
    let key = serde_json::to_vec(&(&study, &rev.commit, &after, &reason))
        .map_err(|why| Error::Input(why.to_string()))?;
    let card = format!("study-{}", &git::sha256(&key)[..32]);
    let text = brief(root, epoch, &card, &study, &rev, &after, &reason)?;
    let body = types::CardBody {
        file: git::put_on_main(root, &card_path(epoch, &card), &text)?,
        lane: "study".into(),
        follows: None,
    };
    let written = call!(plan, create_card, epoch.as_str(), &card, &body)?;
    ctx.answer(&written)
}

fn brief(
    root: &Path,
    epoch: &Id,
    card: &str,
    study: &Id,
    rev: &types::StudyRevision,
    after: &[Id],
    reason: &str,
) -> Result<String, Error> {
    let origin = git::origin(root)?
        .ok_or_else(|| Error::Input("set origin to the planning repository".into()))?;
    let repo = crate::worktree::repository_of(&origin);
    let dependencies: Vec<_> = after
        .iter()
        .map(|id| card_name(epoch, id.as_str()))
        .collect();
    let header = toml::to_string(&serde_json::json!({
        "name":card_name(epoch,card), "title":format!("Run study {study} again"),
        "classes":["study"],"repo":repo,"lane":"study","carded_from":format!("cmrn::study/{study}"),
        "relies_on":dependencies,
    }))
    .map_err(|why| Error::Input(why.to_string()))?;
    Ok(format!(
        "+++\n{header}+++\n\nImportance: should work.\n\n{reason}\n\n\
         Question: {}\nLast answer: {}\nWhat each result changes: {}\n\n\
         Follow the rerun instructions in the pinned study below ({} at {}). \
         Report the evidence and what each result changes. \
         Land the new answer and answer date in the study file {}.\n\n{}\n",
        rev.asks,
        rev.answer.as_deref().unwrap_or("no answer yet"),
        rev.changes
            .as_deref()
            .unwrap_or("explain which decision each outcome would change"),
        rev.path,
        rev.commit,
        rev.path,
        rev.text
    ))
}

fn wishes(root: &Path, tip: &git::Oid, epoch: &Id) -> Result<Vec<Wish>, Error> {
    let mut wishes = Vec::new();
    for file in git::files(root, tip, &prefix(epoch))? {
        if !file.ends_with(".json") {
            continue;
        }
        let body = git::revision(root, &file, tip)?;
        let wish: Wish = serde_json::from_str(&body.text)
            .map_err(|why| Error::Input(format!("{file}: {why}")))?;
        if !loop_card(&wish.card()) {
            return Err(Error::Input(format!(
                "{file}: request must be a 32-digit hex id"
            )));
        }
        if path(epoch, &wish.study) != file {
            return Err(Error::Input(format!(
                "{file}: use the filename for study {}",
                wish.study
            )));
        }
        wishes.push(wish);
    }
    wishes.sort_by_key(|wish| wish.at);
    Ok(wishes)
}

fn loop_card(name: &str) -> bool {
    name.strip_prefix(LOOP_PREFIX)
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

// Count published but still unregistered files too. A lost reply, a scanner
// running in another checkout and a restart all see the same occupied slots.
fn slots(
    root: &Path,
    tip: &git::Oid,
    epoch: &Id,
    studies: &types::Studies,
) -> Result<usize, Error> {
    let prefix = format!("store/factory/cards/{epoch}/");
    let mut waiting: BTreeSet<_> = git::files(root, tip, &prefix)?
        .into_iter()
        .filter_map(|file| {
            let name = file.strip_prefix(&prefix)?.strip_suffix(".md")?;
            loop_card(name).then(|| name.to_ascii_lowercase())
        })
        .collect();
    for card in studies.studies.iter().flat_map(|line| &line.cards) {
        if same(&card.epoch, epoch.as_str()) && loop_card(&card.card) {
            let name = card.card.to_ascii_lowercase();
            if matches!(card.state, types::StateWord::Planned) {
                waiting.insert(name);
            } else {
                waiting.remove(&name);
            }
        }
    }
    Ok(SLOTS.saturating_sub(waiting.len()))
}

enum Status {
    Waiting(String),
    Ready,
}

fn threshold(wish: &Wish, ended: &[types::EndedCard]) -> Result<u64, String> {
    if wish.after.is_empty() {
        return Ok(wish.at);
    }
    let mut last = 0;
    let mut missing = Vec::new();
    for id in &wish.after {
        match ended.iter().find(|row| same(&row.card, id.as_str())) {
            None => missing.push(format!("waiting for {id} to ship")),
            Some(row) if matches!(row.state, types::Ending::Cancelled) => {
                missing.push(format!("{id} cancelled"))
            }
            Some(row) => match row.ended_at {
                Some(at) => last = last.max(at),
                None => missing.push(format!("{id} shipment time unavailable")),
            },
        }
    }
    if missing.is_empty() {
        Ok(last)
    } else {
        Err(missing.join(", "))
    }
}

async fn assess(
    read: &Client,
    epoch: &Id,
    root: &Path,
    tip: &git::Oid,
    studies: &types::Studies,
    wishes: Vec<Wish>,
) -> Result<Vec<(Wish, Status)>, Error> {
    let mut slots = slots(root, tip, epoch, studies)?;
    let ended = if wishes.iter().any(|w| !w.after.is_empty()) {
        super::super::archive::read_ended(read, epoch, true)
            .await
            .map(|page| page.cards)
    } else {
        Ok(Vec::new())
    };
    let mut result = Vec::new();
    for wish in wishes {
        let start = match &ended {
            Ok(cards) => threshold(&wish, cards),
            Err(_) if wish.after.is_empty() => Ok(wish.at),
            Err(why) => Err(format!("shipments unavailable: {why}")),
        };
        let status = match start {
            Err(why) => Status::Waiting(why),
            Ok(after) => {
                let types::EnoughRuns { lane, runs } = &wish.enough;
                let mut count = 0;
                let sample =
                    super::evidence::runs(read, epoch, lane, after.saturating_add(1), |_| {
                        count += 1;
                        count < *runs
                    })
                    .await;
                match sample {
                    Err(why) => Status::Waiting(format!("{lane} runs unavailable: {why}")),
                    Ok(()) if count < *runs => Status::Waiting(format!(
                        "{count}/{runs} {lane} runs since {}",
                        crate::line::utc(after)
                    )),
                    Ok(()) if slots == 0 => Status::Waiting("waiting for a study slot".into()),
                    Ok(()) => {
                        slots -= 1;
                        Status::Ready
                    }
                }
            }
        };
        result.push((wish, status));
    }
    Ok(result)
}

pub(super) async fn pending(
    read: &Client,
    epoch: &Id,
    root: &Path,
    tip: &git::Oid,
    studies: &types::Studies,
) -> Result<BTreeMap<String, String>, Error> {
    let wishes = wishes(root, tip, epoch)?;
    if wishes.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut pending = BTreeMap::new();
    for (wish, status) in assess(read, epoch, root, tip, studies, wishes).await? {
        let why = match status {
            Status::Waiting(why) => why,
            Status::Ready => "ready for the next standing pass".into(),
        };
        pending.insert(
            wish.study.as_str().to_ascii_lowercase(),
            format!("{} ({why})", wish.reason),
        );
    }
    Ok(pending)
}

pub(crate) struct Batch {
    remove: Vec<String>,
    cards: Vec<(String, String)>,
}

impl Batch {
    pub(crate) fn publish(self, root: &Path, tip: &git::Oid) -> Result<git::Oid, Error> {
        git::consume_wishes(root, tip, &self.remove, &self.cards)
    }
}

/// Collect evidence without writing so the loop can honor a stop before it pushes.
pub(crate) async fn ready(
    read: &Client,
    epoch: &Id,
    root: &Path,
    tip: &git::Oid,
) -> Result<Option<Batch>, Error> {
    let wishes = wishes(root, tip, epoch)?;
    if wishes.is_empty() {
        return Ok(None);
    }
    let studies = call!(read, list_studies)?;
    let mut remove = Vec::new();
    let mut cards = Vec::new();
    for (wish, status) in assess(read, epoch, root, tip, &studies, wishes).await? {
        if let Status::Waiting(why) = status {
            tracing::debug!("study {}: {why}", wish.study);
            continue;
        }
        let id = wish.study.as_str();
        let history;
        let rev = match studies
            .studies
            .iter()
            .find(|s| same(&s.study, id) && s.newest.commit == wish.commit)
        {
            Some(line) => &line.newest,
            None => {
                history = call!(read, get_study, id)?;
                history
                    .revisions
                    .iter()
                    .find(|r| r.commit == wish.commit)
                    .ok_or_else(|| {
                        Error::Input(format!("study {id}: revision {} unavailable", wish.commit))
                    })?
            }
        };
        let card = wish.card();
        let text = brief(
            root,
            epoch,
            &card,
            &wish.study,
            rev,
            &wish.after,
            &wish.reason,
        )?;
        cards.push((card_path(epoch, &card), text));
        remove.push(path(epoch, &wish.study));
    }
    if cards.is_empty() {
        return Ok(None);
    }
    Ok(Some(Batch { remove, cards }))
}
