//! The commands the harness's own judge refused, as the harness printed them: Codex as an item
//! with the status `declined`, Claude in its result's `permission_denials`.

use serde::Deserialize;
use serde_json::Value;

use super::reads::unwrapped;
use super::shape::Unseen;
use crate::permissions::FILE;
use crate::reason::one_line;
use crate::telemetry::Launch;

/// How much of a command its line shows.
const SHOWN: usize = 200;

#[derive(Default)]
pub(super) struct Refused {
    codex: bool,
    claude: bool,
    /// Each call's id and command, or the name of a tool that takes none. Either harness can
    /// print a call again.
    calls: Vec<(String, String)>,
}

impl Refused {
    pub(super) fn read(&mut self, line: &[u8]) {
        #[derive(Deserialize)]
        struct Line {
            r#type: String,
            item: Option<Item>,
            permission_denials: Option<Vec<Denial>>,
        }
        #[derive(Deserialize)]
        struct Item {
            id: String,
            r#type: String,
            status: Option<String>,
            command: Option<String>,
        }
        #[derive(Deserialize)]
        struct Denial {
            tool_name: String,
            tool_use_id: String,
            #[serde(default)]
            tool_input: Value,
        }
        let Ok(text) = std::str::from_utf8(line) else {
            return;
        };
        // Any other line is no event of either harness.
        let Ok(line) = super::whole::<Line>(text) else {
            return;
        };
        self.codex |= line.r#type == "thread.started" || line.item.is_some();
        if let Some(item) = line.item
            && item.status.as_deref() == Some("declined")
        {
            let command = item.command.map(|c| unwrapped(&c).unwrap_or(c));
            self.see(item.id, command.unwrap_or(item.r#type));
        }
        if line.r#type == "result"
            && let Some(denials) = line.permission_denials
        {
            self.claude = true;
            for denial in denials {
                let command = denial.tool_input["command"].as_str().map(str::to_owned);
                self.see(denial.tool_use_id, command.unwrap_or(denial.tool_name));
            }
        }
    }

    fn see(&mut self, id: String, command: String) {
        if !self.calls.iter().any(|(seen, _)| *seen == id) {
            self.calls.push((id, command));
        }
    }

    /// How many were refused, for a run whose harness says so.
    pub(super) fn count(&self) -> Result<u64, Unseen> {
        match self.codex || self.claude {
            true => Ok(self.calls.len() as u64),
            false => Err(Unseen::Refusals),
        }
    }

    /// One line for each, which says where to allow it.
    pub(super) fn lines(&self, launch: Launch<'_>) -> Vec<String> {
        let card = launch.card.map(|card| format!(", card {card}"));
        let card = card.unwrap_or_default();
        (self.calls.iter())
            .map(|(_, command)| {
                let shown: String = command.chars().take(SHOWN).collect();
                format!(
                    "lane {}{card}: refused `{}`. {FILE} is the place to allow it",
                    launch.lane,
                    one_line(&shown)
                )
            })
            .collect()
    }
}
