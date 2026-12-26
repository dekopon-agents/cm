use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use toml::Spanned;

use crate::error::Error;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Suite {
    pub workspace: Spanned<String>,
    pub channel: Spanned<String>,
    pub bot: Spanned<String>,
    pub who: BTreeMap<String, Person>,
    pub cases: Spanned<Vec<Case>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Person {
    pub session: Spanned<String>,
    pub folder: Spanned<PathBuf>,
    pub user: Spanned<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Case {
    pub name: Spanned<String>,
    pub limit_seconds: Spanned<u32>,
    pub say: Spanned<Vec<Step>>,
    pub check: Check,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Step {
    pub who: Spanned<String>,
    pub text: Spanned<String>,
    #[serde(default)]
    pub mention: bool,
    pub when: Option<Spanned<When>>,
    file: Option<Spanned<PathBuf>>,
    #[serde(skip)]
    pub upload: Option<Upload>,
}

#[derive(Serialize)]
pub(super) struct Upload {
    name: String,
    data: String,
}

#[derive(Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub(super) enum When {
    Now,
    Begun,
    Answered,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Check {
    #[serde(default)]
    pub contains: Vec<Spanned<String>>,
    #[serde(default)]
    pub excludes: Vec<Spanned<String>>,
    pub min: Option<Spanned<usize>>,
    pub max: Option<Spanned<usize>>,
    pub file_suffix: Option<Spanned<String>>,
    #[serde(default)]
    pub no_deletions: bool,
}

impl Check {
    pub fn minimum(&self) -> usize {
        self.min.as_ref().map_or(1, |n| *n.get_ref())
    }
}

fn line(source: &str, pos: usize) -> usize {
    source.bytes().take(pos).filter(|b| *b == b'\n').count() + 1
}

impl Suite {
    pub fn read(path: &Path) -> Result<Self, Error> {
        let source = fs::read_to_string(path)
            .map_err(|e| Error::Input(format!("{}: {e}", path.display())))?;
        let mut suite: Self = toml::from_str(&source).map_err(|e| {
            let at = line(&source, e.span().map_or(0, |span| span.start));
            Error::Input(format!("{} line {at}: {}", path.display(), e.message()))
        })?;
        let base = path.parent().unwrap_or(Path::new("."));
        let mut problems = Vec::new();
        let mut problem = |pos, why: &str| {
            problems.push(format!(
                "{} line {}: {why}",
                path.display(),
                line(&source, pos)
            ));
        };
        let id = |s: &str, prefixes: &[char]| {
            s.len() > 1 && s.starts_with(prefixes) && s.bytes().all(|b| b.is_ascii_alphanumeric())
        };
        if !id(suite.workspace.get_ref(), &['T']) {
            problem(suite.workspace.span().start, "expected a workspace ID");
        }
        if !id(suite.channel.get_ref(), &['C', 'G']) {
            problem(suite.channel.span().start, "expected a channel ID");
        }
        if !id(suite.bot.get_ref(), &['U', 'W']) {
            problem(suite.bot.span().start, "expected the bot's user ID");
        }
        for person in suite.who.values_mut() {
            if !id(person.user.get_ref(), &['U', 'W']) || person.user == suite.bot {
                problem(
                    person.user.span().start,
                    "expected a user ID distinct from the bot",
                );
            }
            if person.session.get_ref().trim().is_empty() {
                problem(person.session.span().start, "name a playwright-cli session");
            }
            let folder = base.join(person.folder.get_ref());
            if person.folder.get_ref().as_os_str().is_empty() || !folder.is_dir() {
                problem(
                    person.folder.span().start,
                    "expected the session's working directory",
                );
            }
            *person.folder.get_mut() = folder;
        }
        if suite.cases.get_ref().is_empty() {
            problem(suite.cases.span().start, "provide at least one case");
        }
        let mut names = HashSet::new();
        for case in suite.cases.get_mut() {
            let name = case.name.get_ref();
            if name.trim().is_empty() || name.contains(char::is_control) || !names.insert(name) {
                problem(
                    case.name.span().start,
                    "give each case a unique, single-line name",
                );
            }
            if *case.limit_seconds.get_ref() == 0 {
                problem(
                    case.limit_seconds.span().start,
                    "limit_seconds must be positive",
                );
            }
            let check = &case.check;
            if let Some(max) = &check.max {
                if *max.get_ref() < check.minimum() {
                    problem(max.span().start, "max is below min (default 1)");
                }
                if *max.get_ref() == 0
                    && (!check.contains.is_empty() || check.file_suffix.is_some())
                {
                    problem(
                        max.span().start,
                        "max must allow a bot message for required text or files",
                    );
                }
            }
            for word in check
                .contains
                .iter()
                .chain(&check.excludes)
                .chain(&check.file_suffix)
            {
                if word.get_ref().is_empty() {
                    problem(word.span().start, "expected a nonempty string");
                }
            }
            for word in &check.contains {
                if check
                    .excludes
                    .iter()
                    .any(|bad| word.get_ref().contains(bad.get_ref()))
                {
                    problem(word.span().start, "text is both required and forbidden");
                }
            }
            if case.say.get_ref().is_empty() {
                problem(case.say.span().start, "provide at least one say step");
            }
            for (i, step) in case.say.get_mut().iter_mut().enumerate() {
                if i == 0
                    && let Some(when) = &step.when
                    && *when.get_ref() != When::Now
                {
                    problem(when.span().start, "the first step must use when = 'now'");
                }
                if !suite.who.contains_key(step.who.get_ref()) {
                    problem(
                        step.who.span().start,
                        "unknown speaker, add a [who.NAME] table",
                    );
                }
                if step.text.get_ref().trim().is_empty() {
                    problem(step.text.span().start, "provide text to send");
                }
                // Read every file before opening any conversation.
                if let Some(file) = &step.file {
                    let path = base.join(file.get_ref());
                    match fs::read(&path) {
                        Ok(data) => {
                            step.upload = Some(Upload {
                                name: path
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .into_owned(),
                                data: STANDARD.encode(data),
                            })
                        }
                        Err(e) => problem(file.span().start, &format!("{}: {e}", path.display())),
                    }
                }
            }
        }
        if problems.is_empty() {
            Ok(suite)
        } else {
            Err(Error::Input(problems.join("\n")))
        }
    }
}
