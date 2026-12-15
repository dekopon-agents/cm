//! Whether this cm reads every answer the live API can send, judged from the two OpenAPI
//! documents: the one this cm was built from and the one the API serves at `/openapi.json`.
//!
//! A client learns a field before the API sends it, so the rule is one-sided (ruling 144),
//! on every route this cm's document has; `info` is never read:
//! - every path and method this cm has, the API has;
//! - for each object schema both have, by name and inline: every property the API lists,
//!   this cm lists, since it refuses a key it does not know (ruling 140); and every property
//!   this cm requires, the API requires;
//! - for each enum both have, every value the API lists, this cm lists, and so for the named
//!   variants of a union;
//! - every named schema the API's answers on those routes reach, this cm's document has.
//!
//! Not judged: a property whose type or nullability differs, and an inline union variant.

use std::collections::BTreeSet;

use progenitor_client::ClientInfo;
use serde_json::{Map, Value};

use crate::Ctx;
use crate::api;
use crate::error::Error;

const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];
const SCHEMAS: &str = "#/components/schemas/";

/// Reads the live API's document, without a token, and refuses when this cm cannot read
/// every answer it can send.
pub async fn check(ctx: &Ctx) -> Result<(), Error> {
    let ours: Value =
        serde_json::from_str(api::DOCUMENT).map_err(|e| Error::Input(e.to_string()))?;
    let live = live().await?;
    let refusals = refusals(&ours, &live);
    if !refusals.is_empty() {
        return Err(Error::Incompatible(refusals));
    }
    let routes = routes(&ours).count();
    ctx.show(
        &serde_json::json!({"accepted": true, "routes": routes}),
        || format!("this cm reads every answer the API sends on its {routes} routes"),
    )
}

async fn live() -> Result<Value, Error> {
    const OPERATION: &str = "GET /openapi.json";
    let client = api::client(None)?;
    let url = format!("{}/openapi.json", client.baseurl());
    let answer = (client.client().get(url).send().await)
        .map_err(|e| Error::Unreachable(e.without_url().to_string()))?;
    let status = answer.status();
    let body =
        (answer.bytes().await).map_err(|e| Error::Unreachable(e.without_url().to_string()))?;
    if status.is_server_error() {
        return Err(Error::Unavailable(format!("{OPERATION}: status {status}")));
    }
    if !status.is_success() {
        return Err(Error::BadReply {
            operation: OPERATION,
            why: format!("status {status}"),
        });
    }
    serde_json::from_slice(&body).map_err(|e| Error::BadReply {
        operation: OPERATION,
        why: e.to_string(),
    })
}

/// Every reason `ours` cannot read what `live` sends, sorted; none when it can.
pub fn refusals<'a>(ours: &'a Value, live: &'a Value) -> Vec<String> {
    let mut found = BTreeSet::new();
    let none = Map::new();
    let schemas = |document: &'a Value| document["components"]["schemas"].as_object();
    let (our_schemas, live_schemas) = (
        schemas(ours).unwrap_or(&none),
        schemas(live).unwrap_or(&none),
    );
    let mut reached = BTreeSet::new();
    for (path, method) in routes(ours) {
        match live["paths"][path].get(method) {
            None => {
                found.insert(format!(
                    "{} {path}: the API has no such route",
                    method.to_uppercase()
                ));
            }
            Some(operation) => refs(&operation["responses"], &mut reached),
        }
    }
    // Close over the live document: what an answer names, and what that names in turn.
    let mut pending: Vec<String> = reached.iter().cloned().collect();
    while let Some(name) = pending.pop() {
        let mut more = BTreeSet::new();
        if let Some(schema) = live_schemas.get(&name) {
            refs(schema, &mut more);
        }
        pending.extend(more.difference(&reached).cloned());
        reached.extend(more);
    }
    for name in reached.iter().filter(|n| !our_schemas.contains_key(*n)) {
        found.insert(format!(
            "{name}: the API's answers use it, and this cm does not know it"
        ));
    }
    for (name, our) in our_schemas {
        if let Some(theirs) = live_schemas.get(name) {
            compare(our, theirs, name, &mut found);
        }
    }
    found.into_iter().collect()
}

fn routes(document: &Value) -> impl Iterator<Item = (&str, &str)> {
    (document["paths"].as_object().into_iter().flatten()).flat_map(|(path, item)| {
        (METHODS.iter())
            .filter(|m| item.get(**m).is_some())
            .map(move |m| (path.as_str(), *m))
    })
}

/// The named schemas `value` refers to, anywhere inside it.
fn refs(value: &Value, into: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(name) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix(SCHEMAS))
            {
                into.insert(name.to_owned());
            }
            map.values().for_each(|v| refs(v, into));
        }
        Value::Array(items) => items.iter().for_each(|v| refs(v, into)),
        _ => {}
    }
}

fn compare(ours: &Value, live: &Value, at: &str, found: &mut BTreeSet<String>) {
    let names = |schema: &Value, key: &str| -> BTreeSet<String> {
        (schema[key].as_array().into_iter().flatten())
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    if let (Some(our), Some(their)) = (
        ours["properties"].as_object(),
        live["properties"].as_object(),
    ) {
        for key in their.keys().filter(|k| !our.contains_key(*k)) {
            found.insert(format!(
                "{at}: the API sends `{key}`, which this cm does not know"
            ));
        }
        let required = names(live, "required");
        for key in names(ours, "required").difference(&required) {
            found.insert(format!(
                "{at}: this cm requires `{key}`, which the API may leave out"
            ));
        }
        for (key, our) in our {
            if let Some(their) = their.get(key) {
                compare(our, their, &format!("{at}.{key}"), found);
            }
        }
    }
    if let (Some(our), Some(their)) = (ours["enum"].as_array(), live["enum"].as_array()) {
        for value in their.iter().filter(|v| !our.contains(v)) {
            found.insert(format!(
                "{at}: the API sends {value}, which this cm does not know"
            ));
        }
    }
    for union in ["anyOf", "oneOf"] {
        let variants = |schema: &Value| -> BTreeSet<String> {
            let mut names = BTreeSet::new();
            for variant in schema[union].as_array().into_iter().flatten() {
                if let Some(name) = variant["$ref"].as_str() {
                    names.insert(name.trim_start_matches(SCHEMAS).to_owned());
                }
            }
            names
        };
        if ours.get(union).is_some() && live.get(union).is_some() {
            for name in variants(live).difference(&variants(ours)) {
                found.insert(format!(
                    "{at}: the API sends the variant {name}, which this cm does not know"
                ));
            }
        }
    }
    if let (Some(our), Some(their)) = (ours.get("items"), live.get("items")) {
        compare(our, their, &format!("{at}[]"), found);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::refusals;

    fn ours() -> Value {
        serde_json::from_str(crate::api::DOCUMENT).unwrap()
    }

    fn claim_view(document: &mut Value) -> &mut Value {
        &mut document["components"]["schemas"]["StateView_ClaimView"]
    }

    #[test]
    fn an_enum_value_inline_or_a_variant_the_client_lacks_is_refused() {
        let mut live = ours();
        claim_view(&mut live)["properties"]["kind"]["enum"] = json!(["working", "held"]);
        let schemas = &mut live["components"]["schemas"];
        schemas["StateView_HeldView"] = schemas["StateView_ClaimView"].clone();
        schemas["StateView"]["anyOf"]
            .as_array_mut()
            .unwrap()
            .push(json!({"$ref": "#/components/schemas/StateView_HeldView"}));
        let found = refusals(&ours(), &live);
        assert_eq!(
            found,
            [
                "StateView: the API sends the variant StateView_HeldView, which this cm does not know",
                "StateView_ClaimView.kind: the API sends \"held\", which this cm does not know",
                "StateView_HeldView: the API's answers use it, and this cm does not know it",
            ]
        );
    }

    #[test]
    fn a_schema_only_a_route_this_cm_lacks_uses_is_not_its_concern() {
        let mut live = ours();
        live["components"]["schemas"]["Elsewhere"] = json!({"type": "object", "properties": {}});
        live["paths"]["/v1/elsewhere"] = json!({"get": {"responses": {"200": {"content":
            {"application/json": {"schema": {"$ref": "#/components/schemas/Elsewhere"}}}}}}});
        assert!(refusals(&ours(), &live).is_empty());
    }
}
