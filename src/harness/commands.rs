//! Evidence for a worker's verdict comes from this invocation's stdout, even without tracing.
//! A tool request alone says nothing about whether the machine could start the command.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

pub(super) enum Commands {
    Waiting {
        harness: Option<String>,
        bash: BTreeSet<String>,
        error: Option<Problem>,
    },
    Ran,
}

// A diagnostic can quote the command, including credentials. Only the category may
// travel to the setup record, the API and watch. The launch log has the original.
pub(super) enum Problem {
    HostStart,
    Harness,
    Declined,
    FailedStart,
    MissingExit,
    Bash,
}

impl Problem {
    fn harness(message: &Value) -> Self {
        if message
            .as_str()
            .is_some_and(|s| s.starts_with("Failed to start code-mode host"))
        {
            Self::HostStart
        } else {
            Self::Harness
        }
    }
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
                    ("turn.failed", _) => Problem::harness(&event["error"]["message"]),
                    ("item.completed", Some("error")) => Problem::harness(&item["message"]),
                    ("item.completed", Some("command_execution")) => {
                        // Codex reports -1 when it couldn't spawn a process.
                        match (item["status"].as_str(), item["exit_code"].as_i64()) {
                            (Some("declined"), _) => Problem::Declined,
                            (_, Some(0..)) => {
                                *self = Self::Ran;
                                return;
                            }
                            (_, Some(_)) => Problem::FailedStart,
                            (_, None) => Problem::MissingExit,
                        }
                    }
                    _ => return,
                }
            }
            "error" => Problem::harness(event.get("message").unwrap_or(&event["error"]["message"])),
            "assistant" | "user" | "result" => {
                harness.get_or_insert_with(|| "claude-print".into());
                if kind == "result" && event["is_error"] == true {
                    error.get_or_insert(Problem::Harness);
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
            _ => return,
        };
        error.get_or_insert(problem);
    }

    pub(super) fn blocked(self, program: &str) -> Option<String> {
        let Self::Waiting { harness, error, .. } = self else {
            return None;
        };
        let harness = harness.as_deref().unwrap_or(program);
        let why = match error {
            Some(Problem::HostStart) => "code-mode host failed to start",
            Some(Problem::Harness) => "harness error",
            Some(Problem::Declined) => "command declined",
            Some(Problem::FailedStart) => "command failed to start",
            Some(Problem::MissingExit) => "command returned no exit code",
            Some(Problem::Bash) => "Bash tool error",
            None => "no command result in the event stream",
        };
        Some(format!("{harness}: no command ran: {why}"))
    }
}

// A result belongs to a command only if an earlier Bash invocation named that id.
fn bash_exited(
    kind: &str,
    block: &Value,
    bash: &mut BTreeSet<String>,
    error: &mut Option<Problem>,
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
            error.get_or_insert(if content.is_some_and(|s| s.starts_with("spawn failed")) {
                Problem::FailedStart
            } else {
                Problem::Bash
            });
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
        .is_some_and(|code| code.parse::<u32>().is_ok())
}

/// Claude's plain JSON only gives the final reply. Leave the prompt after `--` alone.
pub(super) fn stream_json(command: &mut Vec<String>) {
    // In `env -- claude -p ...` the first separator belongs to env.
    let start = match command.as_slice() {
        [] => return,
        [program, separator, _, ..] if Path::new(program).ends_with("env") && separator == "--" => {
            3
        }
        _ => 1,
    };
    let mut options = command.split_off(start);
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
    fn a_negative_codex_exit_is_a_failed_start() {
        let mut commands = Commands::new(None);
        commands.read(br#"{"type":"item.completed","item":{"type":"command_execution","status":"failed","exit_code":-1,"aggregated_output":"Failed to create unified exec process: No such file or directory (os error 2)"}}"#);
        assert_eq!(
            commands.blocked("worker").as_deref(),
            Some("codex-exec: no command ran: command failed to start")
        );
    }

    #[test]
    fn diagnostics_keep_quoted_commands_out_of_the_reason() {
        for line in [
            r#"{"type":"item.completed","item":{"type":"command_execution","status":"failed","exit_code":null,"aggregated_output":"spawn failed: 'check --token private-marker'"}}"#,
            r#"{"type":"item.completed","item":{"type":"error","message":"cannot run 'check --token private-marker'"}}"#,
            r#"{"type":"turn.failed","error":{"message":"cannot run 'check --token private-marker'"}}"#,
            r#"{"type":"error","message":"cannot run 'check --token private-marker'"}"#,
            r#"{"type":"result","is_error":true,"result":"cannot run 'check --token private-marker'"}"#,
        ] {
            let mut commands = Commands::new(None);
            commands.read(line.as_bytes());
            let reason = commands.blocked("worker").unwrap();
            assert!(!reason.contains("private-marker"), "{reason}");
        }
    }

    #[test]
    fn only_a_command_result_can_clear_a_startup_error() {
        let mut commands = Commands::new(None);
        for line in [
            r#"{"type":"item.completed","item":{"type":"error","message":"Failed to start code-mode host: timed out"}}"#,
            r#"{"type":"item.started","item":{"type":"command_execution","exit_code":0}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","status":"declined","exit_code":null}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"exit_code: 0"}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","exit_code":0}"#,
        ] {
            commands.read(line.as_bytes());
        }
        assert!(matches!(
            &commands,
            Commands::Waiting {
                error: Some(Problem::HostStart),
                ..
            }
        ));
        commands.read(br#"{"type":"item.completed","item":{"type":"command_execution","exit_code":1,"status":"failed"}}"#);
        commands.read(br#"{"type":"error","message":"later failure"}"#);
        assert!(commands.blocked("worker").is_none());
    }

    #[test]
    fn a_negative_bash_code_is_not_an_exit() {
        let mut commands = Commands::new(None);
        commands.read(br#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"Bash"}]}}"#);
        commands.read(br#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","is_error":true,"content":"Exit code -1\ncheck --token private-marker"}]}}"#);
        assert_eq!(
            commands.blocked("worker").as_deref(),
            Some("claude-print: no command ran: Bash tool error")
        );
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
    fn claude_flags_go_after_the_env_separator() {
        let mut args = [
            "env",
            "--",
            "worker",
            "-p",
            "--output-format=json",
            "--",
            "prompt",
        ]
        .map(String::from)
        .to_vec();
        stream_json(&mut args);
        assert_eq!(
            args.join(" "),
            "env -- worker -p --output-format stream-json --verbose -- prompt"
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
