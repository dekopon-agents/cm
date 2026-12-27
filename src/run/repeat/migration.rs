//! Removal guidance only. Never apply a settings file to the API.
use super::{Account, Settings, percentage};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use toml::Value;

fn valid(name: &str) -> bool {
    Account::parse(name).is_ok()
        && name
            .strip_prefix("claude:")
            .unwrap_or(name)
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl Settings {
    pub(super) fn retired_quota(&self) -> Option<String> {
        let mut lines = Vec::new();
        let mut orders = Vec::new();
        let mut order = |table: String, value: &Option<Value>| {
            if let Some(value) = value {
                lines.push(format!("Delete `profiles` under [{table}]"));
                orders.push(value.clone());
            }
        };
        order("run".into(), &self.run.profiles);
        for (name, lane) in &self.lanes {
            order(format!("lanes.{name}"), &lane.profiles);
        }
        for (name, kit) in self.adjudicate.iter().flat_map(|t| &t.epochs) {
            order(format!("adjudicate.epochs.{name}"), &kit.profiles);
        }
        if let Some(first) = orders.first() {
            lines.push(
                "The API order is provider-wide. Conflicting lists cannot be reproduced".into(),
            );
            if orders.iter().all(|o| o == first)
                && let Some(names) = first.as_array()
            {
                let accounts: Vec<_> = names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|name| format!("claude:{name}"))
                    .collect();
                if accounts.len() == names.len() && accounts.iter().all(|name| valid(name)) {
                    // Moving to the front in reverse order works even for interior entries.
                    for name in accounts.iter().rev() {
                        lines.push(format!(
                            "cm quota set {name} --first --reason 'migrate login order'"
                        ));
                    }
                }
            }
        }
        if let Some(value) = &self.reserve {
            lines.push("Delete [reserve] and its entries".into());
            for (name, fields) in value
                .as_table()
                .into_iter()
                .flatten()
                .filter(|(name, _)| valid(name))
            {
                let mut options = String::new();
                for (key, window) in [("five_hour", "five-hour"), ("weekly", "weekly")] {
                    if let Some(n) = fields.get(key).and_then(percentage) {
                        options.push_str(&format!(" --reserve {window}={n}"));
                    }
                }
                if !options.is_empty() {
                    lines.push(format!(
                        "cm quota set {name}{options} --reason 'migrate reserves'"
                    ));
                }
            }
        }
        if let Some(value) = &self.push_through {
            lines.push("Delete `push_through`. --past-full can spend money and requires the owner's word for that login".into());
            for entry in value.as_array().into_iter().flatten() {
                if let Some(name) = entry
                    .get("account")
                    .and_then(Value::as_str)
                    .filter(|n| valid(n))
                    && let Some(end) = entry.get("until").and_then(Value::as_str)
                    && OffsetDateTime::parse(end, &Rfc3339).is_ok()
                {
                    let end = crate::work::shell_word(end);
                    lines.push(format!("cm quota set {name} --past-full --until {end} --reason 'migrate paid permission'"));
                }
            }
        }
        if self.gauge_override.is_some() {
            lines.push("Delete `gauge_override`. Its usage percentage has no replacement".into());
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}
