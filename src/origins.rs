//! The address each repository is cloned from.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::git::References;

/// A repository's address is made from its name. The settings' `[repositories]` holds only the
/// repositories that live somewhere else. The loop passes these to its own executable.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Origins {
    /// `[repositories]`, by lowercase name.
    exceptions: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "References::is_empty")]
    pub(crate) references: References,
}

impl Origins {
    /// One address however `repository` is capitalized, so two of them can be compared.
    pub(crate) fn of(&self, repository: &str) -> String {
        let name = repository.to_ascii_lowercase();
        self.exceptions
            .get(&name)
            .cloned()
            .unwrap_or_else(|| format!("git@github.com:{name}.git"))
    }

    pub(crate) fn except(&mut self, repository: &str, origin: &str) {
        self.exceptions
            .insert(repository.to_ascii_lowercase(), origin.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::Origins;

    #[test]
    fn an_exception_wins_for_its_own_repository_and_the_name_makes_every_other_address() {
        let mut origins = Origins::default();
        assert_eq!(origins.of("Owner/Tool"), "git@github.com:owner/tool.git");
        origins.except("Owner/Tool", "/mirror/tool.git");
        assert_eq!(origins.of("owner/TOOL"), "/mirror/tool.git");
        assert_eq!(origins.of("owner/tools"), "git@github.com:owner/tools.git");
    }
}
