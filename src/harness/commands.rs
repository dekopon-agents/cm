//! Evidence for a worker's verdict comes from this invocation's stdout, even without tracing.
//! A tool request alone says nothing about whether the machine could start the command.

use std::collections::BTreeSet;

use serde_json::Value;

pub(super) enum Commands {
    Waiting {
        harness: Option<String>,
        bash: BTreeSet<String>,
        error: Option<String>,
    },
    Ran,
}

impl Commands {
    pub(super) fn new(harness: Option<&str>) -> Self {
        Self::Waiting {
            harness: harness.map(str::to_owned),
            bash: BTreeSet::new(),
            error: None,
        }
    }

    pub(super) fn read(&mut self, line: &[u8]) {
        let Self::Waiting {
            harness,
            bash,
            error,
        } = self
        else {
            return;
        };
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let Some(kind) = event["type"].as_str() else {
            return;
        };
        let problem = match kind {
            "thread.started" | "item.completed" | "turn.failed" => {
                harness.get_or_insert_with(|| "codex-exec".into());
                let item = &event["item"];
                match (kind, item["type"].as_str()) {
                    ("turn.failed", _) => event["error"]["message"].as_str(),
                    ("item.completed", Some("error")) => item["message"].as_str(),
                    ("item.completed", Some("command_execution")) => {
                        if item["status"] == "declined" {
                            Some("command declined")
                        } else if item["exit_code"].as_i64().is_some() {
                            *self = Self::Ran;
                            return;
                        } else {
                            item["aggregated_output"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| item["error"]["message"].as_str())
                                .or_else(|| item["status"].as_str())
                        }
                    }
                    _ => None,
                }
            }
            "error" => event["message"]
                .as_str()
                .or_else(|| event["error"]["message"].as_str()),
            "assistant" | "user" | "result" => {
                harness.get_or_insert_with(|| "claude-print".into());
                if kind == "result" && event["is_error"] == true {
                    remember(error, event["result"].as_str());
                }
                if let Some(blocks) = event["message"]["content"].as_array()
                    && blocks
                        .iter()
                        .any(|block| bash_exited(kind, block, bash, error))
                {
                    *self = Self::Ran;
                }
                return;
            }
            _ => None,
        };
        remember(error, problem);
    }

    pub(super) fn blocked(self, program: &str) -> Option<String> {
        let Self::Waiting { harness, error, .. } = self else {
            return None;
        };
        let harness = harness.as_deref().unwrap_or(program);
        let why = error
            .as_deref()
            .unwrap_or("no command result in the event stream");
        Some(format!("{harness}: no command ran: {why}"))
    }
}

// A result belongs to a command only if an earlier Bash invocation named that id.
fn bash_exited(
    kind: &str,
    block: &Value,
    bash: &mut BTreeSet<String>,
    error: &mut Option<String>,
) -> bool {
    match (kind, block["type"].as_str()) {
        ("assistant", Some("tool_use")) if block["name"] == "Bash" => {
            if let Some(id) = block["id"].as_str() {
                bash.insert(id.to_owned());
            }
        }
        ("user", Some("tool_result"))
            if block["tool_use_id"]
                .as_str()
                .is_some_and(|id| bash.remove(id)) =>
        {
            let content = block["content"].as_str();
            if block["is_error"] == false
                || (block.get("is_error").is_none() && content.is_some())
                || content.is_some_and(exited)
            {
                return true;
            }
            remember(error, content);
        }
        _ => {}
    }
    false
}

// Claude marks a nonzero exit as a tool error too.
fn exited(text: &str) -> bool {
    text.lines()
        .next()
        .and_then(|line| line.strip_prefix("Exit code "))
        .is_some_and(|code| code.parse::<i32>().is_ok())
}

// Keep the first diagnostic, including a host error before turn.started. Never copy the
// command or a whole transcript into the release reason.
fn remember(error: &mut Option<String>, message: Option<&str>) {
    if error.is_none()
        && let Some(line) = message.and_then(|s| s.trim().lines().next())
    {
        *error = Some(line.chars().take(512).collect());
    }
}

/// Claude's plain JSON only gives the final reply. Leave the prompt after `--` alone.
pub(super) fn stream_json(command: &mut Vec<String>) {
    if command.is_empty() {
        return;
    }
    let mut options = command.split_off(1);
    let end = options
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(options.len());
    let prompt = options.split_off(end);
    let mut args = options.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--output-format" {
            args.next();
        } else if arg != "--verbose" && !arg.starts_with("--output-format=") {
            command.push(arg);
        }
    }
    let at = command
        .iter()
        .position(|arg| arg == "-")
        .unwrap_or(command.len());
    command.splice(
        at..at,
        ["--output-format", "stream-json", "--verbose"].map(String::from),
    );
    command.extend(prompt);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_command_result_can_clear_a_startup_error() {
        let mut commands = Commands::new(None);
        for line in [
            r#"{"type":"item.completed","item":{"type":"error","message":"host unavailable"}}"#,
            r#"{"type":"item.started","item":{"type":"command_execution","exit_code":0}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","status":"declined","exit_code":null}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"exit_code: 0"}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","exit_code":0}"#,
        ] {
            commands.read(line.as_bytes());
        }
        assert!(
            matches!(&commands, Commands::Waiting { error: Some(e), .. } if e == "host unavailable")
        );
        commands.read(br#"{"type":"item.completed","item":{"type":"command_execution","exit_code":1,"status":"failed"}}"#);
        commands.read(br#"{"type":"error","message":"later failure"}"#);
        assert!(commands.blocked("worker").is_none());
    }

    #[test]
    fn claude_needs_a_result_for_the_same_bash_call() {
        let mut commands = Commands::new(None);
        commands.read(br#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"Read"},{"type":"tool_use","id":"b","name":"Bash"}]}}"#);
        commands.read(br#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","is_error":false},{"type":"tool_result","tool_use_id":"c","is_error":false}]}}"#);
        commands.read(br#"{"type":"result","is_error":false,"result":"Exit code 1"}"#);
        assert_eq!(
            commands.blocked("worker").as_deref(),
            Some("claude-print: no command ran: no command result in the event stream")
        );
    }

    #[test]
    fn claude_stream_flags_replace_a_format_once_and_leave_the_prompt_alone() {
        let mut args = [
            "claude",
            "-p",
            "--verbose",
            "--output-format",
            "json",
            "-",
            "--",
            "--output-format=text",
        ]
        .map(String::from)
        .to_vec();
        stream_json(&mut args);
        stream_json(&mut args);
        assert_eq!(
            args,
            [
                "claude",
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "-",
                "--",
                "--output-format=text"
            ]
        );
    }
}
