//! The commands the harness's own judge refused, as the harness printed them: Codex as an item
//! with the status `declined`, Claude in its result's `permission_denials`. A command can have a
//! secret typed on it, so cm counts them and keeps no part of one.

use std::collections::BTreeSet;

use serde::Deserialize;

use super::shape::Unseen;

#[derive(Default)]
pub(super) struct Refused {
    codex: bool,
    claude: bool,
    /// Each call's id. Either harness can print a call again.
    calls: BTreeSet<String>,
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
            status: Option<String>,
        }
        #[derive(Deserialize)]
        struct Denial {
            tool_use_id: String,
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
            self.calls.insert(item.id);
        }
        if line.r#type == "result"
            && let Some(denials) = line.permission_denials
        {
            self.claude = true;
            (self.calls).extend(denials.into_iter().map(|denial| denial.tool_use_id));
        }
    }

    /// How many the harness printed.
    pub(super) fn seen(&self) -> u64 {
        self.calls.len() as u64
    }

    /// How many were refused, for a run whose harness says so.
    pub(super) fn count(&self) -> Result<u64, Unseen> {
        match self.codex || self.claude {
            true => Ok(self.seen()),
            false => Err(Unseen::Refusals),
        }
    }
}
