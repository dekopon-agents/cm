//! A judge reads one candidate, checks its evidence, and writes once. Only
//! list shows previous judgments. A correction is a separate admin write.

mod diff;

use std::path::{Path, PathBuf};

use crate::Ctx;
use crate::adjudicate::why::{self, Checkout, Problem};
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, view, with};
use crate::spawn::Class;
use crate::worktree;

#[derive(clap::Subcommand)]
pub enum Command {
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
                let built = source.build(epoch).await?;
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
                let built = source.build(epoch).await?;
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

    async fn build(&self, epoch: &Id) -> Result<Built, Error> {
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
        // Only the cards folder needs to exist in the working tree. The
        // epoch folder and files may have disappeared since the pin.
        let (ledger, folder) = git::locate(&cards.join(&record.epoch))?;
        let candidate = serde_json::to_string(&c).map_err(|e| Error::Input(e.to_string()))?;
        let mut packet = format!(
            "# Candidate {} in {}\n\n{candidate}\n",
            self.id, record.epoch
        );
        for name in std::iter::once(&c.card).chain(&c.clobbering_card) {
            let id = name.parse::<Id>().map_err(Error::Input)?;
            let seen = view(epoch, &id).await?;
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
        packet.push_str(&diff::render(&root, &c)?);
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
