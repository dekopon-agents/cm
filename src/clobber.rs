//! A scan records which later commits rewrote landed cards. A judge reads one
//! candidate, checks its evidence, and writes once. Only list shows previous
//! judgments. A correction is a separate admin write.

mod diff;
mod epochs;
mod scan;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::Ctx;
use crate::adjudicate::why::{self, Checkout, Problem};
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, view, with};
use crate::spawn::Class;
use crate::tokens;
use crate::worktree;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Find the later commits that rewrote landed cards, and record each pair (read, run).
    ///
    /// Reads every shipped card of every epoch with a read token, using --epoch's, and
    /// walks the first-parent commits of the repository's default branch for 30 days after
    /// each card's merge. A pair is recorded when the commit rewrote at least 10% of the
    /// card's lines and at least 10, or reverts it, and is not on the card's own line.
    /// Blank and bracket-only lines, moves, changes of whitespace alone and ignored paths
    /// (lockfiles, snapshots) don't count. It needs each epoch's run token to record, and gh
    /// for cards shipped by force and for the pull requests of commits no card made. It spends no
    /// model tokens, only Git: seconds on a small repository, minutes on one with hundreds of
    /// commits in the window. The first run clones the repository into the state folder.
    #[command(after_help = r#"Example:
  cm clobber scan --repo owner/project --dry-run

settings.toml, all optional:
  [clobber]
  window_days = 30
  min_share = 10   # percent of the card's lines
  min_lines = 10
  [clobber.ignore] # a path, a folder ending in /, or * and an ending
  "owner/project" = ["openapi/api.json", "vendor/", "*.gen.rs"]"#)]
    Scan(scan::Args),
    /// List candidates and their current verdicts (read).
    List {
        #[arg(long)]
        unjudged: bool,
    },
    /// Print one candidate's evidence and its SHA-256 (read).
    Packet(Source),
    /// Check a why against Git and a fresh packet, then send it once (read and label).
    Judge {
        #[command(flatten)]
        source: Source,
        /// The judge's TOML, including candidate, verdict, code or kind, packet and evidence.
        #[arg(long, value_name = "FILE")]
        why: PathBuf,
        /// Model that wrote the why. Defaults to CM_MODEL.
        #[arg(long)]
        model: Option<String>,
        /// Revision of the skill used. Defaults to CM_SKILL_REVISION.
        #[arg(long)]
        skill_revision: Option<String>,
    },
    /// Override a verdict, preserving the owner's words (admin).
    Correct {
        #[arg(long)]
        id: u64,
        /// clobber (give --code) or not-clobber (give --kind).
        #[arg(long)]
        verdict: types::VerdictName,
        #[arg(long)]
        code: Option<types::ClobberCode>,
        #[arg(long)]
        kind: Option<types::NotClobberKind>,
        #[arg(long)]
        reason: String,
    },
}

#[derive(clap::Args)]
pub struct Source {
    #[arg(long)]
    id: u64,
    /// Cards folder containing <epoch>/<card>.md. Defaults to CM_CARDS_DIR or ".".
    #[arg(long, value_name = "FOLDER")]
    cards: Option<PathBuf>,
    /// Checkout of the candidate repository or a cited repository. Repeat as needed.
    /// Defaults to the current checkout for its origin.
    #[arg(long, value_name = "OWNER/NAME=FOLDER")]
    checkout: Vec<Checkout>,
    /// Runner settings holding [clobber.ignore], as the scan read them. Defaults to the
    /// user's cm config or settings.toml beside it.
    #[arg(long, value_name = "FILE")]
    settings: Option<PathBuf>,
}

/// `[clobber]` in the runner's settings.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    window_days: u32,
    /// In percent.
    min_share: u32,
    min_lines: u64,
    /// By repository, beside [`IGNORED`].
    ignore: BTreeMap<String, Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            window_days: 30,
            min_share: 10,
            min_lines: 10,
            ignore: BTreeMap::new(),
        }
    }
}

/// Lockfiles and snapshots, in every repository.
const IGNORED: [&str; 3] = ["*.lock", "*.snap", "*package-lock.json"];

impl Settings {
    /// What would silently match nothing.
    pub(crate) fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.min_share > 100 {
            problems.push("clobber.min_share is a percentage, at most 100".to_owned());
        }
        for (repo, patterns) in &self.ignore {
            for pattern in patterns {
                if pattern.is_empty() || pattern.rfind('*').is_some_and(|at| at > 0) {
                    problems.push(format!(
                        "clobber.ignore {repo:?}: {pattern:?} must be a path, a folder ending in / or * and an ending"
                    ));
                }
            }
        }
        problems
    }

    fn ignored(&self, repo: &str) -> Ignored {
        let own = self.ignore.iter().filter(|(name, _)| same(name, repo));
        let own = own.flat_map(|(_, patterns)| patterns.iter().cloned());
        Ignored(IGNORED.map(str::to_owned).into_iter().chain(own).collect())
    }
}

/// The paths of one repository whose lines never count.
struct Ignored(Vec<String>);

impl Ignored {
    fn path(&self, path: &str) -> bool {
        self.0
            .iter()
            .any(|pattern| match pattern.strip_prefix('*') {
                Some(ending) => path.ends_with(ending),
                None if pattern.ends_with('/') => path.starts_with(pattern),
                None => path == pattern,
            })
    }
}

#[derive(Default)]
struct Loaded {
    settings: Settings,
    /// By lowercase repository.
    origins: BTreeMap<String, String>,
}

/// The settings file given, or the user's when there is one.
fn load(ctx: &Ctx, given: Option<&Path>) -> Result<Loaded, Error> {
    let path = match given {
        Some(path) => path.to_owned(),
        None => {
            let path = ctx.config()?.settings()?;
            if !path.try_exists().map_err(|e| Error::io(&path, e))? {
                return Ok(Loaded::default());
            }
            path
        }
    };
    let (settings, origins) = crate::run::clobbers(&path)?;
    Ok(Loaded { settings, origins })
}

/// The epoch the later card shipped in: ids repeat across epochs, and a scan reads them all.
/// A card shipped by force has no merge commit in cm, so it is taken only when no epoch's
/// shipped as `commit`.
async fn shipped_in(epoch: &Id, card: &Id, commit: &str) -> Result<(Id, types::CardView), Error> {
    use types::{Problem, ProblemPlainCode};
    let others = tokens::readable()?.into_iter().filter(|e| e != epoch);
    let mut forced = None;
    for name in std::iter::once(epoch.clone()).chain(others) {
        let seen = call!(with(epoch, "read")?, get_card, name.as_str(), card.as_str());
        match seen {
            Ok(view) if view.line.state == types::StateWord::Shipped => {
                match view.merge_commit.as_deref() {
                    Some(at) if at == commit => return Ok((name, view)),
                    Some(_) => {}
                    None => forced = forced.or(Some((name, view))),
                }
            }
            Ok(_) => {}
            Err(Error::Refused(Problem::Plain(p)))
                if matches!(
                    p.code,
                    ProblemPlainCode::NoSuchCard | ProblemPlainCode::NoSuchEpoch
                ) => {}
            Err(why) => return Err(why),
        }
    }
    forced.ok_or_else(|| {
        Error::Input(format!(
            "no epoch with a read token has a card {card} shipped as {commit}"
        ))
    })
}

async fn list(epoch: &Id, unjudged: bool) -> Result<types::Clobbers, Error> {
    let state = unjudged.then_some(types::ClobberState::Unjudged);
    call!(
        with(epoch, "read")?,
        list_clobbers,
        epoch.as_str(),
        None,
        state
    )
}

impl Command {
    pub async fn run(self, ctx: &Ctx) -> Result<(), Error> {
        let epoch = ctx.epoch()?;
        match self {
            Self::Scan(args) => scan::run(args, ctx).await,
            Self::List { unjudged } => {
                let listed = list(epoch, unjudged).await?;
                ctx.show(&listed, || {
                    listed
                        .candidates
                        .iter()
                        .map(|r| {
                            let c = &r.candidate;
                            let verdict = match &r.verdict {
                                None => "unjudged".to_owned(),
                                Some(v) => {
                                    let detail = v
                                        .code
                                        .map(|code| code.to_string())
                                        .or_else(|| v.kind.map(|kind| kind.to_string()))
                                        .unwrap_or_default();
                                    format!("{} {detail}", v.verdict)
                                }
                            };
                            format!(
                                "{} {} {} {} {} {verdict}",
                                r.id, c.repo, c.card, c.clobbering_commit, c.extent
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
            }
            Self::Packet(source) => {
                let built = source.build(ctx, epoch).await?;
                ctx.show(&built, || format!("{}sha256 {}", built.packet, built.hash))
            }
            Self::Judge {
                source,
                why,
                model,
                skill_revision,
            } => {
                let text = std::fs::read_to_string(&why).map_err(|e| Error::io(&why, e))?;
                let read = source.check(epoch, &text)?;
                let body = types::JudgeBody {
                    why: text,
                    model: provenance(model, "CM_MODEL", "--model")?,
                    skill_revision: provenance(
                        skill_revision,
                        "CM_SKILL_REVISION",
                        "--skill-revision",
                    )?,
                };
                let built = source.build(ctx, epoch).await?;
                if !read.eq_ignore_ascii_case(&built.hash) {
                    return Err(Error::Why(vec![Problem::PacketChanged {
                        read,
                        now: built.hash,
                    }]));
                }
                ctx.answer(&call!(
                    with(epoch, "label")?,
                    judge_clobber,
                    epoch.as_str(),
                    source.id,
                    &body
                )?)
            }
            Self::Correct {
                id,
                verdict,
                code,
                kind,
                reason,
            } => {
                use types::VerdictName::*;
                let body = match (verdict, code, kind) {
                    (Clobber, Some(code), None) => {
                        types::CorrectionBody::Clobber(types::CorrectionBodyCorrectClobber {
                            verdict: types::CorrectionBodyCorrectClobberVerdict::Clobber,
                            code,
                            reason,
                        })
                    }
                    (NotClobber, None, Some(kind)) => {
                        types::CorrectionBody::Other(types::CorrectionBodyCorrectOther {
                            verdict: types::CorrectionBodyCorrectOtherVerdict::NotClobber,
                            kind,
                            reason,
                        })
                    }
                    (Clobber, ..) => {
                        return Err(Error::Input(
                            "clobber needs --code and forbids --kind".into(),
                        ));
                    }
                    (NotClobber, ..) => {
                        return Err(Error::Input(
                            "not-clobber needs --kind and forbids --code".into(),
                        ));
                    }
                };
                ctx.answer(&call!(
                    with(epoch, "admin")?,
                    correct_clobber,
                    epoch.as_str(),
                    id,
                    &body
                )?)
            }
        }
    }
}

fn provenance(value: Option<String>, env: &str, flag: &str) -> Result<String, Error> {
    let value = match value {
        Some(value) => value,
        None => std::env::var(env)
            .map_err(|e| Error::Input(format!("give {flag} or set {env}: {e}")))?,
    };
    if value.trim().is_empty() {
        return Err(Error::Input(format!("{flag} or {env} cannot be blank")));
    }
    Ok(value)
}

#[derive(serde::Serialize)]
struct Built {
    packet: String,
    hash: String,
}

impl Source {
    fn check(&self, epoch: &Id, text: &str) -> Result<String, Error> {
        let table: toml::Table = toml::from_str(text)
            .map_err(|e| Error::Why(vec![Problem::NotToml(e.message().to_owned())]))?;
        let mut problems = Vec::new();
        why::evidence(&table, Path::new("."), &self.checkout, &mut problems);
        let at = table.get("candidate").and_then(toml::Value::as_table);
        let named = at.and_then(|t| t.get("epoch")?.as_str());
        let id = at
            .and_then(|t| t.get("id")?.as_integer())
            .and_then(|n| u64::try_from(n).ok());
        if !named.is_some_and(|name| same(name, epoch.as_str())) || id != Some(self.id) {
            problems.push(Problem::WrongCandidate {
                epoch: epoch.to_string(),
                id: self.id,
            });
        }
        let read = table
            .get("packet")
            .and_then(toml::Value::as_str)
            .unwrap_or_default();
        if read.len() != 64 || !read.bytes().all(|b| b.is_ascii_hexdigit()) {
            problems.push(Problem::MissingPacket);
        }
        if problems.is_empty() {
            Ok(read.to_owned())
        } else {
            Err(Error::Why(problems))
        }
    }

    async fn build(&self, ctx: &Ctx, epoch: &Id) -> Result<Built, Error> {
        let settings = load(ctx, self.settings.as_deref())?.settings;
        let record = list(epoch, false)
            .await?
            .candidates
            .into_iter()
            .find(|r| r.id == self.id && same(&r.epoch, epoch.as_str()))
            .ok_or_else(|| Error::Input(format!("no candidate {} in {epoch}", self.id)))?;
        let c = record.candidate;
        let root = why::folder(Some(&c.repo), &c.repo, Path::new("."), &self.checkout)
            .map_err(|p| Error::Input(p.to_string()))?;
        let cards = self
            .cards
            .clone()
            .or_else(|| std::env::var_os("CM_CARDS_DIR").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));
        let candidate = serde_json::to_string(&c).map_err(|e| Error::Input(e.to_string()))?;
        let mut packet = format!(
            "# Candidate {} in {}\n\n{candidate}\n",
            self.id, record.epoch
        );
        let card = c.card.parse::<Id>().map_err(Error::Input)?;
        let own = record.epoch.parse::<Id>().map_err(Error::Input)?;
        let mut shown = vec![(own, view(epoch, &card).await?, card)];
        if let Some(later) = &c.clobbering_card {
            let later = later.parse::<Id>().map_err(Error::Input)?;
            let (at, seen) = shipped_in(epoch, &later, &c.clobbering_commit).await?;
            shown.push((at, seen, later));
        }
        for (at, seen, id) in shown {
            // Only the cards folder needs to exist in the working tree. The
            // epoch folder and files may have disappeared since the pin.
            let (ledger, folder) = git::locate(&cards.join(at.as_str()))?;
            let types::RoleView::WorkView(work) = seen.detail.role else {
                return Err(Error::Input(format!("{id} has no work card file")));
            };
            let path = format!("{folder}/{id}.md");
            let (_, file) = git::pinned(&ledger, &work.file, vec![path])?;
            packet.push_str(&format!(
                "\n## Card {} at {}\n\n{}\n",
                id, file.commit, file.text
            ));
        }
        packet.push_str(&diff::render(&root, &c, &settings.ignored(&c.repo))?);
        if let Some(pr) = &c.pr {
            #[derive(serde::Deserialize, serde::Serialize)]
            struct Pull {
                body: String,
            }
            let reply = worktree::gh(&root, Class::Network, &["pr", "view", pr, "--json", "body"])?;
            let pull: Pull = crate::strict::subset(reply.as_bytes()).map_err(|e| Error::Tool {
                command: "gh pr view".into(),
                why: e.to_string(),
            })?;
            packet.push_str(&format!("\n## Pull request {pr}\n\n{}\n", pull.body));
        }
        Ok(Built {
            hash: git::sha256(packet.as_bytes()),
            packet,
        })
    }
}
