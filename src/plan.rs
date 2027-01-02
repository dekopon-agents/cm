//! The plan, run, read and admin commands on the generated client.

mod archive;
pub(crate) mod drafts;
mod first;
mod header;
pub mod ideas;
mod moves;
mod packet;
mod preview;
mod registration;
mod replace;
pub(crate) mod study;
mod sweep;
mod trail;
mod wait;
mod why;
pub(crate) use archive::ended_page;
pub use archive::{archive, unarchive};
pub use first::first;
pub(crate) use header::{Header, misjudged, unfit};
pub use moves::{Move, limbo};
pub use packet::packet;
pub use preview::{preview, subagent};
pub use replace::{NotReplaced, Replaces};
pub use sweep::repin_behind;
pub use wait::{WAIT_HELP, wait};
pub use why::why;

use std::path::Path;

use crate::Ctx;
use crate::api::{self, Client, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::reason::{Flag, Reason};
use crate::run::landing::{self, Action};
use crate::run::motorcade::{Ancestry, Lookup, Motorcade};
use crate::tokens::Token;
pub(crate) use header::Unheaded;
use types::StateWord;

/// A client holding the token kept for `name` in the epoch's folder, read now.
pub fn with<'a>(epoch: &Id, name: impl Into<crate::tokens::Slot<'a>>) -> Result<Client, Error> {
    api::client(Some(&Token::read(epoch, name)?))
}

macro_rules! call {
    ($client:expr, $op:ident $(, $arg:expr)*) => {
        api::call(stringify!($op), $client.$op($($arg),*)).await
    };
}
pub(crate) use call;

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Dependents {
    Keep,
    Cancel,
    Drop,
}

impl From<Dependents> for types::DependentsWord {
    fn from(d: Dependents) -> Self {
        match d {
            Dependents::Keep => Self::Keep,
            Dependents::Cancel => Self::Cancel,
            Dependents::Drop => Self::Drop,
        }
    }
}

/// `epoch apply`: reads the table as `HEAD` holds it, once `origin/main` holds `HEAD` and
/// still has that table, never from the disk; registers every recipe file the table names,
/// at the commit that last changed it, so a re-run sends a revision the store already holds
/// and adds no row; accepts the first revision of a name with none accepted, and never moves
/// a mark; then says which lanes the table adds and drops, and applies it.
pub async fn apply(ctx: &Ctx, file: &Path) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let (root, path) = git::locate(file)?;
    let git::Published { commit: head, tip } = git::published_at_tip(&root, "HEAD")?;
    let table = git::revision(&root, &path, &head)?;
    as_main_has_it(&root, &path, &table, &tip)?;
    let mut lanes = crate::lanes::parse(&table.text, &format!("{path} at {head}"))?;
    lanes.body.reason = Some(table_reason(&root, &path, &head)?);
    let mut recipes = Vec::new();
    for recipe in &lanes.recipes {
        let changed = git::last_change(&root, &head, &recipe.path)?;
        let body = git::revision(&root, &recipe.path, &changed)?;
        let plan = with(epoch, "plan")?;
        let registered = call!(
            plan,
            register_revision,
            recipe.kind,
            &recipe.id,
            None,
            &body
        )?;
        let accepted = match registered.mark {
            Some(_) => false,
            None => {
                let accept = types::AcceptBody {
                    commit: changed.to_string(),
                    hash: body.hash.clone(),
                    replaces: None,
                };
                resend_accept(epoch, recipe.kind, &recipe.id, accept).await?;
                true
            }
        };
        recipes.push(serde_json::json!({
            "reference": registered.reference,
            "hash": registered.hash,
            "accepted_now": accepted,
        }));
    }
    let admin = with(epoch, "admin")?;
    say_lane_changes(epoch, &lanes.body).await;
    let started = call!(admin, apply_epoch, epoch.as_str(), &lanes.body)?;
    let out =
        serde_json::json!({"epoch": started.epoch, "lanes": started.lanes, "recipes": recipes});
    ctx.show(&out, || {
        let accepted = recipes.iter().filter(|r| r["accepted_now"] == true).count();
        format!(
            "{}: {} lanes; {} recipe files registered, {accepted} accepted now",
            started.epoch,
            started.lanes.len(),
            recipes.len()
        )
    })
}

/// Follow the table's path from the same published commit we read, even if HEAD moves.
fn table_reason(root: &Path, path: &str, head: &git::Oid) -> Result<String, Error> {
    let changed = git::last_change(root, head, path)?;
    let subject = git::git(
        root,
        &[
            "rev-list",
            "-1",
            "--no-commit-header",
            "--format=%s",
            "--encoding=UTF-8",
            changed.as_str(),
            "--",
        ],
    )?;
    Ok(match subject.trim() {
        "" => changed.to_string(),
        subject => format!("{subject} ({changed})"),
    })
}

/// Refuses a table that is not the one main holds at `tip`: an older one would drop a lane
/// added since, and a dropped lane's name can't come back in the epoch.
fn as_main_has_it(
    root: &Path,
    path: &str,
    table: &types::FileBody,
    tip: &git::Oid,
) -> Result<(), Error> {
    let head = &table.commit;
    let why = match git::revision(root, path, tip) {
        Ok(main) if main.hash == table.hash => return Ok(()),
        Ok(_) => {
            format!("{path} at HEAD, {head}, is not the table origin/main holds now, at {tip}")
        }
        Err(why) => format!("origin/main has no table to match {path} at HEAD, {head}: {why}"),
    };
    Err(Error::Input(format!(
        "{why}. Nothing was sent: pull origin/main, then apply again"
    )))
}

/// Prints the lanes `table` adds to the epoch and the lanes it drops, one a line. The API
/// judges the table, so a failed read is said and stops nothing; an epoch the API doesn't
/// know has no lanes to compare.
async fn say_lane_changes(epoch: &Id, table: &types::LanesBody) {
    let compare = async {
        let read = with(epoch, "read")?;
        let board = call!(read, get_board, epoch.as_str(), None)?;
        Ok((read, board))
    };
    let (read, board) = match compare.await {
        Ok(pair) => pair,
        Err(error) if crate::line::no_such_epoch(&error) => return,
        Err(error) => {
            eprintln!(
                "cm: can't compare the table with epoch {epoch}'s lanes, and sends it all the same: {error}"
            );
            return;
        }
    };
    if let Err(why) = study::warn(&read, epoch, table).await {
        eprintln!("cm: can't compare study settings, sending the table anyway: {why}");
    }
    let new: Vec<&str> = table.lanes.iter().map(|r| r.head().name.as_str()).collect();
    let now: Vec<&str> = board.lanes.iter().map(|l| l.lane.as_str()).collect();
    for lane in missing(&new, &now) {
        eprintln!("cm: the table adds lane {lane}");
    }
    for lane in missing(&now, &new) {
        eprintln!("cm: the table drops lane {lane}");
    }
}

/// The names in `from` that `other` lacks.
fn missing<'a>(from: &[&'a str], other: &[&str]) -> Vec<&'a str> {
    let lacks = |name: &&str| !other.iter().any(|o| same(o, name));
    from.iter().copied().filter(lacks).collect()
}

/// An accept sent again, with the same body, while the API gives no answer: a store
/// repeats an accept only for the same body resent, so the mark is never read afresh.
async fn resend_accept(
    epoch: &Id,
    kind: types::RecipeKind,
    id: &str,
    body: types::AcceptBody,
) -> Result<types::Registered, Error> {
    api::patiently(|| {
        let admin = with(epoch, "admin")?;
        let (id, body) = (id.to_owned(), body.clone());
        Ok(async move { call!(admin, accept_revision, kind, &id, &body) })
    })
    .await
}

pub async fn close(ctx: &Ctx) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    ctx.answer(&call!(with(epoch, "admin")?, close_epoch, epoch.as_str())?)
}

pub async fn prune(ctx: &Ctx) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    ctx.answer(&call!(with(epoch, "admin")?, prune_epoch, epoch.as_str())?)
}

/// Check the file and count the line's refusals before publishing the card.
/// With `--replaces`, read the named cards first and end them in the same write.
pub async fn create_card(
    ctx: &Ctx,
    card: Id,
    lane: Option<Id>,
    file: &Path,
    at: Option<&str>,
    said: crate::line::Said,
    replaces: Replaces,
) -> Result<(), Error> {
    let asked = replaces.asked()?;
    let epoch = ctx.epoch()?;
    let replaced = match asked {
        Some(asked) => Some(asked.read(epoch).await?),
        None => None,
    };
    let source = match at {
        Some(at) => CardFile::Registered(git::registered(file, at)?),
        None => CardFile::Draft(git::Draft::read(file)?),
    };
    let (path, text) = source.content();
    let header = check_header(epoch, &card, path, text)?;
    let chosen = lane.is_none();
    let lane = crate::lanes::card_lane(lane, header.as_ref(), || {
        ctx.lane_table(None)
            .map(|(_, table)| table)
            .map_err(|why| Error::Input(format!("{why}. Set lane in the header or give --lane")))
    })?;
    let follows = said.create(&lane, header)?;
    if let Some(follows) = &follows {
        crate::line::check(epoch, follows, file, crate::line::Source::Hand).await?;
    }
    // Without a plan token, nothing is pushed.
    let plan = with(epoch, "plan")?;
    let file = match source {
        CardFile::Registered(body) => body,
        CardFile::Draft(draft) => git::publish(&draft)?,
    };
    let body = types::CardBody {
        file,
        follows: follows.map(Id::into),
        lane: lane.to_string(),
    };
    if let Some(replaced) = replaced {
        return replaced.send(ctx, &plan, &card, body).await;
    }
    let written = call!(plan, create_card, epoch.as_str(), card.as_str(), &body)?;
    #[derive(serde::Serialize)]
    struct Created {
        #[serde(flatten)]
        written: types::Written,
        #[serde(skip_serializing_if = "Option::is_none")]
        lane: Option<Id>,
    }
    ctx.answer(&Created {
        written,
        lane: chosen.then_some(lane),
    })
}

/// A card being filed explicitly. Check the same bytes we will send or publish.
pub(crate) enum CardFile {
    Registered(types::FileBody),
    Draft(git::Draft),
}

impl CardFile {
    pub(crate) fn content(&self) -> (&str, &str) {
        match self {
            Self::Registered(file) => (&file.path, &file.text),
            Self::Draft(draft) => (draft.path(), draft.text()),
        }
    }
}

/// Refuses a new card's file whose header can't be read or names another card, or whose
/// Importance is no level, before it is on main, where cm never changes it. A file with no
/// header, or a header with no name, is the API's to judge.
fn check_header(epoch: &Id, card: &Id, path: &str, text: &str) -> Result<Option<Header>, Error> {
    let mut whys = Vec::new();
    let header = match Header::read(text) {
        Err(Unheaded::Missing) => None,
        Err(why) => {
            whys.push(why.to_string());
            None
        }
        Ok(header) => {
            if let Some(name) = &header.name {
                whys.extend(header::misnamed(
                    name,
                    &crate::line::card_name(epoch, card.as_str()),
                ));
            }
            Some(header)
        }
    };
    whys.extend(misjudged(text));
    match whys.is_empty() {
        true => Ok(header),
        false => Err(Error::Input(format!(
            "{path}: {}: nothing was pushed or registered",
            whys.join("; ")
        ))),
    }
}

pub(crate) async fn view(epoch: &Id, card: &Id) -> Result<types::CardView, Error> {
    call!(
        with(epoch, "read")?,
        get_card,
        epoch.as_str(),
        card.as_str()
    )
}

pub(crate) enum Edit {
    Park(String),
    Unpark,
    Lane(Id, Reason),
    Swap(Id),
    /// The model the card is to name, or `None` for none.
    Model(Option<String>),
}

/// An edit sends the card's count of edits and the lineage it read them in, and a lane move
/// why. A model goes to its own route, with the admin token.
pub async fn edit(
    ctx: &Ctx,
    card: &Id,
    lane: Option<Id>,
    swap: Option<Id>,
    model: Option<String>,
    reason: Option<String>,
) -> Result<(), Error> {
    let edit = match (lane, swap, model, reason) {
        (Some(lane), None, None, reason) => Edit::Lane(lane, Reason::given(Flag::Reason, reason)?),
        (None, Some(other), None, None) => Edit::Swap(other),
        (None, None, Some(model), None) => Edit::Model((model != "default").then_some(model)),
        _ => {
            return Err(Error::Input(
                "give --lane with --reason, --swap alone, or --model alone".to_owned(),
            ));
        }
    };
    apply_edit(ctx, card, edit).await
}

pub(crate) async fn apply_edit(ctx: &Ctx, card: &Id, edit: Edit) -> Result<(), Error> {
    if matches!(&edit, Edit::Park(note) if note.trim().is_empty()) {
        return Err(Error::Input(
            "Give --note with a reason for parking the card.".to_owned(),
        ));
    }
    let epoch = ctx.epoch()?;
    let seen = view(epoch, card).await?;
    let body = match edit {
        Edit::Park(note) => types::EditBody::ParkBody(types::EditBodyParkBody {
            change: types::EditBodyParkBodyChange::Park,
            edits: seen.detail.edits,
            lineage: seen.lineage,
            note,
        }),
        Edit::Unpark => types::EditBody::UnparkBody(types::EditBodyUnparkBody {
            change: types::EditBodyUnparkBodyChange::Unpark,
            edits: seen.detail.edits,
            lineage: seen.lineage,
        }),
        Edit::Lane(lane, reason) => types::EditBody::ToLane(types::EditBodyToLane {
            change: types::EditBodyToLaneChange::Lane,
            edits: seen.detail.edits,
            lane: lane.to_string(),
            lineage: seen.lineage,
            reason: reason.into_text(),
        }),
        Edit::Swap(other) => swap_with(&seen, other.as_str()),
        Edit::Model(model) => {
            let body = types::ModelBody {
                edits: seen.detail.edits,
                lineage: seen.lineage,
                model,
            };
            return ctx.answer(&call!(
                with(epoch, "admin")?,
                name_model,
                epoch.as_str(),
                card.as_str(),
                &body
            )?);
        }
    };
    ctx.answer(&call!(
        with(epoch, "plan")?,
        edit_card,
        epoch.as_str(),
        card.as_str(),
        &body
    )?)
}

/// A swap of the card as `seen` read it with `other`, on its belt.
fn swap_with(seen: &types::CardView, other: &str) -> types::EditBody {
    types::EditBody::SwapWith(types::EditBodySwapWith {
        card: other.to_owned(),
        change: types::EditBodySwapWithChange::Swap,
        edits: seen.detail.edits,
        lineage: seen.lineage.clone(),
    })
}

/// The commit a work card's file is pinned at.
fn pinned_at(work: &types::RoleViewWorkView) -> Result<&str, Error> {
    match work.file.reference.rsplit_once('@') {
        Some((_, commit)) => Ok(commit),
        None => Err(Error::BadReply {
            operation: "get_card",
            why: format!("the file pin {} names no commit", work.file.reference),
        }),
    }
}

/// A re-pin names the commit the card is moved from, as its view shows it, and why.
pub async fn repin(
    ctx: &Ctx,
    card: &Id,
    file: &Path,
    at: &str,
    reason: Option<String>,
) -> Result<(), Error> {
    let reason = Reason::given(Flag::Reason, reason)?;
    let epoch = ctx.epoch()?;
    let seen = view(epoch, card).await?;
    let types::RoleView::WorkView(work) = &seen.detail.role else {
        return Err(Error::Input(format!(
            "{card} is not a work card: only a work card has a file to re-pin"
        )));
    };
    let from = pinned_at(work)?;
    let body = types::RepinBody {
        file: git::registered(file, at)?,
        from: from.to_owned(),
        reason: reason.into_text(),
    };
    ctx.answer(&call!(
        with(epoch, "plan")?,
        repin_card,
        epoch.as_str(),
        card.as_str(),
        &body
    )?)
}

/// Cancels the card once it reads that nothing the cancel would end is being built: the card,
/// and with `--dependents cancel` every live card that waits on it, directly or not, as the
/// board shows them. A card being built ends only by force.
pub async fn cancel(
    ctx: &Ctx,
    card: &Id,
    reason: String,
    dependents: Dependents,
) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let read = with(epoch, "read")?;
    // The board too: it may show a claim newer than a card's own view.
    let board = call!(read, get_board, epoch.as_str(), None)?;
    let mut ending = vec![card.to_string()];
    if matches!(dependents, Dependents::Cancel) {
        ending.extend(waiting_on(&board.cards, card.as_str()));
    }
    let mut cards = Vec::new();
    let mut views = Vec::new();
    for name in &ending {
        let seen = call!(read, get_card, epoch.as_str(), name)?;
        let state = newest(&board, &seen);
        let built = match state {
            StateWord::Working | StateWord::Submitted => true,
            StateWord::Planned => seen.detail.submissions > 0,
            StateWord::Shipped | StateWord::Cancelled => false,
        };
        if built {
            cards.push(Busy::of(&seen, state));
        }
        views.push(seen);
    }
    if !cards.is_empty() {
        let word = match dependents {
            Dependents::Keep => "keep",
            Dependents::Cancel => "cancel",
            Dependents::Drop => "drop",
        };
        return Err(Error::InProgress(InProgress {
            command: "cancel",
            cards,
            forced: vec![format!(
                "cm force --card {card} cancel --reason={} --dependents {word} --epoch {epoch}",
                shell_word(&reason)
            )],
        }));
    }
    let body = types::CancelBody {
        dependents: dependents.into(),
        reason,
    };
    let send = async || {
        call!(
            with(epoch, "plan")?,
            cancel_card,
            epoch.as_str(),
            card.as_str(),
            &body
        )
    };
    ctx.answer(&landing::guard(epoch, Action::Cancel(body.dependents), &views, send).await?)
}

/// Every live card that waits on `card`, directly or not, as the board shows them: work
/// cards, not the gate and bug cards that are made on a subject.
pub(crate) fn waiting_on(board: &[types::CardLine], card: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut next = vec![card.to_owned()];
    while let Some(on) = next.pop() {
        for line in board {
            let waits = line.waits_on.iter().any(|w| same(&w.card, &on));
            let made = line.subject.is_some() || line.subject_lane.is_some();
            if waits
                && !made
                && !found.iter().any(|f| same(f, &line.card))
                && !same(&line.card, card)
            {
                found.push(line.card.clone());
                next.push(line.card.clone());
            }
        }
    }
    found
}

/// Files a bug card on the card once it reads that no claim the filing would close is
/// working: filing closes every open claim on the card and on its gate cards, and leaves
/// the card and its submissions as they were.
pub async fn bug(ctx: &Ctx, card: &Id, reason: String) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let read = with(epoch, "read")?;
    let seen = call!(read, get_card, epoch.as_str(), card.as_str())?;
    // The board too: it may show a claim newer than the card's own view.
    let board = call!(read, get_board, epoch.as_str(), None)?;
    let mut cards = Vec::new();
    let state = newest(&board, &seen);
    if state == StateWord::Working {
        cards.push(Busy::of(&seen, state));
    }
    // Its gate cards: each card made on it that is not one of its bug cards.
    for line in board.cards.iter().filter(|line| {
        line.state == StateWord::Working
            && line
                .subject
                .as_deref()
                .is_some_and(|s| same(s, card.as_str()))
            && !crate::line::bug_subject(&line.card).is_some_and(|s| same(&s, card.as_str()))
    }) {
        let gate = call!(read, get_card, epoch.as_str(), &line.card)?;
        cards.push(Busy::of(&gate, line.state));
    }
    if !cards.is_empty() {
        let mut forced: Vec<String> = cards
            .iter()
            .map(|busy| {
                format!(
                    "cm force --card {} release --reason={} --epoch {epoch}",
                    busy.card,
                    shell_word(&reason)
                )
            })
            .collect();
        forced.push(format!(
            "cm card bug --card {card} --reason={} --epoch {epoch}",
            shell_word(&reason)
        ));
        return Err(Error::InProgress(InProgress {
            command: "bug",
            cards,
            forced,
        }));
    }
    let body = types::Reason { reason };
    ctx.answer(&call!(
        with(epoch, "plan")?,
        file_bug,
        epoch.as_str(),
        card.as_str(),
        &body
    )?)
}

/// Work a `card cancel` or `card bug` would end, and the forced way to end it.
#[derive(Debug)]
pub struct InProgress {
    command: &'static str,
    cards: Vec<Busy>,
    forced: Vec<String>,
}

/// A card being built, as its view shows it.
#[derive(Debug)]
struct Busy {
    card: String,
    state: StateWord,
    submissions: u32,
    /// When its newest claim began, as its history holds it.
    claimed: Option<u64>,
}

/// A card's state as the newer of its view and the board shows it: a claim either shows is
/// working.
fn newest(board: &types::Board, seen: &types::CardView) -> StateWord {
    let listed = board
        .cards
        .iter()
        .find(|line| same(&line.card, &seen.line.card))
        .map(|line| line.state);
    match (seen.line.state, listed) {
        (StateWord::Working, _) | (_, Some(StateWord::Working)) => StateWord::Working,
        (StateWord::Submitted, _) | (_, Some(StateWord::Submitted)) => StateWord::Submitted,
        (state, _) => state,
    }
}

impl Busy {
    fn of(seen: &types::CardView, state: StateWord) -> Self {
        Self {
            card: seen.line.card.clone(),
            state,
            submissions: seen.detail.submissions,
            claimed: claimed(seen),
        }
    }
}

/// When the card's newest claim began, as its history holds it.
fn claimed(seen: &types::CardView) -> Option<u64> {
    let mut newest = seen.history.iter().rev();
    newest
        .find(|e| e.verb == types::VerbWord::Claim)
        .map(|e| e.at)
}

impl std::fmt::Display for InProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "cm card {} would end work in progress, so nothing was sent:",
            self.command
        )?;
        for busy in &self.cards {
            write!(f, "  {}: {}", busy.card, busy.state)?;
            if busy.submissions > 0 {
                write!(f, ", {} submissions", busy.submissions)?;
            }
            match (busy.state, busy.claimed) {
                (StateWord::Working | StateWord::Submitted, Some(at)) => {
                    writeln!(f, ", claimed {}", crate::line::utc(at))?;
                }
                (StateWord::Working | StateWord::Submitted, None) => {
                    writeln!(f, ", its claim's start not in its history")?;
                }
                _ => writeln!(f, ", no open claim")?,
            }
        }
        write!(f, "Only force ends it (admin):")?;
        for command in &self.forced {
            write!(f, "\n  {command}")?;
        }
        Ok(())
    }
}

/// `text` as one shell word.
fn shell_word(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./=:@%+,".contains(&b))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

pub async fn note(
    ctx: &Ctx,
    card: &Id,
    note: String,
    slot: crate::tokens::Slot<'_>,
) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    ctx.answer(&call!(
        with(epoch, slot)?,
        add_card_note,
        epoch.as_str(),
        card.as_str(),
        &types::CardNoteBody { answer: None, note }
    )?)
}

/// The owner's own answer, on the version of a line it is about: the commit that holds it and
/// the owner's words. The line's refusals before it no longer count.
pub async fn note_answer(ctx: &Ctx, card: &Id, commit: String, note: String) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    crate::line::takes_answer(epoch, card).await?;
    ctx.answer(&call!(
        with(epoch, "admin")?,
        add_card_note,
        epoch.as_str(),
        card.as_str(),
        &types::CardNoteBody {
            answer: Some(commit),
            note
        }
    )?)
}

fn destination(cancelled: &types::StateViewCancelledView) -> String {
    let mut text = String::new();
    if let Some(mark) = &cancelled.moved {
        text.push_str(&format!(", moved to {}", mark.to));
    }
    if let Some(mark) = &cancelled.superseded {
        text.push_str(&format!(", replaced by {}", mark.by));
    }
    text
}

pub async fn show_card(ctx: &Ctx, card: &Id) -> Result<(), Error> {
    let seen = view(ctx.epoch()?, card).await?;
    ctx.show(&seen, || {
        let line = &seen.line;
        let waits: Vec<String> = line
            .waits_on
            .iter()
            .map(|w| format!("{} ({})", w.card, w.lane))
            .collect();
        let state = archive::state(line.state, line.archived.is_some());
        let mut text = format!("{} on {}: {state}", line.card, line.lane);
        if let Some(commit) = &seen.merge_commit {
            text.push_str(&format!(", merged as {commit}"));
        }
        if let types::RoleView::WorkView(work) = &seen.detail.role
            && let Some(pin) = &work.moved_from
        {
            text.push_str(&format!(", moved from {}", moves::name(pin)));
        }
        if let types::StateView::CancelledView(cancelled) = &seen.detail.standing {
            text.push_str(&destination(cancelled));
        }
        if let Some(replaces) = &seen.detail.replaces {
            let cards: Vec<&str> = replaces.cards.iter().map(replace::id).collect();
            text.push_str(&format!(", replaced {}", cards.join(" and ")));
        }
        if !waits.is_empty() {
            text.push_str(&format!(", waits on {}", waits.join(", ")));
        }
        text.push_str(&behind(&line.stale));
        text.push_str(&crate::adjudicate::parking(&line.outside));
        if let Some(mark) = &line.archived {
            text.push_str(&format!(
                "\narchived by {} at {}: {}",
                mark.actor,
                crate::line::utc(mark.at),
                mark.reason
            ));
        }
        text.push_str(&trail::plain(&seen));
        text.push_str(&format!("\n{} events in its history", seen.history.len()));
        // Only history gives both kinds of note a sequence, even within one second.
        let mut notes = Vec::new();
        for row in &seen.history {
            let (kind, words) = match &row.event {
                Some(types::EventView::NoteEvent(n)) => {
                    (format!("claim {}", n.generation), &n.note)
                }
                Some(types::EventView::CardNoteEvent(n)) => ("card note".to_owned(), &n.note),
                _ => continue,
            };
            notes.push((row, kind, words));
        }
        notes.sort_by_key(|(row, _, _)| row.seq);
        for (row, kind, words) in notes {
            text.push_str(&format!(
                "\n{} {} ({kind}): {words}",
                crate::line::utc(row.at),
                trail::actor(&row.actor, row.session.as_deref())
            ));
        }
        text
    })
}

/// A card's references behind the newest revision the store was given, as its plain line
/// ends: empty for none.
fn behind(stale: &[types::Behind]) -> String {
    let refs: Vec<String> = stale
        .iter()
        .map(|b| format!("{} (newest {})", b.held.reference, b.newest.reference))
        .collect();
    match refs.is_empty() {
        true => String::new(),
        false => format!(", behind on {}", refs.join(", ")),
    }
}

pub async fn demand(ctx: &Ctx) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let demand = call!(with(epoch, "run")?, get_demand, epoch.as_str())?;
    ctx.show(&demand, || {
        let rows: Vec<String> = demand
            .lanes
            .iter()
            .map(|l| {
                let left = l.capacity_left.map_or("-".to_owned(), |c| c.to_string());
                format!(
                    "{}: {} claimable, capacity left {left}, {} starts pending, {} unclaimed{}",
                    l.lane,
                    l.claimable.len(),
                    l.starts_pending,
                    l.starts_unclaimed,
                    match l.claimable.is_empty() {
                        true => String::new(),
                        false => format!(" ({})", l.claimable.join(" ")),
                    }
                )
            })
            .collect();
        rows.join("\n")
    })
}

/// Records a start with a fresh launch id, and prints it: the worker's claim carries it.
pub async fn start(ctx: &Ctx, lane: &Id) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let launch = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    let started = call!(
        with(epoch, "run")?,
        record_start,
        epoch.as_str(),
        lane.as_str(),
        &body
    )?;
    ctx.show(&started, || started.launch.clone())
}

pub async fn fault(ctx: &Ctx, lane: &Id, reason: String) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let body = types::Reason { reason };
    ctx.answer(&call!(
        with(epoch, "run")?,
        report_fault,
        epoch.as_str(),
        lane.as_str(),
        &body
    )?)
}

pub async fn stall(ctx: &Ctx, lane: &Id, card: &Id, reason: String) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let body = types::StallBody {
        card: card.to_string(),
        reason,
    };
    ctx.answer(&call!(
        with(epoch, "run")?,
        report_stall,
        epoch.as_str(),
        lane.as_str(),
        &body
    )?)
}

pub async fn copy(ctx: &Ctx) -> Result<(), Error> {
    ctx.answer(&call!(with(ctx.epoch()?, "run")?, write_copy)?)
}

pub async fn board(ctx: &Ctx, archived: bool, all: bool) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let board = call!(with(epoch, "read")?, get_board, epoch.as_str(), Some(true))?;
    #[derive(serde::Serialize)]
    struct Live<'a> {
        #[serde(flatten)]
        board: &'a types::Board,
        #[serde(skip_serializing_if = "Option::is_none")]
        local_motorcade: Option<Motorcade>,
    }
    let ended = if archived {
        Some(archive::ended(epoch, all).await?)
    } else {
        None
    };
    let mut local_motorcade = Motorcade::read(epoch);
    if let Some(hold) = &mut local_motorcade {
        let mut ancestry = Ancestry::default();
        for line in &board.cards {
            ancestry.record(line);
        }
        let starts = board
            .cards
            .iter()
            .filter(|c| c.state == StateWord::Planned && !crate::line::person(&c.lane))
            .map(|c| (c.card.as_str(), c.lane.as_str()));
        hold.classify(&mut ancestry, starts, &mut Lookup::Board)
            .await;
    }
    let out = Live {
        board: &board,
        local_motorcade,
    };
    let live = || {
        let mut rows: Vec<String> = board
            .cards
            .iter()
            .map(|c| {
                let waits: Vec<&str> = c.waits_on.iter().map(|w| w.card.as_str()).collect();
                let mut text = format!("{} {} {}", c.card, c.lane, c.state);
                if let Some(word) = c.promise {
                    text.push_str(&format!(" kind={word}"));
                }
                if !waits.is_empty() {
                    text.push_str(&format!(" waits on {}", waits.join(" ")));
                }
                text.push_str(&behind(&c.stale));
                text.push_str(&crate::adjudicate::parking(&c.outside));
                if let Some(start) = out.local_motorcade.as_ref().and_then(|m| m.start(&c.card)) {
                    text.push_str(&format!(", {}", start.plain()));
                }
                text
            })
            .collect();
        rows.extend(
            board
                .unregistered
                .iter()
                .map(|file| format!("unregistered {}: {}", file.file, file.reason)),
        );
        let paused: Vec<&str> = board
            .lanes
            .iter()
            .filter(|l| l.paused)
            .map(|l| l.lane.as_str())
            .collect();
        rows.push(format!(
            "{} cards, {} lanes ({} paused{}), {} forces, {} preflight rejections",
            board.cards.len(),
            board.lanes.len(),
            paused.len(),
            match paused.is_empty() {
                true => String::new(),
                false => format!(": {}", paused.join(" ")),
            },
            board.forces,
            board.preflight_rejections
        ));
        rows.extend(board.lanes.iter().filter_map(|lane| {
            let total = lane.setup_releases.filter(|&total| total > 0)?;
            Some(format!("{}: {total} setup releases", lane.lane))
        }));
        if let Some(hold) = &out.local_motorcade {
            rows.push(hold.plain());
        }
        match crate::setup::Alert::for_epoch(epoch) {
            Ok(alerts) => rows.extend(alerts.iter().map(ToString::to_string)),
            Err(error) => eprintln!("cm board: cannot read local setup alerts: {error}"),
        }
        rows.join("\n")
    };
    let Some(ended) = ended else {
        return ctx.show(&out, live);
    };
    #[derive(serde::Serialize)]
    struct History<'a> {
        board: &'a Live<'a>,
        ended: &'a [types::EndedCard],
        left_out: u64,
    }
    let out = History {
        board: &out,
        ended: &ended.cards,
        left_out: ended.left_out,
    };
    ctx.show(&out, || archive::append(live(), &ended))
}

pub fn event_span(text: &str) -> Result<u64, String> {
    if let Some(count) = text.strip_suffix(['m', 'h', 'd'])
        && !count.is_empty()
        && count.bytes().all(|b| b.is_ascii_digit())
        && let seconds = crate::tokens::seconds(text)?
        && seconds > 0
    {
        return Ok(seconds as u64);
    }
    Err("give positive whole minutes, hours or days, such as 30m, 8h or 3d".into())
}

pub async fn events(
    ctx: &Ctx,
    since: Option<u64>,
    after: Option<u64>,
    lineage: Option<String>,
) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let read = with(epoch, "read")?;
    let cutoff = since.map(|span| crate::run::blocked::now().saturating_sub(span));
    let page = call!(
        read,
        list_events,
        epoch.as_str(),
        after,
        lineage.as_deref(),
        cutoff
    )?;
    ctx.show(&page, || {
        let mut rows: Vec<String> = page
            .entries
            .iter()
            .map(|e| {
                let mut row = format!("{} {} {} {}", e.seq, e.at, e.actor, e.verb);
                if let Some(id) = &e.session {
                    row.push_str(&format!(" session {id}"));
                }
                row
            })
            .collect();
        rows.push(format!("lineage {} ({})", page.lineage, page.page));
        rows.join("\n")
    })
}

async fn read_health() -> Result<types::Health, Error> {
    call!(api::client(None)?, get_health)
}

pub async fn health(ctx: &Ctx) -> Result<(), Error> {
    let health = read_health().await?;
    ctx.show(&health, || {
        let ago = |s: Option<u64>| s.map_or("never".to_owned(), |s| format!("{s}s ago"));
        format!(
            "cm-api {}, schema {}, oldest cm {}; runner polled {}, newest copy {}; open epochs: {}",
            health.version,
            health.schema,
            health.min_client,
            ago(health.runner_polled_ago),
            ago(health.copy_age),
            if health.open.is_empty() {
                "none".to_owned()
            } else {
                health.open.join(", ")
            }
        )
    })
}

pub async fn register_revision(
    ctx: &Ctx,
    kind: types::RecipeKind,
    id: &Id,
    file: &Path,
    at: &str,
    holder: Option<(Id, String)>,
) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let body = git::registered(file, at)?;
    let (client, claim) = match &holder {
        Some((lane, claim)) => (with(epoch, lane)?, Some(claim.as_str())),
        None => (with(epoch, "plan")?, None),
    };
    ctx.answer(&call!(
        client,
        register_revision,
        kind,
        id.as_str(),
        claim,
        &body
    )?)
}

pub async fn accept_revision(
    ctx: &Ctx,
    kind: types::RecipeKind,
    id: &Id,
    file: &Path,
    at: &str,
    replaces: Option<String>,
) -> Result<(), Error> {
    let body = git::registered(file, at)?;
    let accept = types::AcceptBody {
        commit: body.commit,
        hash: body.hash,
        replaces,
    };
    ctx.answer(&resend_accept(ctx.epoch()?, kind, id.as_str(), accept).await?)
}

#[derive(clap::Args)]
pub struct ForceArgs {
    #[arg(long)]
    card: Id,
    #[command(subcommand)]
    form: Force,
}

#[derive(clap::Subcommand)]
pub enum Force {
    /// End the card's open claim (reads the card's generation, submissions and lineage first).
    Release {
        #[arg(long)]
        reason: String,
    },
    /// Ship the card as it stands (reads the card's generation, submissions and lineage first).
    /// With --result replace, check for landed work and remove ship's queued entry
    /// with gh. Clearing a landing mark needs landing:clear:all in the plan slot.
    Ship {
        #[arg(long)]
        reason: String,
        #[arg(long, value_enum)]
        verdict: Option<Verdict>,
        #[arg(long, value_enum)]
        result: Option<Remedy>,
    },
    /// Cancel the card. Checks submitted pull requests and removes ship's queued
    /// entries after a landing refusal (read, admin, gh and landing:clear:all in plan for a clear).
    Cancel {
        #[arg(long)]
        reason: String,
        #[arg(long, value_enum)]
        dependents: Dependents,
    },
    /// Reset one of its counters to zero (reads the card's lineage first).
    Reset {
        #[arg(long, value_enum)]
        counter: Counter,
        #[arg(long)]
        reason: String,
    },
    /// Send a stopped card back to its builder for another round: counters at their cap go to
    /// zero and its open bug cards ship with `resume` (reads the card's generation, submissions
    /// and lineage first).
    Resume {
        #[arg(long)]
        reason: String,
    },
    /// Send a stopped card on as it stands: a resume, then its last submission goes in again at
    /// the same revision, with an accept supplied for each review that refused it. A ship gate
    /// or check that refused it runs again (reads the card's generation, submissions and
    /// lineage first).
    Continue {
        #[arg(long)]
        reason: String,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Verdict {
    Accept,
    Fix,
}

impl From<Verdict> for types::VerdictWord {
    fn from(v: Verdict) -> Self {
        match v {
            Verdict::Accept => Self::Accept,
            Verdict::Fix => Self::Fix,
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Remedy {
    Resume,
    Replace,
}

impl From<Remedy> for types::RemedyWord {
    fn from(r: Remedy) -> Self {
        match r {
            Remedy::Resume => Self::Resume,
            Remedy::Replace => Self::Replace,
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Counter {
    Attempts,
    Asks,
    Rounds,
    Conflicts,
    MergeFixes,
}

impl From<Counter> for types::CounterWord {
    fn from(c: Counter) -> Self {
        match c {
            Counter::Attempts => Self::Attempts,
            Counter::Asks => Self::Asks,
            Counter::Rounds => Self::Rounds,
            Counter::Conflicts => Self::Conflicts,
            Counter::MergeFixes => Self::MergeFixes,
        }
    }
}

pub async fn force(ctx: &Ctx, args: ForceArgs) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let card = &args.card;
    // Every force carries what its caller read of the card, so one read before a restore, or
    // a release or ship read before the card was claimed again or its claim submitted, is
    // stale and never applied.
    let seen = view(epoch, card).await?;
    let (lineage, generation, submissions) = (
        seen.lineage.clone(),
        seen.detail.generation,
        seen.detail.submissions,
    );
    let body = match args.form {
        Force::Release { reason } => types::ForceBody::Release(types::ForceBodyForceRelease {
            form: types::ForceBodyForceReleaseForm::Release,
            generation,
            lineage,
            reason,
            submissions,
        }),
        Force::Ship {
            reason,
            verdict,
            result,
        } => types::ForceBody::Ship(types::ForceBodyForceShip {
            form: types::ForceBodyForceShipForm::Ship,
            generation,
            lineage,
            reason,
            result: result.map(Into::into),
            submissions,
            verdict: verdict.map(Into::into),
        }),
        Force::Cancel { reason, dependents } => {
            types::ForceBody::Cancel(types::ForceBodyForceCancel {
                dependents: dependents.into(),
                form: types::ForceBodyForceCancelForm::Cancel,
                lineage,
                reason,
            })
        }
        Force::Reset { counter, reason } => types::ForceBody::Reset(types::ForceBodyForceReset {
            counter: counter.into(),
            form: types::ForceBodyForceResetForm::Reset,
            lineage,
            reason,
        }),
        Force::Resume { reason } => types::ForceBody::Resume(types::ForceBodyForceResume {
            form: types::ForceBodyForceResumeForm::Resume,
            generation,
            lineage,
            reason,
            submissions,
        }),
        Force::Continue { reason } => types::ForceBody::Continue(types::ForceBodyForceContinue {
            form: types::ForceBodyForceContinueForm::Continue,
            generation,
            lineage,
            reason,
            submissions,
        }),
    };
    let send = async || {
        call!(
            with(epoch, "admin")?,
            force_card,
            epoch.as_str(),
            card.as_str(),
            &body
        )
    };
    let written = match &body {
        types::ForceBody::Cancel(cancel) => {
            let mut views = vec![seen];
            if cancel.dependents == types::DependentsWord::Cancel {
                let read = with(epoch, "read")?;
                let board = call!(read, get_board, epoch.as_str(), None)?;
                for name in waiting_on(&board.cards, card.as_str()) {
                    views.push(call!(read, get_card, epoch.as_str(), &name)?);
                }
            }
            landing::guard(epoch, Action::Cancel(cancel.dependents), &views, send).await?
        }
        types::ForceBody::Ship(ship) if ship.result == Some(types::RemedyWord::Replace) => {
            let subject = seen.line.subject.as_deref().ok_or_else(|| {
                Error::Input(format!(
                    "Use replace on a bug card with a subject. {card} has none."
                ))
            })?;
            let work = landing::subject(epoch, subject).await?;
            landing::guard(epoch, Action::Replace, &[work], send).await?
        }
        _ => send().await?,
    };
    ctx.answer(&written)
}

/// Sent once, never again by cm itself: a restore sent again after work resumed would roll
/// that work back again.
pub async fn restore(ctx: &Ctx, copy: String, reason: Option<String>) -> Result<(), Error> {
    let body = types::RestoreBody {
        copy,
        reason: Reason::given(Flag::Reason, reason)?.into_text(),
    };
    ctx.answer(&call!(with(ctx.epoch()?, "admin")?, restore, &body)?)
}

#[derive(clap::Args)]
pub struct TaintArgs {
    #[arg(long)]
    reason: String,
    /// Every packet compiled from this template revision: `<template id>@<commit>`.
    #[arg(long, group = "selector")]
    template: Option<String>,
    /// Every packet this cm-api version compiled.
    #[arg(long, group = "selector")]
    api: Option<String>,
    /// One claim's packet, named by its card and generation:
    /// `<epoch>/<card>/<generation>/<lineage>/<packet sha256>`, the lineage as a view of the
    /// epoch showed it and the hash as the claim's reply or its packet's read gives it.
    #[arg(long, group = "selector")]
    claim: Option<String>,
    /// The open epoch whose fault card takes each touched claim of a closed epoch; needed
    /// when the fault touched one.
    #[arg(long)]
    receiving_epoch: Option<Id>,
}

fn selector(args: &TaintArgs) -> Result<types::SelectorBody, Error> {
    let bad = |why: &str| Error::Input(why.to_owned());
    match (&args.template, &args.api, &args.claim) {
        (Some(template), None, None) => {
            let (name, commit) = template
                .split_once('@')
                .ok_or(bad("--template is <id>@<commit>"))?;
            Ok(types::SelectorBody::Template(
                types::SelectorBodyByTemplate {
                    by: types::SelectorBodyByTemplateBy::Template,
                    commit: commit.to_owned(),
                    name: name.to_owned(),
                },
            ))
        }
        (None, Some(version), None) => Ok(types::SelectorBody::Api(types::SelectorBodyByApi {
            by: types::SelectorBodyByApiBy::Api,
            version: version.clone(),
        })),
        (None, None, Some(claim)) => {
            let form = "--claim is <epoch>/<card>/<generation>/<lineage>/<packet sha256>";
            let parts: Vec<&str> = claim.split('/').collect();
            let [epoch, card, generation, lineage, packet] = parts.as_slice() else {
                return Err(bad(form));
            };
            Ok(types::SelectorBody::Claim(types::SelectorBodyByClaim {
                by: types::SelectorBodyByClaimBy::Claim,
                card: (*card).to_owned(),
                epoch: (*epoch).to_owned(),
                generation: generation.parse().map_err(|_| bad(form))?,
                lineage: (*lineage).to_owned(),
                packet: (*packet).to_owned(),
            }))
        }
        _ => Err(bad("give one of --template, --api and --claim")),
    }
}

pub async fn taint(ctx: &Ctx, args: TaintArgs) -> Result<(), Error> {
    let body = types::PacketFaultBody {
        selector: selector(&args)?,
        reason: args.reason,
        receiving_epoch: args.receiving_epoch.map(|e| e.to_string()),
    };
    let reported = call!(with(ctx.epoch()?, "admin")?, report_packet_fault, &body)?;
    ctx.show(&reported, || {
        format!(
            "{}{}: {} claims touched",
            reported.bugs.join(" "),
            match reported.repeated {
                true => " (reported before)",
                false => "",
            },
            reported.claims.len()
        )
    })
}

pub async fn tainted(ctx: &Ctx, bug: Option<String>, of: Option<Id>) -> Result<(), Error> {
    let read = with(ctx.epoch()?, "read")?;
    let tainted = call!(
        read,
        list_tainted,
        bug.as_deref(),
        of.as_ref().map(Id::as_str)
    )?;
    ctx.show(&tainted, || {
        let rows: Vec<String> = tainted
            .claims
            .iter()
            .map(|c| {
                let (epoch, card, generation, bug, held) = match c {
                    types::TaintedClaim::OpenClaim(c) => {
                        (&c.epoch, &c.card, c.generation, &c.bug, "open".to_owned())
                    }
                    types::TaintedClaim::ClosedClaim(c) => {
                        (&c.epoch, &c.card, c.generation, &c.bug, "closed".to_owned())
                    }
                    types::TaintedClaim::ReportedClaim(c) => (
                        &c.epoch,
                        &c.card,
                        c.generation,
                        &c.bug,
                        match c.submission {
                            Some(n) => format!("reported {} {n}", c.verb),
                            None => format!("reported {}", c.verb),
                        },
                    ),
                };
                format!("{epoch}/{card}/{generation} {held} (bug {bug})")
            })
            .collect();
        match rows.is_empty() {
            true => "no touched claims".to_owned(),
            false => rows.join("\n"),
        }
    })
}
