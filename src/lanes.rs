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
    CardView, EngineRow, LaneHead, LaneRow, LaneRowModelLane, LaneRowPersonLane, LaneRowScriptLane,
    LanesBody, PromiseWord, RecipeKind, RoleView,
};
use crate::error::Error;
use crate::id::{Id, same};
use crate::plan::Header;
use crate::strict::{resolve, variant};

/// The person lane for refusals and disagreements.
pub(crate) const DISPUTES: &str = "disputes";

const STUDY: &str = "study";
const RULES: &str = "rules";

/// Only inference needs a table. Said::create checks an explicit lane against the header.
pub(crate) fn card_lane<T: std::borrow::Borrow<Lanes>>(
    given: Option<Id>,
    header: Option<&Header>,
    table: impl FnOnce() -> Result<T, Error>,
) -> Result<Id, Error> {
    if let Some(lane) = given.or_else(|| header?.lane.clone()) {
        return Ok(lane);
    }
    let Some(Header {
        repo: Some(repo),
        kind,
        ..
    }) = header
    else {
        return Err(Error::Input(
            "its header lacks repo. Set lane in the header or give --lane".into(),
        ));
    };
    let table = table()?;
    let table = table.borrow();
    let lists = |head: &LaneHead| head.repos.iter().any(|r| same(r, repo));
    let refuse = |why: String| Error::Input(format!("{why}. Set lane in the header"));
    let build = match kind {
        Some(PromiseWord::Study | PromiseWord::Eval | PromiseWord::Design) => {
            let study = table
                .row(STUDY)
                .ok_or_else(|| refuse(format!("no {STUDY} lane in the table")))?;
            if !lists(study.head()) {
                return Err(refuse(format!("{STUDY} does not list {repo}")));
            }
            return study.head().name.parse().map_err(Error::Input);
        }
        Some(PromiseWord::Build) => true,
        None => false,
    };
    // A model that accepts any repository is not a default for every file.
    let choices: Vec<_> = table
        .body
        .lanes
        .iter()
        .filter(|row| matches!(row, LaneRow::ModelLane(_)))
        .map(LaneRow::head)
        .filter(|head| lists(head))
        .map(|head| head.name.as_str())
        .filter(|name| !build || (!same(name, STUDY) && !same(name, RULES)))
        .collect();
    match choices.as_slice() {
        [one] => one.parse().map_err(Error::Input),
        [] if build => Err(refuse(format!(
            "no lane besides {STUDY} and {RULES} lists {repo}"
        ))),
        [] => Err(refuse(format!("no lane lists {repo}"))),
        _ => Err(refuse(format!("{} list {repo}", choices.join(", ")))),
    }
}

/// Who does a work card. Gate cards have readers even when they check a study.
pub(crate) fn work_agent(lane: &str) -> &'static str {
    if same(lane, STUDY) || same(lane, "eval") {
        "researcher"
    } else {
        "builder"
    }
}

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

/// The recipe file syntax shared by `submit --adopt` and `packet --with`.
pub(crate) fn recipe_file(arg: &str) -> Result<(RecipeKind, crate::id::Id, &str), String> {
    let form = "<kind>/<id>=<path>";
    let (name, path) = arg
        .split_once('=')
        .filter(|(_, path)| !path.is_empty())
        .ok_or(form)?;
    let (kind, id) = name.split_once('/').ok_or(form)?;
    let kind = kind.parse().map_err(|why| {
        tracing::debug!(%why, "invalid recipe kind");
        "the kind is template, rule or skill"
    })?;
    Ok((kind, id.parse()?, path))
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

    /// Each engine its kit names: the lane's first, then those in `also`.
    pub(crate) fn engines(&self) -> Vec<EngineRow> {
        // The document gives each kind of row a kit type of its own.
        let (harness, model, effort, also) = match self {
            Self::ModelLane(LaneRowModelLane { kit, .. }) => {
                (&kit.harness, &kit.model, &kit.effort, &kit.also)
            }
            Self::ScriptLane(LaneRowScriptLane { kit: Some(kit), .. }) => {
                (&kit.harness, &kit.model, &kit.effort, &kit.also)
            }
            Self::PersonLane(LaneRowPersonLane { kit: Some(kit), .. }) => {
                (&kit.harness, &kit.model, &kit.effort, &kit.also)
            }
            Self::ScriptLane(_) | Self::PersonLane(_) => return Vec::new(),
        };
        let first = EngineRow {
            harness: harness.clone(),
            model: model.clone(),
            effort: effort.clone(),
        };
        std::iter::once(first).chain(also.iter().cloned()).collect()
    }
}

/// Which of `lane`'s engines the API starts a card on: the one whose model the card names. A
/// card that names none, a gate or bug card, a card on another lane and a model the lane
/// doesn't list all give the lane's first.
pub(crate) fn engine_of<'a>(
    mut models: impl Iterator<Item = &'a str>,
    lane: &str,
    view: &CardView,
) -> usize {
    let RoleView::WorkView(work) = &view.detail.role else {
        return 0;
    };
    work.model
        .as_deref()
        .filter(|_| crate::id::same(&view.line.lane, lane))
        .and_then(|named| models.position(|model| model == named))
        .unwrap_or(0)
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

/// Why a kit may not name `model`: Claude Code also takes aliases, and an alias's model
/// changes with no edit here. Every full Claude model ID starts `claude-` and no alias does.
/// Codex takes a model's name as given and has no aliases.
pub(crate) fn alias(harness: &str, model: &str) -> Option<String> {
    (harness == "claude-print" && !model.starts_with("claude-")).then(|| {
        format!(
            "model {model} is not a full Claude model ID: write it in full, such as claude-opus-5-6"
        )
    })
}

/// Every alias the rows' kits name, first engines and `also` ones.
fn aliases(lanes: &[LaneRow]) -> Vec<String> {
    lanes
        .iter()
        .enumerate()
        .flat_map(|(n, row)| {
            let lane = &row.head().name;
            row.engines()
                .into_iter()
                .filter_map(|engine| alias(&engine.harness, &engine.model))
                .map(move |why| format!("lane row {} ({lane}): {why}", n + 1))
        })
        .collect()
}

/// Reads a lane table's text; `name` says where it came from. Every recipe a row names
/// has a file, every file is named, and no `claude-print` engine names a model alias.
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
    let aliases = aliases(&lanes);
    if !aliases.is_empty() {
        return Err(Error::Input(aliases.join("; ")));
    }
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
        body: LanesBody {
            lanes,
            // Only apply has a published commit to take the reason from.
            reason: None,
        },
    })
}

#[cfg(test)]
pub mod tests {
    use super::{CardView, Lanes, engine_of, parse};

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
lane = { name = "disputes", asks = 0, preflight = false, after = [], adopts = false }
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

    /// `TABLE` with lane-a's kit on `harness` and `model`, and a second engine in `also`.
    fn engines(harness: &str, model: &str, also: (&str, &str)) -> String {
        let (also_harness, also_model) = also;
        TABLE.replace(
            r#"harness = "codex", model = "model-a", effort = "high","#,
            &format!(
                r#"harness = "{harness}", model = "{model}", effort = "high", also = [{{ harness = "{also_harness}", model = "{also_model}", effort = "low" }}],"#
            ),
        )
    }

    #[test]
    fn a_claude_kit_names_its_models_in_full() {
        let refused = |table: &str| read(table).unwrap_err().to_string();
        let full = ("claude-print", "claude-opus-5-6");
        let first = refused(&engines("claude-print", "opus", full));
        assert_eq!(
            first,
            "lane row 1 (lane-a): model opus is not a full Claude model ID: \
             write it in full, such as claude-opus-5-6"
        );
        let also = refused(&engines(full.0, full.1, ("claude-print", "opusplan")));
        assert!(
            also.starts_with("lane row 1 (lane-a): model opusplan "),
            "{also}"
        );
        // Every alias is named at once, and a person's kit is a kit too.
        let person = r#"kit = { harness = "claude-print", model = "opus[1m]", effort = "high", recipe = { template = "frame", rules = [], skills = [] } }"#;
        let both = refused(
            &engines("claude-print", "opus", ("claude-print", "sonnet"))
                .replace("kit = false", person),
        );
        for named in [
            "row 1 (lane-a): model opus ",
            "row 1 (lane-a): model sonnet ",
            "row 2 (disputes): model opus[1m] ",
        ] {
            assert!(both.contains(named), "{both}");
        }
    }

    #[test]
    fn full_claude_ids_and_any_codex_model_are_read() {
        for table in [
            engines("claude-print", "claude-opus-5-6", ("codex-exec", "opus")),
            engines(
                "codex-exec",
                "anything",
                ("claude-print", "claude-sonnet-5-6"),
            ),
        ] {
            read(&table).unwrap();
        }
    }

    #[test]
    fn only_a_work_card_on_the_lane_picks_an_engine_after_the_first() {
        let view = |lane: &str, role: serde_json::Value| -> CardView {
            serde_json::from_value(serde_json::json!({
                "detail": {
                    "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
                    "edits": 0, "generation": 0, "notes": [], "submissions": 0, "role": role,
                    "seat": {"band": "gate", "position": 1}, "standing": {"kind": "planned"}
                },
                "line": {"card": "a", "lane": lane, "stale": [], "state": "planned",
                    "waits_on": []},
                "history": [], "lineage": "l-1"
            }))
            .unwrap()
        };
        let work = |model: Option<&str>| {
            let mut role = serde_json::json!({"kind": "work", "pin": 1, "moves": 0,
                "file": {"reference": "cmrn:demo:card/a@0", "hash": "00"},
                "commits": [], "relies_on": []});
            if let Some(model) = model {
                role["model"] = model.into();
            }
            role
        };
        let gate = serde_json::json!({"kind": "preflight", "pin": 1});
        for (lane, role, expected) in [
            ("Build", work(Some("second")), 1),
            ("build", work(Some("first")), 0),
            ("build", work(Some("unlisted")), 0),
            ("build", work(None), 0),
            ("build", gate, 0),
            ("elsewhere", work(Some("second")), 0),
        ] {
            // The third runs the second's model at another effort, and is never reached.
            let models = ["first", "second", "second"].into_iter();
            let said = format!("{lane} {role}");
            assert_eq!(
                engine_of(models, "build", &view(lane, role)),
                expected,
                "{said}"
            );
        }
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

    /// Class H: a row's table written as the array of its values is refused. The array has a value
    /// for each limit the document gives, because serde refuses any other length by itself.
    #[test]
    fn a_table_written_as_an_array_is_refused() {
        let document: serde_json::Value = serde_json::from_str(crate::api::DOCUMENT).unwrap();
        let limits = document["components"]["schemas"]["LimitsRow"]["properties"]
            .as_object()
            .unwrap();
        let table = TABLE.replace(
            "limits = { capacity = 1, lease = 3600, attempts = 3 }",
            &format!("limits = {:?}", vec![3; limits.len()]),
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
