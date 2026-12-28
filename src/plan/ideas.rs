//! Register the files held by a published commit, and read ideas across all epochs.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::{call, registration::Resource, with};
use crate::api::types::{IdeaLine, IdeaView, MaturityView, MaturityWord, StateWord};
use crate::error::Error;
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
            Resource::Idea.register(ctx, files, idea, &at).await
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
