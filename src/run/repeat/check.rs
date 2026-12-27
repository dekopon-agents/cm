//! A draft's preflight uses the runner's settings and harness, without a start or claim.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tokio::signal::unix::{SignalKind, signal};

use super::{AccountEntries, Login, WorkerGate, logins, read_lanes, read_settings};
use crate::api::{
    self,
    types::{
        CardKind, CheckBody, CheckLine, CheckVerdictBody, CheckWord, EngineRow, Problem,
        ProblemPlainCode, RecipePin, VerdictWord,
    },
};
use crate::git::{self, Oid};
use crate::harness::{self, Ends, Outcome, Ran};
use crate::permissions::{self, Line};
use crate::plan::{Header, call, with};
use crate::telemetry::{Launch, Span};
use crate::{Ctx, Error, Id, setup, worktree};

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
    /// Target commit SHA. Defaults to the tip of main of the card's repo.
    #[arg(long, value_parser = Oid::parse)]
    base: Option<Oid>,
    /// Lane table, as for cm work. It names the destination's preflight, and permissions.toml
    /// is in the folder above its own.
    #[arg(long)]
    lanes: Option<PathBuf>,
    /// Runner settings. cm fills {model}, {effort} and {permissions} in the [harnesses]
    /// command selected by the API, and clones the card's repo from GitHub unless
    /// [repositories] says it lives somewhere else.
    /// [reserve] sets the percentages to keep for the judge's 5-hour (five_hour)
    /// and weekly windows.
    /// push_through affects only the weekly limit.
    #[arg(long)]
    settings: PathBuf,
}

struct Judge {
    check: String,
    engine: EngineRow,
    pins: Vec<RecipePin>,
    lane: Id,
    command: Line,
    logins: Vec<Login<String>>,
    overrides: AccountEntries,
}

struct Attempt {
    check: String,
    run: Result<harness::Run, Error>,
}

impl CheckDraft {
    pub(crate) async fn run(self, ctx: &Ctx) -> Result<ExitCode, Error> {
        let epoch = ctx.epoch()?;
        let scratch = tempfile::tempdir().map_err(|e| Error::io(&std::env::temp_dir(), e))?;
        let Attempt { check, run } = match self.launch(ctx, epoch, scratch.path()).await {
            Ok(attempt) => attempt,
            Err(error) => {
                close(scratch);
                return Err(error);
            }
        };
        let mut report = serde_json::json!({"epoch": epoch, "check": check});
        let body = run.and_then(|run| {
            let body = verdict(scratch.path(), &run);
            match &body {
                Ok(body) => report["body"] = serde_json::json!(body),
                Err(_) => {
                    report["session"] = serde_json::json!(run.session_id);
                    report["usage"] = serde_json::json!(run.meter.as_ref().and_then(|m| m.api()));
                }
            }
            body
        });
        let saved = match save(epoch, scratch.path(), &report) {
            Ok(saved) => saved,
            Err(error) => {
                // A failed copy must not destroy the only result.
                eprintln!(
                    "cm: could not save check {check}: {error}. Kept checkout at {}",
                    scratch.keep().display()
                );
                return Err(body.err().unwrap_or(error));
            }
        };
        close(scratch);
        let body = body.inspect_err(|_| {
            if let Some(path) = &saved {
                eprintln!(
                    "cm: check {check} was not sent. Inspect result.json and report.json in {}",
                    path.display()
                );
            }
        })?;
        let sent = async {
            call!(
                with(epoch, "plan")?,
                judge_check,
                epoch.as_str(),
                &check,
                &body
            )
        }
        .await;
        let line = sent.inspect_err(|_| {
            if let Some(path) = &saved {
                eprintln!(
                    "cm: delivery of check {check} unconfirmed. Inspect result.json in {}. To retry, POST the body from report.json to /v1/epochs/{epoch}/checks/{check}/verdict with plan access.",
                    path.display()
                );
            }
        })?;
        if let Some(path) = saved
            && let Err(error) = fs::remove_dir_all(&path)
        {
            eprintln!(
                "cm: could not remove delivered check {}: {error}",
                path.display()
            );
        }
        show(ctx, &body, &line)
    }

    async fn launch(self, ctx: &Ctx, epoch: &Id, dir: &Path) -> Result<Attempt, Error> {
        let plan = with(epoch, "plan")?;
        let settings = read_settings(&self.settings)?;
        // All that can be wrong here is said before the API counts a check.
        let permissions = self
            .lane_table(ctx)
            .and_then(|t| permissions::File::above(&t));
        if let Err(why) = &permissions
            && (settings.harnesses.iter()).any(|(name, args)| permissions::needed(name, args))
        {
            return Err(Error::Input(format!(
                "{} asks for {}, which come from {} in the folder above the lane table's: {why}. \
                 Name the lane table with --lanes <file>",
                self.settings.display(),
                permissions::ARGUMENT,
                permissions::FILE
            )));
        }
        let preflight = self.preflight(ctx);
        if self.lanes.is_some()
            && let Err(why) = preflight
        {
            return Err(why);
        }
        let file = git::draft_body(&self.file, &self.at)?;
        let repo = Header::read(&file.text)
            .map_err(|why| Error::Input(format!("{}: {why}", file.path)))?
            .repo
            .ok_or_else(|| Error::Input(format!("{}: its header names no repo", file.path)))?;
        let origin = settings.origins()?.of(&repo);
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
        let base = worktree::draft_checkout(dir, &origin, self.base.as_ref())
            .map_err(worktree::unprepared(&repo, &origin))?;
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
        if !git::sha256(made.packet.as_bytes()).eq_ignore_ascii_case(&made.hash) {
            return Err(Error::BadReply {
                operation: "check_draft",
                why: format!("packet does not match its sha256 {}", made.hash),
            });
        }
        let lane = if engine.harness == "claude-print" {
            preflight?
        } else {
            "preflight".parse().map_err(Error::Input)?
        };
        let command =
            settings.command(&engine.harness, &engine.model, &engine.effort, &permissions);
        let logins = logins(&engine.harness, settings.profiles(lane.as_str()));
        let overrides = settings.overrides(&self.settings);
        let (command, logins, overrides) = match (command, logins, overrides) {
            (Ok(command), Ok(logins), Ok(overrides)) => (command, logins, overrides),
            (command, logins, overrides) => {
                return Err(Error::WorkerSettings {
                    lane,
                    problems: (command.err())
                        .map(|why| why.to_string())
                        .into_iter()
                        .chain(logins.err().into_iter().flatten())
                        .chain(overrides.err().map(|e| e.to_string()))
                        .collect(),
                });
            }
        };
        let judge = Judge {
            check: made.check.clone(),
            engine,
            pins: made.pins,
            lane,
            command,
            logins,
            overrides,
        };
        worktree::lay_out_packet(dir, CardKind::Preflight, &made.packet)?;
        // Let the supervisor stop and reap the judge before removing its checkout.
        let cancel = dir.join(".git/cm-check-cancel");
        let mut task = tokio::task::spawn_blocking({
            let (dir, epoch, cancel) = (dir.to_owned(), epoch.clone(), cancel.clone());
            move || judge.run(&dir, &epoch, &cancel)
        });
        let run = tokio::select! {
            biased;
            run = &mut task => run,
            _ = &mut stopped => {
                if let Err(error) = fs::write(&cancel, []) {
                    eprintln!("cm: cannot stop judge: {}", Error::io(&cancel, error));
                }
                task.await
            }
        }
        .map_err(|cause| Error::Input(format!("preflight judge: {cause}")))
        .and_then(|run| run);
        Ok(Attempt {
            check: made.check,
            run,
        })
    }

    fn lane_table(&self, ctx: &Ctx) -> Result<PathBuf, Error> {
        (self.lanes.clone()).map_or_else(|| ctx.config()?.lanes(), Ok)
    }

    // CheckMade names the engine but not its lane. Only Claude needs a lane-specific account.
    fn preflight(&self, ctx: &Ctx) -> Result<Id, Error> {
        let path = self.lane_table(ctx)?;
        let named = self.lanes.is_some() || ctx.config()?.lanes.is_some();
        let table = match read_lanes(&path) {
            Err(Error::Io { why, .. }) if !named && why.kind() == std::io::ErrorKind::NotFound => {
                return "preflight".parse().map_err(Error::Input);
            }
            other => other?,
        };
        let row = table
            .row(self.lane.as_str())
            .ok_or_else(|| Error::UnknownWorkerLane(self.lane.clone()))?;
        row.head()
            .preflight
            .as_deref()
            .ok_or_else(|| {
                Error::Input(format!(
                    "no preflight for {} in {}",
                    self.lane,
                    path.display()
                ))
            })?
            .parse()
            .map_err(Error::Input)
    }
}

impl Judge {
    fn run(self, dir: &Path, epoch: &Id, cancel: &Path) -> Result<harness::Run, Error> {
        let Self {
            check,
            engine,
            pins,
            lane,
            command,
            logins,
            overrides,
        } = self;
        let gate = WorkerGate::open(&logins, &overrides);
        if cancel.try_exists().map_err(|e| Error::io(cancel, e))? {
            return Err(Error::Input("draft check interrupted".into()));
        }
        // Skip capture for checks already held. Recheck the same reading
        // just before spawn since capture and watcher setup can block.
        let Some(login) = gate.login() else {
            return Err(gate.refusal(&lane));
        };
        let account = login.account().to_string();
        let launch = Launch {
            epoch: epoch.as_str(),
            lane: lane.as_str(),
            card_kind: Some(CardKind::Preflight),
            id: None,
            card: None,
            account: Some(&account),
        };
        let trace = Span::new("cm.card.check", launch);
        let mut announce = None;
        let run = harness::ran(
            dir,
            &command,
            login.dir(),
            &trace,
            launch,
            Ends::Draft {
                cancel,
                check: &check,
                engine: &engine,
                pins: &pins,
            },
            || {
                announce = gate.authorize(&lane)?;
                Ok(())
            },
        );
        if let Some(announce) = announce {
            announce();
        }
        run
    }
}

fn close(dir: tempfile::TempDir) {
    let path = dir.path().to_owned();
    if let Err(error) = dir.close() {
        eprintln!(
            "cm: could not remove draft checkout {}: {error}",
            path.display()
        );
    }
}

/// Keep the raw result even when it cannot be sent. Only a successful judge with a
/// session has a ready-to-send body. Never store the plan token.
fn save(epoch: &Id, dir: &Path, report: &serde_json::Value) -> Result<Option<PathBuf>, Error> {
    let result = dir.join(worktree::RESULT);
    if !result.try_exists().map_err(|e| Error::io(&result, e))? {
        return Ok(None);
    }
    let root = setup::state_dir(epoch)?.join("checks");
    fs::create_dir_all(&root).map_err(|e| Error::io(&root, e))?;
    let saved = tempfile::Builder::new()
        .prefix("check-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&root)
        .map_err(|e| Error::io(&root, e))?;
    let copy = saved.path().join("result.json");
    fs::copy(&result, &copy).map_err(|e| Error::io(&copy, e))?;
    let path = saved.path().join("report.json");
    fs::write(&path, report.to_string()).map_err(|e| Error::io(&path, e))?;
    Ok(Some(saved.keep()))
}

fn verdict(dir: &Path, run: &harness::Run) -> Result<CheckVerdictBody, Error> {
    match run.status {
        Ran::Exited(status) if status.success() => {}
        Ran::Exited(status) => {
            return Err(Error::Tool {
                command: "preflight judge".into(),
                why: run
                    .turn_failure()
                    .map_or_else(|| status.to_string(), |why| format!("{status}: {why}")),
            });
        }
        Ran::Cancelled | Ran::Cut { .. } => {
            return Err(Error::Input("preflight judge interrupted".into()));
        }
    }
    let (verdict, findings, blocked) = match harness::said(dir, CardKind::Preflight, "reader") {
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
        .as_ref()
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
        session: session.clone(),
        usage: run.meter.as_ref().and_then(|meter| meter.api()),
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
