use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::tick::act::{ActLine, Ctx, Executor, Outcome, last_line};
use crate::tick::exec::review_owed::{
    is_sha, py_lines, py_space, truthy, unbroken, universal_newlines, write_within_limit,
};
use crate::tick::proc::Cmd;

pub const KEY: &str = "launchable-not-launched.codex";
pub(crate) const RECONCILE: &str = "unreconciled";

const CODEX_CLOUD_PY: &str = ".claude/skills/codex-cloud/scripts/codex_cloud.py";

const AGENTS: &str = "code/xrl/agents";

const RECORD_PY: &str = "tools/agent-ledger/record.py";

pub struct CodexDispatch;

impl Executor for CodexDispatch {
    fn run(&self, line: &ActLine, ctx: &Ctx) -> Outcome {
        if line.kind() == RECONCILE {
            let result = match (
                line.field("dispatch_kind"),
                line.field("request"),
                line.generation(),
            ) {
                (Some(kind), Some(request), Some(generation)) => {
                    reconcile(ctx, &line.target(), kind, request, Some(generation), None)
                }
                _ => Ok((
                    false,
                    "coordinator must reconcile the original dispatch; no request id was recorded"
                        .to_owned(),
                )),
            };
            return match result {
                Ok((_, note)) => Outcome::Left(format!("{} [{}]", line.text(), unbroken(note))),
                Err(reason) => Outcome::Failed(unbroken(reason)),
            };
        }
        match dispatch(line, ctx) {
            Ok(lines) => Outcome::Done(lines.into_iter().map(unbroken).collect()),
            Err(reason) => Outcome::Failed(unbroken(reason)),
        }
    }
}

fn dispatch(line: &ActLine, ctx: &Ctx) -> Result<Vec<String>, String> {
    let target = line.field("target").unwrap_or_default();
    if line.json.get("part").is_some_and(truthy) {
        return Err("a part's launch is the model's".to_owned());
    }
    let kickoff = ctx.epoch.join(target).join("kickoff.md");
    let brief = std::fs::read(ctx.checkout.join(&kickoff))
        .map_err(|_| format!("no {}", kickoff.display()))?;
    let brief = String::from_utf8(universal_newlines(&brief))
        .map_err(|_| format!("{} is not UTF-8 text", kickoff.display()))?;
    if names_parts(&brief) {
        return Err(
            "the kickoff names Parts:; declare them with cm amend --part and dispatch by hand"
                .to_owned(),
        );
    }
    let Some((model, effort)) = lane_model(&brief) else {
        return Err("the kickoff's Lane: line names no model and effort (`Lane: codex-cloud (<model> <effort>)`); dispatch by hand".to_owned());
    };
    let env_id = ctx
        .env
        .non_empty("CODEX_CLOUD_ENVIRONMENT_ID")
        .ok_or("CODEX_CLOUD_ENVIRONMENT_ID is not set")?;
    let home = ctx
        .env
        .non_empty("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is not set, so there is no ~/code/xrl/agents")?;
    let cc = cloud_script(ctx)?;
    let agents = home.join(AGENTS);
    let git = |args: &[&str]| Cmd::new("git").arg("-C").arg(&agents).args(args);
    let _ = ctx.run(git(&["pull", "-q"]));
    let steering = ctx
        .run(git(&["rev-parse", "HEAD"]))
        .map(|ran| ran.stdout_text())
        .unwrap_or_default();
    let steering = steering.trim_matches(py_space);
    if !is_sha(steering) {
        return Err("no steering SHA: git -C ~/code/xrl/agents rev-parse HEAD failed".to_owned());
    }
    // Written before anything is launched, so a TMPDIR that cannot take it stops the dispatch
    // with no effect; dropped, it is deleted.
    let prompt = prompt_file(ctx, &brief.replace("<STEERING-SHA>", steering))?;

    ctx.cm("launch", &[target])?;
    let state = ctx.step_state(target)?;
    let Some(claim) = state["attempt"]["claim"]
        .as_str()
        .filter(|claim| !claim.is_empty())
    else {
        return Err(format!(
            "cm launch recorded no attempt claim for {target}; nothing dispatched"
        ));
    };
    let begun = ctx.cm(
        "attempt",
        &[
            target, "--claim", claim, "begin", "thread", "--job", "--json",
        ],
    )?;
    let begin: Value = serde_json::from_str(&begun.stdout_text())
        .map_err(|_| "cm begin returned no dispatch request id; nothing dispatched")?;
    let request = id(&begin, "dispatch_request")
        .ok_or("cm begin returned no dispatch request id; nothing dispatched")?;
    let started = jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.6f%:z")
        .to_string();
    let created = ctx.run(
        Cmd::new("uv")
            .args(["run", "-q"])
            .arg(&cc)
            .args(["--write", "jobs", "create", "--environment-id", env_id])
            .arg("--prompt-file")
            .arg(prompt.path())
            .args([
                "--model",
                model,
                "--effort",
                effort,
                "--title",
                target,
                "--client-message-id",
                request,
            ])
            .cwd("/tmp"),
    );
    drop(prompt);
    let (admitted, receipt, rejection, last) = match &created {
        Ok(ran) => {
            let stdout = ran.stdout_text();
            let receipt = receipt(&stdout);
            let receipt = Value::Object(receipt);
            let admitted = ran.exit.success() && receipt["stage"] == "turn-admitted";
            let rejection = py_lines(&stdout)
                .last()
                .and_then(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|line| line["outcome"] == "rejected" && line["receipt"] == receipt);
            (admitted, receipt, rejection, last_line(ran))
        }
        Err(error) => (false, Value::Null, None, error.to_string()),
    };
    if !receipt.is_null()
        && receipt.as_object().is_some_and(|object| !object.is_empty())
        && receipt["client_message_id"] != request
    {
        return Err(format!(
            "receipt does not match dispatch request {request}; reconcile the original request"
        ));
    }
    let thread = id(&receipt, "thread_id");
    let turn = id(&receipt, "turn_id");
    if let Some(thread) = thread {
        let mut args = vec![
            target,
            "--claim",
            claim,
            "record",
            "thread",
            thread,
            "--request",
            request,
        ];
        if let Some(turn) = turn {
            args.extend(["--turn", turn]);
        }
        ctx.cm("attempt", &args).map_err(|error| {
            format!(
                "thread {thread} was created but not recorded; reconcile request {request}: {error}"
            )
        })?;
    }
    let rejected_kind = if thread.is_some() { "turn" } else { "thread" };
    if let Some(rejection) = &rejection
        && let Some(error) = verified_rejection(rejection, rejected_kind, request, thread)
    {
        ctx.cm(
            "attempt",
            &[
                target,
                "--claim",
                claim,
                "reject",
                rejected_kind,
                request,
                &rejection.to_string(),
            ],
        )?;
        return Err(format!(
            "{rejected_kind} request {request} rejected: {error}"
        ));
    }
    let (Some(thread), Some(_)) = (thread, turn) else {
        let stage = receipt["stage"].as_str().unwrap_or("no receipt");
        return Err(match thread {
            Some(thread) => format!(
                "thread {thread} recorded, but jobs create stopped at {stage}; reconcile request {request}: {last}"
            ),
            None => format!(
                "no thread recorded: jobs create stopped at {stage}; reconcile request {request}: {last}"
            ),
        });
    };
    if !admitted {
        return Err(format!(
            "thread {thread} and turn recorded; jobs create failed: {last}"
        ));
    }
    let echoed = |name: &str| {
        receipt
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown")
    };
    let ledger = ctx.run(
        Cmd::new("python3")
            .arg("-I")
            .arg(ctx.checkout.join(RECORD_PY))
            .args([
                "manual",
                "--step",
                target,
                "--role",
                "writer",
                "--harness",
                "codex-cloud",
                "--model-requested",
                model,
                "--model-echoed",
                echoed("model"),
                "--effort-requested",
                effort,
                "--effort-echoed",
                echoed("reasoning_effort"),
                "--session-id",
                thread,
                "--ts-start",
                &started,
                "--epoch",
                &ctx.slug(),
                "--source",
                "cm tick codex dispatch",
                "--out",
            ])
            .arg(ctx.epoch.join("AGENTS.jsonl")),
    );
    let unwritten = match ledger {
        Ok(ran) if ran.exit.success() => return Ok(Vec::new()),
        Ok(ran) => last_line(&ran),
        Err(error) => error.to_string(),
    };
    Ok(vec![format!(
        "launchable-not-launched {target}: dispatched (thread {thread}); AGENTS.jsonl row not written: {unwritten}"
    )])
}

pub(crate) fn verified_rejection<'a>(
    response: &'a Value,
    kind: &str,
    request: &str,
    thread: Option<&str>,
) -> Option<&'a str> {
    let receipt = &response["receipt"];
    let error = response["error"].as_str()?;
    if response["outcome"] != "rejected"
        || !response["code"].is_i64()
        || receipt["client_message_id"] != request
        || !receipt["turn_id"].is_null()
        || error.contains(char::is_control)
    {
        return None;
    }
    match kind {
        "thread"
            if receipt["stage"] == "before-thread-start"
                && receipt["thread_id"].is_null()
                && error.starts_with("RPC thread/start:") =>
        {
            Some(error)
        }
        "turn"
            if receipt["stage"] == "thread-created"
                && thread.is_some_and(|id| receipt["thread_id"] == id)
                && error.starts_with("RPC turn/start:") =>
        {
            Some(error)
        }
        _ => None,
    }
}

fn cloud_script(ctx: &Ctx) -> Result<PathBuf, String> {
    if let Some(path) = ctx.env.non_empty("CODEX_CLOUD_PY") {
        return Ok(PathBuf::from(path));
    }
    ctx.env
        .non_empty("HOME")
        .map(|home| Path::new(home).join(CODEX_CLOUD_PY))
        .ok_or_else(|| "HOME is not set, so the Codex Cloud reader is unavailable".to_owned())
}

fn id<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key]
        .as_str()
        .filter(|id| !id.is_empty() && !id.contains(|c: char| c.is_control() || c.is_whitespace()))
}

pub(crate) fn reconcile(
    ctx: &Ctx,
    target: &str,
    kind: &str,
    request: &str,
    generation: Option<u32>,
    claim: Option<&str>,
) -> Result<(bool, String), String> {
    use crate::commands::shell_word;

    let state = ctx.step_state(target)?;
    let attempt = &state["attempt"];
    let current = attempt["generation"]
        .as_u64()
        .ok_or("no attempt generation")?;
    let token = attempt["claim"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or("no attempt claim")?;
    let word = shell_word(target);
    if generation.map(u64::from) != Some(current) || claim.is_some_and(|claim| claim != token) {
        let coordinator = if crate::attempt::coordinator_label(&None).is_some() {
            ""
        } else {
            " --coordinator '<coordinator>'"
        };
        return Err(format!(
            "attempt fenced at generation {current}; `cm attempt {word} claim --expect {current}{coordinator}`"
        ));
    }
    let actions = attempt["actions"].as_array().ok_or("no dispatch began")?;
    let last = actions.last().ok_or("no dispatch began")?;
    if state["state"] != "launched"
        || !attempt["ended"].is_null()
        || last["kind"] != kind
        || last["request"] != request
        || !last["id"].is_null()
        || !last["rejection"].is_null()
    {
        return Err(format!(
            "the step no longer owes reconciliation of {kind} request {request}"
        ));
    }
    let unknown = || {
        format!("request {request} remains unknown; coordinator must reconcile it before retrying")
    };
    if !matches!(kind, "thread" | "turn") {
        return Ok((false, unknown()));
    }
    let cc = cloud_script(ctx)?;
    let read = |args: &[&str]| -> Result<Value, String> {
        let ran = ctx
            .run(
                Cmd::new("uv")
                    .args(["run", "-q"])
                    .arg(&cc)
                    .args(args)
                    .cwd("/tmp"),
            )
            .map_err(|error| error.to_string())?;
        if !ran.exit.success() {
            return Err(last_line(&ran));
        }
        serde_json::from_str(&ran.stdout_text()).map_err(|error| error.to_string())
    };

    let known_thread = actions
        .iter()
        .rev()
        .find(|action| action["kind"] == "thread")
        .and_then(|action| id(action, "id"));
    let candidates = if let Some(thread) = known_thread {
        vec![thread.to_owned()]
    } else {
        // Only the persisted client ID proves acceptance. The bounded scan may miss a job.
        let params = json!({
            "archived": false, "limit": 25, "sortKey": "updated_at",
            "useStateDbOnly": true, "originators": ["codex_cloud"],
        })
        .to_string();
        match read(&["api", "rpc", "thread/list", "--params", &params]) {
            Ok(list) => list["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| id(row, "id").map(str::to_owned))
                .collect(),
            Err(error) => return Ok((false, format!("{} ({error})", unknown()))),
        }
    };
    for thread in candidates {
        let mut cursor = None;
        for _ in 0..4 {
            let mut args = vec!["jobs", "logs", &thread, "--limit", "50"];
            if let Some(cursor) = cursor.as_deref() {
                args.extend(["--cursor", cursor]);
            }
            let Ok(page) = read(&args) else { break };
            if let Some(turn) = page["data"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|entry| {
                    let item = &entry["item"];
                    (matches!(item["type"].as_str(), Some("userMessage" | "UserMessage"))
                        && item["clientId"] == request)
                        .then(|| id(entry, "turnId"))
                        .flatten()
                })
            {
                let (id, extra) = if kind == "thread" {
                    let extra = if last["job"] == true {
                        format!(" --turn {}", shell_word(turn))
                    } else {
                        String::new()
                    };
                    (thread.as_str(), extra)
                } else {
                    (turn, String::new())
                };
                return Ok((
                    true,
                    format!(
                        "accepted; `cm attempt {word} record {kind} {} --request {}{extra} --generation {current} --claim {}`",
                        shell_word(id),
                        shell_word(request),
                        shell_word(token),
                    ),
                ));
            }
            let Some(next) = id(&page, "nextCursor") else {
                break;
            };
            if cursor.as_deref() == Some(next) {
                break;
            }
            cursor = Some(next.to_owned());
        }
    }
    Ok((false, unknown()))
}

fn prompt_file(ctx: &Ctx, prompt: &str) -> Result<tempfile::NamedTempFile, String> {
    let dir = Path::new(ctx.env.non_empty("TMPDIR").unwrap_or("/tmp"));
    // The child runs in /tmp, so a relative TMPDIR is taken from where cm tick runs.
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let failed = |error: std::io::Error| {
        format!(
            "cannot write the prompt file in {}: {error}; nothing dispatched",
            dir.display()
        )
    };
    let mut file = tempfile::Builder::new()
        .prefix("codex-prompt-")
        .suffix(".md")
        .tempfile_in(&dir)
        .map_err(failed)?;
    write_within_limit(file.as_file_mut(), prompt.as_bytes()).map_err(failed)?;
    Ok(file)
}

// As act.d read `jobs create`'s rows: the last one whose `receipt` is a non-empty object.
fn receipt(stdout: &str) -> Map<String, Value> {
    py_lines(stdout)
        .rev()
        .find_map(|row| match serde_json::from_str(row) {
            Ok(Value::Object(mut row)) => match row.remove("receipt") {
                Some(Value::Object(receipt)) if !receipt.is_empty() => Some(receipt),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_default()
}

// act.d's `^\s*(?:- )?`?Parts:` under `re.M`.
fn names_parts(brief: &str) -> bool {
    brief.split('\n').any(|line| {
        let line = line.trim_start_matches(py_space);
        let line = line.strip_prefix("- ").unwrap_or(line);
        line.strip_prefix('`').unwrap_or(line).starts_with("Parts:")
    })
}

// act.d's `^\s*(?:- )?Lane:(.*)$` under `re.M`, then
// `\b(gpt-[0-9][a-z0-9.-]*)\s+(low|medium|high|xhigh)\b` searched in its group.
fn lane_model(brief: &str) -> Option<(&str, &str)> {
    let lane = brief.split('\n').find_map(|line| {
        let line = line.trim_start_matches(py_space);
        line.strip_prefix("- ")
            .unwrap_or(line)
            .strip_prefix("Lane:")
    })?;
    model_effort(lane)
}

pub(crate) fn worker_declared(brief: &str) -> bool {
    lane_model(brief).is_some()
        || brief
            .lines()
            .flat_map(|line| line.split(". "))
            .any(|sentence| {
                let sentence = sentence.trim_start();
                let sentence = sentence.strip_prefix("- ").unwrap_or(sentence);
                sentence
                    .strip_prefix("A Codex worker (")
                    .and_then(|worker| worker.split_once(") "))
                    .is_some_and(|(model, assignment)| {
                        model_effort(model).is_some() && assignment.starts_with("opens the prep PR")
                    })
            })
}

fn model_effort(lane: &str) -> Option<(&str, &str)> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    lane.match_indices("gpt-").find_map(|(at, _)| {
        if lane[..at].ends_with(word) {
            return None;
        }
        let rest = &lane[at + 4..];
        if !rest.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let end = rest
            .find(|c: char| !matches!(c, 'a'..='z' | '0'..='9' | '.' | '-'))
            .unwrap_or(rest.len());
        let after = &rest[end..];
        let spaced = after.trim_start_matches(py_space);
        if spaced.len() == after.len() {
            return None;
        }
        let effort = ["low", "medium", "high", "xhigh"]
            .into_iter()
            .find(|effort| {
                spaced
                    .strip_prefix(effort)
                    .is_some_and(|tail| !tail.starts_with(word))
            })?;
        Some((&lane[at..at + 4 + end], effort))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LANE: &str = "repo: o/r\n\n- Lane: codex-cloud (gpt-6.2-sol xhigh), size XS, repo o/r.\n";

    #[test]
    fn the_lane_line_names_the_model_and_effort_as_act_d_matched_them() {
        assert_eq!(lane_model(LANE), Some(("gpt-6.2-sol", "xhigh")));
        for (brief, pair) in [
            ("Lane: gpt-6 low", Some(("gpt-6", "low"))),
            (
                "  \u{2028}\x1f - Lane:(gpt-6.1-terra\t\u{a0}medium)",
                Some(("gpt-6.1-terra", "medium")),
            ),
            ("\n \n- Lane: gpt-6. high-ish", Some(("gpt-6.", "high"))),
            ("Lane: gpt-6 xhighest, gpt-7 high", Some(("gpt-7", "high"))),
            ("Lane: gpt-gpt-6 high", Some(("gpt-6", "high"))),
            ("Lane: xgpt-6 high", None),
            ("Lane: _gpt-6 high", None),
            ("Lane: égpt-6 high", None),
            ("Lane: gpt-6.2-Sol high", None),
            ("Lane: gpt-6high", None),
            ("Lane: gpt-6 high_", None),
            ("Lane: gpt-x high", None),
            ("Lane: GPT-6 high", None),
            ("Lane: codex-cloud", None),
            ("Lane: codex-cloud\n(gpt-6 high)", None),
            ("-Lane: gpt-6 high", None),
            ("- - Lane: gpt-6 high", None),
            ("Size: XS. Lane: gpt-6 high", None),
            ("- Repo: o/r (gpt-6 high)", None),
            ("Lane: codex\nLane: gpt-6 high", None),
        ] {
            assert_eq!(lane_model(brief), pair, "{brief:?}");
        }
    }

    #[test]
    fn a_parts_line_is_bulleted_backticked_or_bare() {
        for brief in [
            "Parts: a, b",
            "- `Parts: a, b`: one PR each.",
            "x\n  - Parts: a",
            "x\n\u{2029}`Parts: a`",
        ] {
            assert!(names_parts(brief), "{brief:?}");
        }
        for brief in [
            "- Lane: x",
            "-`Parts: a`",
            "- - Parts: a",
            "Parts a",
            "Its Parts: a",
            "``Parts: a",
        ] {
            assert!(!names_parts(brief), "{brief:?}");
        }
    }

    #[test]
    fn the_receipt_is_the_last_row_carrying_one() {
        let rows = concat!(
            "{\"receipt\": {\"stage\": \"before-thread-start\"}}\n",
            "not json\n",
            "[1]\n",
            "{\"receipt\": {}}\n",
            "{\"receipt\": \"x\"}\n",
            "{\"receipt\": {\"stage\": \"turn-admitted\", \"thread_id\": \"t-1\"}}\r\n",
            "{\"other\": 1}\n",
        );
        let receipt = receipt(rows);
        assert_eq!(receipt["stage"], "turn-admitted");
        assert_eq!(receipt["thread_id"], "t-1");
        assert!(super::receipt("").is_empty());
        assert!(super::receipt("{\"receipt\": null}").is_empty());
    }
}
