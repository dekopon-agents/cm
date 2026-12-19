//! A draft's preflight uses the runner's settings and harness, without a start or claim.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tokio::signal::unix::{SignalKind, signal};

use super::read_settings;
use crate::api::{
    self,
    types::{
        CardKind, CheckBody, CheckLine, CheckVerdictBody, CheckWord, Problem, ProblemPlainCode,
        VerdictWord,
    },
};
use crate::git::{self, Oid};
use crate::harness::{self, Ends, Outcome, Ran};
use crate::plan::{Header, call, with};
use crate::telemetry::{Launch, Span};
use crate::{Ctx, Error, Id, worktree};

#[derive(clap::Args)]
pub(crate) struct CheckDraft {
    /// The card file in the card repository. Its current bytes are checked.
    file: PathBuf,
    /// The destination you will give to `cm card create --lane`.
    #[arg(long)]
    lane: Id,
    /// Full commit SHA in the card repository to name in the file reference.
    #[arg(long, value_parser = Oid::parse)]
    at: Oid,
    /// Target commit SHA. Defaults to the tip of main at the origin mapped to the card's repo.
    #[arg(long, value_parser = Oid::parse)]
    base: Option<Oid>,
    /// Runner settings. [repositories] maps the card's repo to its origin. cm fills
    /// {model} and {effort} in the [harnesses] command selected by the API.
    #[arg(long)]
    settings: PathBuf,
}

impl CheckDraft {
    pub(crate) async fn run(self, ctx: &Ctx) -> Result<ExitCode, Error> {
        let epoch = ctx.epoch()?;
        let plan = with(epoch, "plan")?;
        let settings = read_settings(&self.settings)?;
        let file = git::draft_body(&self.file, &self.at)?;
        let repo = Header::read(&file.text)
            .map_err(|why| Error::Input(format!("{}: {why}", file.path)))?
            .repo
            .ok_or_else(|| Error::Input(format!("{}: its header names no repo", file.path)))?;
        let origin = settings
            .repository_origins()?
            .and_then(|mut map| map.remove(&repo.to_ascii_lowercase()))
            .ok_or_else(|| Error::Input(format!("no [repositories] entry for {repo}")))?;
        let mut interrupt = signal(SignalKind::interrupt())
            .map_err(|e| Error::Input(format!("cannot listen for SIGINT: {e}")))?;
        let mut terminate = signal(SignalKind::terminate())
            .map_err(|e| Error::Input(format!("cannot listen for SIGTERM: {e}")))?;
        let stopped = async {
            tokio::select! {
                _ = interrupt.recv() => (),
                _ = terminate.recv() => (),
            }
        };
        tokio::pin!(stopped);
        let scratch = tempfile::tempdir().map_err(|e| Error::io(&std::env::temp_dir(), e))?;
        let dir = scratch.path();
        let base = worktree::draft_checkout(dir, &origin, self.base.as_ref())?;
        let request = CheckBody {
            file,
            base: base.to_string(),
            lane: self.lane.to_string(),
        };
        let made = tokio::select! {
            biased;
            _ = &mut stopped => return Err(Error::Input("draft check interrupted".into())),
            made = async { call!(plan, check_draft, epoch.as_str(), &request) } => made,
        }
        .inspect_err(|error| {
            if let Error::Refused(Problem::Plain(p)) = error
                && p.code == ProblemPlainCode::CheckLimit
            {
                eprintln!("cm: stop here. Leave the draft unregistered for batch review.");
            }
        })?;
        let engine = made.engine;
        let command = settings
            .command(&engine.harness, &engine.model, &engine.effort)
            .ok_or_else(|| {
                Error::Input(format!(
                    "harness {} has no command in settings",
                    engine.harness
                ))
            })?;
        if !git::sha256(made.packet.as_bytes()).eq_ignore_ascii_case(&made.hash) {
            return Err(Error::BadReply {
                operation: "check_draft",
                why: format!("packet does not match its sha256 {}", made.hash),
            });
        }
        worktree::lay_out_packet(dir, CardKind::Preflight, &made.packet)?;
        // Let the supervisor stop and reap the judge before removing its checkout.
        let cancel = dir.join(".git/cm-check-cancel");
        let mut task = tokio::task::spawn_blocking({
            let (dir, epoch, cancel) = (dir.to_owned(), epoch.clone(), cancel.clone());
            move || judge(&dir, &command, &epoch, &self.lane, &cancel)
        });
        let body = tokio::select! {
            biased;
            _ = &mut stopped => {
                if let Err(error) = fs::write(&cancel, []) {
                    eprintln!("cm: cannot stop judge: {}", Error::io(&cancel, error));
                }
                match task.await {
                    Ok(Ok(_)) => return Err(Error::Input("draft check interrupted".into())),
                    other => other,
                }
            }
            body = &mut task => body,
        }
        .map_err(|cause| Error::Input(format!("preflight judge: {cause}")))??;
        if let Err(error) = scratch.close() {
            eprintln!("cm: could not remove draft checkout: {error}");
        }
        let line = call!(
            with(epoch, "plan")?,
            judge_check,
            epoch.as_str(),
            &made.check,
            &body
        )?;
        show(ctx, &body, &line)
    }
}

fn judge(
    dir: &Path,
    command: &[String],
    epoch: &Id,
    lane: &Id,
    cancel: &Path,
) -> Result<CheckVerdictBody, Error> {
    let launch = Launch {
        epoch: epoch.as_str(),
        lane: lane.as_str(),
        card_kind: Some(CardKind::Preflight),
        id: None,
        card: None,
        account: None,
    };
    let trace = Span::new("cm.card.check", launch);
    let run = harness::ran(
        dir,
        command,
        None,
        Some(cancel),
        &trace,
        launch,
        Ends::Draft,
    )?;
    match run.status {
        Ran::Exited(status) if status.success() => {}
        Ran::Exited(status) => {
            return Err(Error::Tool {
                command: "preflight judge".into(),
                why: status.to_string(),
            });
        }
        Ran::Cancelled | Ran::Cut { .. } => {
            return Err(Error::Input("preflight judge interrupted".into()));
        }
    }
    let (verdict, findings, blocked) = match harness::said(dir, CardKind::Preflight) {
        Outcome::Verdict {
            verdict: VerdictWord::Accept,
            findings,
        } => (Some(CheckWord::Accept), findings, None),
        Outcome::Verdict {
            verdict: VerdictWord::Fix,
            findings,
        } => (Some(CheckWord::Fix), findings, None),
        Outcome::Blocked(reason) => (None, Vec::new(), Some(reason)),
        Outcome::Missing(why) | Outcome::Invalid(why) => return Err(Error::Input(why)),
        _ => return Err(Error::Input("expected a preflight verdict".into())),
    };
    let session = run
        .session_id
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            Error::Input(
                "preflight judge printed no session_id or Codex thread.started event".into(),
            )
        })?;
    Ok(CheckVerdictBody {
        verdict,
        findings,
        blocked,
        session,
        usage: run.meter.and_then(|meter| meter.api()),
    })
}

fn show(ctx: &Ctx, body: &CheckVerdictBody, line: &CheckLine) -> Result<ExitCode, Error> {
    let answer = serde_json::json!({
        "verdict": body.verdict, "blocked": body.blocked, "findings": body.findings,
        "line": line.line, "refusals": line.refusals, "limit": line.limit,
    });
    ctx.show(&answer, || {
        let mut lines = vec![match body.verdict {
            Some(word) => word.to_string(),
            None => format!("blocked: {}", body.blocked.as_deref().unwrap_or_default()),
        }];
        for finding in &body.findings {
            lines.push(format!("{}: {}", finding.row, finding.text));
        }
        lines.push(format!(
            "{}: {}/{} refusals",
            line.line, line.refusals, line.limit
        ));
        lines.join("\n")
    })?;
    Ok(match body.verdict {
        Some(CheckWord::Accept) => ExitCode::SUCCESS,
        Some(CheckWord::Fix) => ExitCode::FAILURE,
        None => ExitCode::from(2),
    })
}
