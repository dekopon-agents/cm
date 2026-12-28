//! Resolve each checkout once and report the confirmed prefix on a refusal.
use std::collections::{BTreeMap, btree_map::Entry};
use std::path::PathBuf;

use super::{call, header::read_header, with};
use crate::api::types::FileBody;
use crate::id::Id;
use crate::{Ctx, Error, api, git};

#[derive(Clone, Copy)]
pub(super) enum Resource {
    Idea,
    Study,
}

impl Resource {
    pub(super) async fn register(
        self,
        ctx: &Ctx,
        files: Vec<PathBuf>,
        given: Option<Id>,
        at: &str,
    ) -> Result<(), Error> {
        if given.is_some() && files.len() != 1 {
            let flag = match self {
                Self::Idea => "--idea",
                Self::Study => "--study",
            };
            return Err(Error::Input(format!("{flag} takes a single file")));
        }
        let mut problems = Vec::new();
        let batch = read_files(files, at, given, &mut problems)?;
        let order = match self {
            Self::Idea => registration_order(&batch, &mut problems),
            Self::Study => batch.iter().collect(),
        };
        if !problems.is_empty() {
            return Err(Error::Input(problems.join("\n")));
        }
        send(self, ctx, order).await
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

async fn send(resource: Resource, ctx: &Ctx, batch: Vec<&Revision>) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let mut answers = Vec::new();
    for (i, revision) in batch.iter().enumerate() {
        let result = async {
            let plan = with(epoch, "plan")?;
            match resource {
                Resource::Idea => call!(plan, register_idea, revision.id.as_str(), &revision.body),
                Resource::Study => {
                    call!(plan, register_study, revision.id.as_str(), &revision.body)
                }
            }
        }
        .await;
        match result {
            Ok(answer) => answers.push(answer),
            Err(why) => {
                return Err(Error::Registration {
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
