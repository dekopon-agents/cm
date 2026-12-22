//! Register the files held by a published commit, and read ideas across all epochs.

use std::collections::{BTreeMap, btree_map::Entry};
use std::path::PathBuf;

use super::{call, neighbours::read_header, with};
use crate::api::types::{FileBody, IdeaLine, IdeaView, MaturityView, MaturityWord, StateWord};
use crate::error::Error;
use crate::git;
use crate::id::Id;
use crate::{Ctx, api};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Register files at a commit on origin/main, targets before dependents (plan).
    Register {
        /// Override the header id for a single file. The API checks that they match.
        #[arg(long)]
        idea: Option<Id>,
        /// Register a single file.
        #[arg(long, conflicts_with = "files")]
        file: Option<PathBuf>,
        #[arg(long)]
        at: String,
        /// Files use the id in their TOML header. Register depends_on and into targets first.
        #[arg(required_unless_present = "file", value_name = "FILE")]
        files: Vec<PathBuf>,
    },
    /// List ideas with their live card counts (read).
    List {
        #[arg(long, value_enum)]
        maturity: Option<MaturityWord>,
        /// Keep only ideas with no planned, working or submitted card.
        #[arg(long)]
        without_live_card: bool,
    },
    /// Show one idea, its revisions and its cards in every epoch (read).
    Show { idea: Id },
    /// Print the standing page as Markdown (read).
    Standing,
}

pub async fn run(ctx: &Ctx, command: Command) -> Result<(), Error> {
    match command {
        Command::Register {
            idea,
            file,
            at,
            mut files,
        } => {
            files.extend(file);
            if idea.is_some() && files.len() != 1 {
                return Err(Error::Input("--idea takes a single file".to_owned()));
            }
            let mut problems = Vec::new();
            let batch = read_files(files, &at, idea, &mut problems)?;
            let order = registration_order(&batch, &mut problems);
            if !problems.is_empty() {
                return Err(Error::Input(problems.join("\n")));
            }
            register(ctx, order).await
        }
        Command::List {
            maturity,
            without_live_card,
        } => {
            let read = with(ctx.epoch()?, "read")?;
            let mut answer = call!(read, list_ideas, maturity)?;
            if without_live_card {
                answer.ideas.retain(|line| live(line) == 0);
            }
            if answer.ideas.is_empty() && !ctx.json {
                return Ok(());
            }
            ctx.show(&answer, || {
                answer
                    .ideas
                    .iter()
                    .map(list_line)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }
        Command::Show { idea } => {
            let read = with(ctx.epoch()?, "read")?;
            let view = call!(read, get_idea, idea.as_str())?;
            ctx.show(&view, || show(&view))
        }
        Command::Standing => {
            let read = with(ctx.epoch()?, "read")?;
            let answer = call!(read, list_ideas, None)?;
            ctx.show(&answer, || standing(&answer.ideas))
        }
    }
}

/// Read only what determines the request path and order. The API checks the full record.
#[derive(serde::Deserialize)]
struct Header {
    id: Id,
    #[serde(default)]
    depends_on: Vec<String>,
    into: Option<String>,
}

struct Revision {
    id: Id,
    body: FileBody,
    targets: Vec<String>,
}

fn read_files(
    files: Vec<PathBuf>,
    at: &str,
    given: Option<Id>,
    problems: &mut Vec<String>,
) -> Result<Vec<Revision>, Error> {
    let mut commits = BTreeMap::new();
    let mut revisions = Vec::new();
    for file in files {
        // Fetch and resolve even a moving name like HEAD just once per checkout.
        let (root, path) = git::locate(&file)?;
        let commit = match commits.entry(root.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(git::published(&root, at)?),
        };
        let body = git::revision(&root, &path, commit)?;
        let (id, targets) = match &given {
            Some(id) => (id.clone(), Vec::new()),
            None => match read_header::<Header>(&body.text) {
                Ok(mut header) => {
                    header.depends_on.extend(header.into);
                    (header.id, header.depends_on)
                }
                Err(error) => {
                    problems.push(format!("{path}: {error}"));
                    continue;
                }
            },
        };
        revisions.push(Revision { id, body, targets });
    }
    Ok(revisions)
}

/// Visit the arguments in order, finishing each local target before the idea naming it.
/// A target outside this batch is the store's to look up.
fn registration_order<'a>(batch: &'a [Revision], problems: &mut Vec<String>) -> Vec<&'a Revision> {
    let mut index = BTreeMap::new();
    for (i, revision) in batch.iter().enumerate() {
        if let Some(previous) = index.insert(revision.id.as_str().to_ascii_lowercase(), i) {
            problems.push(format!(
                "{} and {} both name {}",
                batch[previous].body.path, revision.body.path, revision.id
            ));
        }
    }
    let mut order = Vec::new();
    let mut done = vec![false; batch.len()];
    let mut path = Vec::new();
    for i in 0..batch.len() {
        if done[i] {
            continue;
        }
        path.push((i, batch[i].targets.iter()));
        while let Some((current, targets)) = path.last_mut() {
            let Some(target) = targets.next() else {
                done[*current] = true;
                order.push(&batch[*current]);
                path.pop();
                continue;
            };
            let Some(&next) = index.get(&target.to_ascii_lowercase()) else {
                continue;
            };
            if done[next] {
                continue;
            }
            if let Some(start) = path.iter().position(|(j, _)| *j == next) {
                let mut cycle: Vec<_> = path[start..]
                    .iter()
                    .map(|(j, _)| batch[*j].id.as_str())
                    .collect();
                cycle.push(batch[next].id.as_str());
                problems.push(format!("idea cycle: {}", cycle.join(" -> ")));
            } else {
                path.push((next, batch[next].targets.iter()));
            }
        }
    }
    order
}

async fn register(ctx: &Ctx, batch: Vec<&Revision>) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let mut answers = Vec::new();
    for (i, revision) in batch.iter().enumerate() {
        let result = async {
            let plan = with(epoch, "plan")?;
            call!(plan, register_idea, revision.id.as_str(), &revision.body)
        }
        .await;
        match result {
            Ok(answer) => answers.push(answer),
            Err(why) => {
                return Err(Error::IdeaRegistration {
                    path: revision.body.path.clone(),
                    registered: batch[..i].iter().map(|r| r.id.to_string()).collect(),
                    why: Box::new(why),
                });
            }
        }
    }
    if ctx.json && answers.len() > 1 {
        return ctx.answer(&serde_json::json!({"registered": answers}));
    }
    for answer in answers {
        ctx.answer(&answer)?;
    }
    Ok(())
}

fn live(line: &IdeaLine) -> usize {
    line.cards
        .iter()
        .filter(|card| match card.state {
            StateWord::Planned | StateWord::Working | StateWord::Submitted => true,
            StateWord::Shipped | StateWord::Cancelled => false,
        })
        .count()
}

fn kind(maturity: &MaturityView) -> MaturityWord {
    match maturity {
        MaturityView::BuildIdea(_) => MaturityWord::Build,
        MaturityView::WaitingIdea(_) => MaturityWord::Waiting,
        MaturityView::CapturedIdea(_) => MaturityWord::Captured,
        MaturityView::FinishedIdea(_) => MaturityWord::Finished,
        MaturityView::FoldedIdea(_) => MaturityWord::Folded,
        MaturityView::DroppedIdea(_) => MaturityWord::Dropped,
    }
}

fn list_line(line: &IdeaLine) -> String {
    let maturity = line
        .maturity
        .as_ref()
        .map_or_else(|| "-".to_owned(), |m| kind(m).to_string());
    let title = line
        .title
        .as_deref()
        .unwrap_or("-")
        .replace(['\n', '\r'], " ");
    format!("{} {maturity} {title} ({} live)", line.idea, live(line))
}

fn show(view: &IdeaView) -> String {
    let line = &view.line;
    let mut rows = vec![
        list_line(line),
        format!("summary: {}", line.summary.as_deref().unwrap_or("-")),
    ];
    match &line.maturity {
        Some(MaturityView::WaitingIdea(m)) => rows.push(format!("waits_for: {}", m.waits_for)),
        Some(MaturityView::FoldedIdea(m)) => rows.push(format!("into: {}", m.into)),
        Some(MaturityView::DroppedIdea(m)) => rows.push(format!("reason: {}", m.reason)),
        _ => {}
    }
    rows.push("revisions:".to_owned());
    for revision in &view.revisions {
        let by = revision.by.as_deref().unwrap_or("-");
        let at = revision.at.map_or_else(|| "-".to_owned(), crate::line::utc);
        rows.push(format!(
            "  {} {} by {by} at {at}",
            revision.commit, revision.path
        ));
    }
    rows.push("cards:".to_owned());
    for card in &line.cards {
        rows.push(format!("  {}/{} {}", card.epoch, card.card, card.state));
    }
    rows.join("\n")
}

fn number(id: &str) -> &str {
    id.strip_prefix("IDEA-").unwrap_or(id)
}

fn cell(text: &str) -> String {
    text.replace(['\n', '\r'], " ").replace('|', "\\|")
}

fn standing(ideas: &[IdeaLine]) -> String {
    let mut rows = vec!["Generated by `cm idea standing`. Do not edit by hand.".to_owned()];
    let mut sections = BTreeMap::<_, Vec<_>>::new();
    for line in ideas {
        let (Some(maturity), Some(summary)) = (&line.maturity, &line.summary) else {
            eprintln!(
                "cm idea standing: omitted {} without a checked header",
                line.idea
            );
            continue;
        };
        let file = line
            .newest
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&line.newest.path);
        // A table delimiter or a space in the basename must stay inside the link.
        const ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
            .remove(b'-')
            .remove(b'.')
            .remove(b'_')
            .remove(b'~');
        let file = percent_encoding::utf8_percent_encode(file, ESCAPE);
        let mut link = format!("[{}]({file})", number(&line.idea));
        let mut text = cell(summary);
        match maturity {
            MaturityView::FoldedIdea(m) => link.push_str(&format!(" → {}", number(&m.into))),
            MaturityView::WaitingIdea(m) => text.push_str(&format!(" — {}", cell(&m.waits_for))),
            MaturityView::DroppedIdea(m) => text.push_str(&format!(" — {}", cell(&m.reason))),
            _ => {}
        }
        sections
            .entry(kind(maturity))
            .or_default()
            .push((&line.idea, format!("| {link} | {text} |")));
    }
    use MaturityWord::*;
    for maturity in [Build, Waiting, Captured, Finished, Folded, Dropped] {
        let mut section = sections.remove(&maturity).unwrap_or_default();
        section.sort_by_key(|(id, _)| *id);
        rows.push(format!("\n## {maturity} ({})\n", section.len()));
        rows.push("| Idea | Summary |".to_owned());
        rows.push("| --- | --- |".to_owned());
        rows.extend(section.into_iter().map(|(_, row)| row));
    }
    rows.join("\n")
}
