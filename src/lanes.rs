//! A lane table file, and `cm epoch apply`'s three steps: register every recipe file it
//! names (`plan`), accept the first revision of any name with none accepted yet and
//! never change one that has (`admin`), then apply the table (`admin`).
//!
//! The file is TOML: `[files]` maps each recipe name, `kind/id`, to its path from the
//! root of the checkout the table is in, and `[[lanes]]` are the API's lane rows as the
//! document gives them. TOML has no `null`, so on the two keys whose value may be the
//! document's `null` (a lane's `preflight` and a row's `kit`) it is written `false`.
//! No key may be left out.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::api::DOCUMENT;
use crate::api::types::{
    LaneHead, LaneRow, LaneRowModelLane, LaneRowPersonLane, LaneRowScriptLane, LanesBody,
    RecipeKind,
};
use crate::error::Error;
use crate::strict::{resolve, variant};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    files: BTreeMap<String, String>,
    lanes: Vec<toml::Value>,
}

/// A recipe file: its kind (`template`, `rule` or `skill`), its id and its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipe {
    pub kind: RecipeKind,
    pub id: String,
    pub path: String,
}

#[derive(Debug)]
pub struct Lanes {
    pub recipes: Vec<Recipe>,
    pub body: LanesBody,
}

impl LaneRow {
    pub(crate) fn head(&self) -> &LaneHead {
        match self {
            Self::ModelLane(row) => &row.lane,
            Self::ScriptLane(row) => &row.lane,
            Self::PersonLane(row) => &row.lane,
        }
    }
}

impl Lanes {
    pub(crate) fn row(&self, name: &str) -> Option<&LaneRow> {
        self.body
            .lanes
            .iter()
            .find(|row| crate::id::same(&row.head().name, name))
    }
}

/// `false` becomes `null` where the document's schema is nullable, and nowhere else.
fn nulls(document: &Value, schema: &Value, value: &mut Value) {
    let schema = resolve(document, schema);
    if schema.get("anyOf").is_some() {
        if let Some(variant) = variant(document, schema, value) {
            nulls(document, variant, value);
        }
        return;
    }
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        if let (Value::Array(items), Some(inner)) = (value, schema.get("items")) {
            items
                .iter_mut()
                .for_each(|item| nulls(document, inner, item));
        }
        return;
    };
    let Value::Object(map) = value else {
        return;
    };
    for (key, inner) in map.iter_mut() {
        let Some(property) = properties.get(key) else {
            continue;
        };
        match (property["nullable"] == Value::Bool(true), &*inner) {
            (true, Value::Bool(false)) => *inner = Value::Null,
            _ => nulls(document, property, inner),
        }
    }
}

fn row(document: &Value, raw: toml::Value, n: usize) -> Result<LaneRow, Error> {
    let bad = |why: String| Error::Input(format!("lane row {n}: {why}"));
    let mut value = serde_json::to_value(raw).map_err(|e| bad(e.to_string()))?;
    let schema = serde_json::json!({"$ref": "#/components/schemas/LaneRow"});
    nulls(document, &schema, &mut value);
    let worker = value["worker"].as_str().unwrap_or_default().to_owned();
    let read = |e: serde_json::Error| bad(e.to_string());
    match worker.as_str() {
        "model" => crate::strict::from_value::<LaneRowModelLane>(value)
            .map(LaneRow::from)
            .map_err(read),
        "script" => crate::strict::from_value::<LaneRowScriptLane>(value)
            .map(LaneRow::from)
            .map_err(read),
        "person" => crate::strict::from_value::<LaneRowPersonLane>(value)
            .map(LaneRow::from)
            .map_err(read),
        _ => Err(bad("worker is model, script or person".to_owned())),
    }
}

/// The recipe names a row's kit uses, as `kind/id`.
fn named(row: &LaneRow) -> Vec<String> {
    let recipe = match row {
        LaneRow::ModelLane(r) => Some(&r.kit.recipe),
        LaneRow::ScriptLane(r) => r.kit.as_ref().map(|k| &k.recipe),
        LaneRow::PersonLane(r) => r.kit.as_ref().map(|k| &k.recipe),
    };
    let Some(recipe) = recipe else {
        return Vec::new();
    };
    let rules = recipe.rules.iter().map(|r| format!("rule/{r}"));
    let skills = recipe.skills.iter().map(|s| format!("skill/{s}"));
    std::iter::once(format!("template/{}", recipe.template))
        .chain(rules)
        .chain(skills)
        .collect()
}

/// Reads a lane table's text; `name` says where it came from. Every recipe a row names
/// has a file, and every file is named.
pub fn parse(text: &str, name: &str) -> Result<Lanes, Error> {
    let table: Table = toml::from_str(text).map_err(|e| Error::Input(format!("{name}: {e}")))?;
    let document: Value =
        serde_json::from_str(DOCUMENT).map_err(|e| Error::Input(e.to_string()))?;
    let lanes = table
        .lanes
        .into_iter()
        .enumerate()
        .map(|(n, raw)| row(&document, raw, n + 1))
        .collect::<Result<Vec<_>, _>>()?;
    let wanted: std::collections::BTreeSet<String> = lanes.iter().flat_map(named).collect();
    if let Some(missing) = wanted.iter().find(|name| !table.files.contains_key(*name)) {
        return Err(Error::Input(format!(
            "{missing} is named by a lane and has no [files] entry"
        )));
    }
    let mut recipes = Vec::new();
    for (name, file) in table.files {
        if !wanted.contains(&name) {
            return Err(Error::Input(format!(
                "[files] names {name}, which no lane uses"
            )));
        }
        let (kind, id) = name.split_once('/').unwrap_or_default();
        let kind: RecipeKind = kind
            .parse()
            .map_err(|_| Error::Input(format!("{name}: the kind is template, rule or skill")))?;
        id.parse::<crate::id::Id>().map_err(Error::Input)?;
        recipes.push(Recipe {
            kind,
            id: id.to_owned(),
            path: file,
        });
    }
    Ok(Lanes {
        recipes,
        body: LanesBody { lanes },
    })
}

#[cfg(test)]
pub mod tests {
    use super::{Lanes, parse};

    fn read(text: &str) -> Result<Lanes, crate::error::Error> {
        parse(text, "lanes.toml")
    }

    pub const TABLE: &str = r#"
[files]
"template/frame" = "recipes/frame.md"
"rule/rubric" = "recipes/rubric.toml"

[[lanes]]
worker = "model"
kit = { harness = "codex", model = "model-a", effort = "high", recipe = { template = "frame", rules = ["rubric"], skills = [] } }
limits = { capacity = 1, lease = 3600, attempts = 3 }
lane = { name = "lane-a", asks = 2, preflight = false, after = [], adopts = false }

[[lanes]]
worker = "person"
kit = false
lane = { name = "owner", asks = 0, preflight = false, after = [], adopts = false }
"#;

    #[test]
    fn a_table_reads_with_its_nulls_written_false() {
        let lanes = read(TABLE).unwrap();
        assert_eq!(lanes.recipes.len(), 2);
        let json = serde_json::to_value(&lanes.body).unwrap();
        assert_eq!(
            json["lanes"][0]["lane"]["preflight"],
            serde_json::Value::Null
        );
        assert_eq!(json["lanes"][1]["kit"], serde_json::Value::Null);
    }

    #[test]
    fn an_unknown_or_missing_key_is_refused() {
        let table = TABLE.replace(
            "adopts = false }\n\n[[lanes]]",
            "adopts = false, extra = 1 }\n\n[[lanes]]",
        );
        let error = read(&table).unwrap_err().to_string();
        assert!(error.contains("extra"), "{error}");
        let table = TABLE.replace(
            "preflight = false, after = [], adopts = false }\n\n[[lanes]]",
            "preflight = false, adopts = false }\n\n[[lanes]]",
        );
        let error = read(&table).unwrap_err().to_string();
        assert!(error.contains("after"), "{error}");
    }

    /// Class H: a row's table written as the array of its values is refused.
    #[test]
    fn a_table_written_as_an_array_is_refused() {
        let table = TABLE.replace(
            "limits = { capacity = 1, lease = 3600, attempts = 3 }",
            "limits = [3, 1, 3600]",
        );
        let error = read(&table).unwrap_err().to_string();
        assert!(error.contains("$.limits is an array"), "{error}");
    }

    #[test]
    fn every_recipe_has_a_file_and_every_file_a_recipe() {
        let table = TABLE.replace("\"rule/rubric\" = \"recipes/rubric.toml\"\n", "");
        assert!(
            read(&table)
                .unwrap_err()
                .to_string()
                .contains("rule/rubric")
        );
        let table = TABLE.replace("[files]\n", "[files]\n\"skill/spare\" = \"x.md\"\n");
        assert!(
            read(&table)
                .unwrap_err()
                .to_string()
                .contains("skill/spare")
        );
    }
}
