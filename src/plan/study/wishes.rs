//! A pending request lives on planning main, outside the scanner. The commit
//! that removes it is also the first time its card is visible to any scanner.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{CardFiles, Client, Ctx, Error, Id, api, call, git, same, types, with};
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
    let commit = git::change_wishes(root, &tip, &[path], &[])?;
    ctx.answer(&serde_json::json!({"withdrawn":study,"commit":commit}))
}

pub(super) async fn request(
    ctx: &Ctx,
    files: &CardFiles,
    epoch: &Id,
    line: types::StudyLine,
    after: Vec<Id>,
    reason: String,
) -> Result<(), Error> {
    let study: Id = line.study.parse().map_err(Error::Input)?;
    let root = &files.root;
    // The request must survive a lost push reply, including when a standing
    // pass already replaced it with a card and the study has since changed.
    let key = serde_json::to_vec(&(&study, &after, &reason))
        .map_err(|why| Error::Input(why.to_string()))?;
    let request: Id = git::sha256(&key)[..32].parse().map_err(Error::Input)?;
    let tip = git::card_tip(root)?;
    let card = format!("{LOOP_PREFIX}{request}");
    let published = card_path(epoch, &card);
    if git::files(root, &tip, &published)?.contains(&published) {
        return ctx.answer(&serde_json::json!({"published":study,"card":card,
            "commit":git::last_change(root, &tip, &published)?}));
    }
    // A caller can lose the create reply and retry after a revision adds
    // "enough". Keep the original route, including an explicit push whose
    // registration still needs to finish.
    let immediate = format!("study-{request}");
    let file = card_path(epoch, &immediate);
    let pushed = git::files(root, &tip, &file)?.contains(&file);
    if pushed
        && line
            .cards
            .iter()
            .any(|c| same(&c.epoch, epoch.as_str()) && same(&c.card, &immediate))
    {
        return ctx.answer(&serde_json::json!({"published":study,"card":immediate,
            "commit":git::last_change(root, &tip, &file)?}));
    }
    let path = path(epoch, &study);
    if !pushed && git::files(root, &tip, &path)?.contains(&path) {
        let pending = read_wish(root, &tip, epoch, &path)?;
        if pending.request == request {
            return ctx.answer(&serde_json::json!({"pending":study,"card":card,
                "commit":git::last_change(root, &tip, &path)?}));
        }
        return Err(Error::Input(format!(
            "study {study} already has a pending request. Check cm study list or withdraw with cm study again {study} --drop"
        )));
    }
    if !pushed && let Some(enough) = line.newest.enough {
        let wish = Wish {
            study,
            request,
            at: crate::tokens::now(),
            after,
            reason,
            enough,
        };
        let text =
            serde_json::to_string_pretty(&wish).map_err(|why| Error::Input(why.to_string()))?;
        let commit = git::change_wishes(root, &tip, &[], &[(path, text)]).map_err(|why| {
            Error::Input(format!("{why}. To recover {card}, retry the same command"))
        })?;
        return ctx.answer(&serde_json::json!({"pending":wish.study,"card":card,"commit":commit}));
    }
    let plan = with(epoch, "plan")?;
    let text = brief(files, epoch, &immediate, &study, &after, &reason)?;
    let body = types::CardBody {
        file: git::put_on_main(root, &file, &text)?,
        lane: "study".into(),
        follows: None,
    };
    let written = call!(plan, create_card, epoch.as_str(), &immediate, &body)?;
    ctx.answer(&written)
}

// Creation pins carded_from and appends that exact study to the worker's
// packet. Copying a revision here would race an edit before either PUT or scan.
fn brief(
    files: &CardFiles,
    epoch: &Id,
    card: &str,
    study: &Id,
    after: &[Id],
    reason: &str,
) -> Result<String, Error> {
    let repo = crate::worktree::repository_of(&files.origin);
    let dependencies: Vec<_> = after
        .iter()
        .map(|id| card_name(epoch, id.as_str()))
        .collect();
    let header = toml::to_string(&serde_json::json!({
        "name":card_name(epoch,card), "title":format!("Run study {study} again"),
        "classes":[],"repo":repo,"lane":"study","carded_from":format!("cmrn::study/{study}"),
        "relies_on":dependencies,
    }))
    .map_err(|why| Error::Input(why.to_string()))?;
    Ok(format!(
        "+++\n{header}+++\n\nImportance: should work.\n\n{reason}\n\n\
         Use the pinned study {study} attached to this packet. Answer its question \
         (asks), compare with its last answer if any, and follow its rerun instructions. \
         Report the evidence and what each result changes, using its changes field when present. \
         Land the new answer and answer date in the pinned study's file.\n"
    ))
}

fn read_wish(root: &Path, tip: &git::Oid, epoch: &Id, file: &str) -> Result<Wish, Error> {
    let body = git::revision(root, file, tip)?;
    let wish: Wish =
        serde_json::from_str(&body.text).map_err(|why| Error::Input(format!("{file}: {why}")))?;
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
    Ok(wish)
}

fn wishes(root: &Path, tip: &git::Oid, epoch: &Id) -> Result<Vec<Wish>, Error> {
    let mut wishes = Vec::new();
    for file in git::files(root, tip, &prefix(epoch))? {
        if !file.ends_with(".json") {
            continue;
        }
        match read_wish(root, tip, epoch, &file) {
            Ok(wish) => wishes.push(wish),
            Err(why) => eprintln!("cm: skipping study request: {why}"),
        }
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

enum Purpose {
    List,
    File,
}

async fn shipments(
    read: &Client,
    epoch: &Id,
    wishes: &[Wish],
) -> Result<Vec<types::EndedCard>, Error> {
    let mut missing: BTreeSet<_> = wishes
        .iter()
        .flat_map(|w| &w.after)
        .map(|id| id.as_str().to_ascii_lowercase())
        .collect();
    let mut found = Vec::new();
    if !missing.is_empty() {
        let mut pages = 0;
        let left = super::super::archive::read_ended(read, epoch, |page| {
            pages += 1;
            found.extend(
                page.into_iter()
                    .filter(|row| missing.remove(&row.card.to_ascii_lowercase())),
            );
            !missing.is_empty() && pages < super::MAX_PAGES
        })
        .await?;
        if left > 0 && !missing.is_empty() {
            return Err(Error::Input(format!(
                "stopped after {pages} pages of endings with {left} left"
            )));
        }
    }
    Ok(found)
}

async fn assess(
    read: &Client,
    epoch: &Id,
    wishes: Vec<Wish>,
    mut slots: usize,
    purpose: Purpose,
) -> Vec<(Wish, Status)> {
    let mut result = Vec::new();
    if slots == 0 && matches!(purpose, Purpose::File) {
        return result;
    }
    let ended = shipments(read, epoch, &wishes).await;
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
        if slots == 0 && matches!(purpose, Purpose::File) {
            break;
        }
    }
    result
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
    let slots = slots(root, tip, epoch, studies)?;
    for (wish, status) in assess(read, epoch, wishes, slots, Purpose::List).await {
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
        git::change_wishes(root, tip, &self.remove, &self.cards)
    }
}

/// Collect evidence without writing so the loop can honor a stop before it pushes.
pub(crate) async fn ready(
    read: &Client,
    epoch: &Id,
    files: &CardFiles,
    tip: &git::Oid,
) -> Result<Option<Batch>, Error> {
    let root = &files.root;
    let wishes = wishes(root, tip, epoch)?;
    if wishes.is_empty() {
        return Ok(None);
    }
    super::check_destination(files)?;
    let studies = call!(read, list_studies)?;
    let mut remove = Vec::new();
    let mut cards = Vec::new();
    let slots = slots(root, tip, epoch, &studies)?;
    for (wish, status) in assess(read, epoch, wishes, slots, Purpose::File).await {
        if let Status::Waiting(why) = status {
            tracing::debug!("study {}: {why}", wish.study);
            continue;
        }
        let card = wish.card();
        let text = brief(files, epoch, &card, &wish.study, &wish.after, &wish.reason)?;
        cards.push((card_path(epoch, &card), text));
        remove.push(path(epoch, &wish.study));
    }
    if cards.is_empty() {
        return Ok(None);
    }
    Ok(Some(Batch { remove, cards }))
}
