//! Whether this cm reads every answer the live API can send, judged from the two OpenAPI
//! documents: the one this cm was built from and the one the API serves at `/openapi.json`.
//!
//! A client learns a field before the API sends it, so the rule is one-sided (ruling 144),
//! on every route this cm's document has; `info` is never read:
//! - every path and method this cm has, the API has, with an answer;
//! - each answer the API gives on those routes, this cm has (by status, else `default`), and
//!   the two schemas are compared where they are used, each `$ref` resolved in its own
//!   document, through properties, items and the named variants of a union;
//! - in each pair of object schemas so compared, and in each object schema both documents
//!   name alike: every property the API lists, this cm lists, since it refuses a key it does
//!   not know (ruling 140); and every property this cm requires, the API requires;
//! - in each pair of enums, every value the API lists, this cm lists; a value the API sends
//!   unconstrained where this cm has an enum, a `null` where this cm has none, and a JSON
//!   type this cm does not read are refused too;
//! - every `$ref` the API's answers on those routes reach resolves in the API's document, and
//!   every named schema among them, this cm's document has.
//!
//! Not judged: an inline (non-`$ref`) union variant, a union on one side only, and a
//! discriminator mapping beyond the variants' own `kind` enums.

use std::collections::{BTreeSet, HashSet};

use progenitor_client::ClientInfo;
use serde_json::Value;

use crate::Ctx;
use crate::api;
use crate::error::Error;

const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];
const SCHEMAS: &str = "#/components/schemas/";
/// A `$ref` chain longer than this loops.
const HOPS: usize = 32;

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

/// Every reason `ours` cannot read what `live` sends, sorted, one line each; none when it can.
pub fn refusals(ours: &Value, live: &Value) -> Vec<String> {
    let mut judge = Judge {
        ours,
        live,
        seen: HashSet::new(),
        found: BTreeSet::new(),
    };
    let mut answers = Vec::new();
    for (path, method) in routes(ours) {
        let route = format!("{} {path}", method.to_uppercase());
        match live["paths"].get(path).and_then(|item| item.get(method)) {
            None => judge.refuse(&route, "the API has no such route"),
            Some(operation) => {
                answers.push(&operation["responses"]);
                judge.answers(&route, &ours["paths"][path][method]["responses"], operation);
            }
        }
    }
    judge.reach(answers);
    let live_schemas = &live["components"]["schemas"];
    for (name, our) in (ours["components"]["schemas"].as_object().into_iter()).flatten() {
        if let Some(theirs) = live_schemas.get(name) {
            judge.schema(our, theirs, name);
        }
    }
    judge.found.into_iter().collect()
}

fn routes(document: &Value) -> impl Iterator<Item = (&str, &str)> {
    (document["paths"].as_object().into_iter().flatten()).flat_map(|(path, item)| {
        (METHODS.iter())
            .filter(|m| item.get(**m).is_some())
            .map(move |m| (path.as_str(), *m))
    })
}

/// Follows `node`'s `$ref`s in `document` to what they name: that node and the last
/// reference followed, or the reference that does not resolve.
fn resolve<'a>(
    document: &'a Value,
    mut node: &'a Value,
) -> Result<(&'a Value, Option<&'a str>), &'a str> {
    let mut followed = None;
    for _ in 0..HOPS {
        let Some(reference) = node.get("$ref").and_then(Value::as_str) else {
            return Ok((node, followed));
        };
        node = (reference.strip_prefix('#'))
            .and_then(|pointer| document.pointer(pointer))
            .ok_or(reference)?;
        followed = Some(reference);
    }
    Err(followed.unwrap_or_default())
}

/// Every `$ref` anywhere inside `value`.
fn refs<'a>(value: &'a Value, into: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                into.push(reference);
            }
            map.values().for_each(|v| refs(v, into));
        }
        Value::Array(items) => items.iter().for_each(|v| refs(v, into)),
        _ => {}
    }
}

/// One line, whatever a document's names hold.
fn line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

struct Judge<'a> {
    ours: &'a Value,
    live: &'a Value,
    /// The pairs of schema nodes already compared, by address: a recursive schema ends.
    seen: HashSet<(*const Value, *const Value)>,
    found: BTreeSet<String>,
}

impl<'a> Judge<'a> {
    fn refuse(&mut self, at: &str, why: impl AsRef<str>) {
        self.found.insert(line(&format!("{at}: {}", why.as_ref())));
    }

    /// Each answer `operation` can give on `route`, against this cm's `ours`.
    fn answers(&mut self, route: &str, ours: &'a Value, operation: &'a Value) {
        let Some(theirs) = operation["responses"].as_object().filter(|r| !r.is_empty()) else {
            return self.refuse(route, "the API's document gives it no answer");
        };
        for (status, theirs) in theirs {
            let at = format!("{route} {status}");
            // A reference that does not resolve is refused by `reach`.
            let Ok((theirs, _)) = resolve(self.live, theirs) else {
                continue;
            };
            let Some(our) = ours.get(status).or_else(|| ours.get("default")) else {
                self.refuse(&at, "the API may answer so, and this cm has no such answer");
                continue;
            };
            let our = match resolve(self.ours, our) {
                Ok((our, _)) => our,
                Err(reference) => {
                    self.refuse(&at, format!("this cm's document lacks {reference}"));
                    continue;
                }
            };
            let Some(our_content) = our["content"].as_object() else {
                continue; // this cm reads no body here
            };
            for (media, theirs) in theirs["content"].as_object().into_iter().flatten() {
                let our = (our_content.get(media)).or_else(|| {
                    (our_content.len() == 1)
                        .then(|| our_content.values().next())
                        .flatten()
                });
                match our {
                    None => self.refuse(
                        &at,
                        format!("the API sends {media}, which this cm does not read"),
                    ),
                    Some(our) => self.schema(&our["schema"], &theirs["schema"], &at),
                }
            }
        }
    }

    /// Every reference the API's `answers` reach, closed over the API's document.
    fn reach(&mut self, answers: Vec<&'a Value>) {
        let mut pending = Vec::new();
        answers.into_iter().for_each(|a| refs(a, &mut pending));
        let mut reached = BTreeSet::new();
        while let Some(reference) = pending.pop() {
            if !reached.insert(reference) {
                continue;
            }
            let target = (reference.strip_prefix('#')).and_then(|p| self.live.pointer(p));
            match target {
                None => self.refuse(
                    reference,
                    "the API's answers name it, and its document lacks it",
                ),
                Some(target) => refs(target, &mut pending),
            }
            if let Some(name) = reference.strip_prefix(SCHEMAS)
                && self.ours["components"]["schemas"].get(name).is_none()
            {
                self.refuse(
                    name,
                    "the API's answers use it, and this cm does not know it",
                );
            }
        }
    }

    /// `live` where this cm reads `ours`, both resolved in their own documents; `at` names
    /// the place unless a named schema does.
    fn schema(&mut self, ours: &'a Value, live: &'a Value, at: &str) {
        let (live, live_name) = match resolve(self.live, live) {
            Ok(found) => found,
            Err(reference) => {
                return self.refuse(at, format!("the API's document lacks {reference}"));
            }
        };
        let (ours, our_name) = match resolve(self.ours, ours) {
            Ok(found) => found,
            Err(reference) => {
                return self.refuse(at, format!("this cm's document lacks {reference}"));
            }
        };
        if !self.seen.insert((ours, live)) {
            return;
        }
        let named = |reference: Option<&'a str>| reference.and_then(|r| r.strip_prefix(SCHEMAS));
        let at = named(live_name)
            .or(named(our_name))
            .unwrap_or(at)
            .to_owned();
        self.object(ours, live, &at);
        self.scalar(ours, live, &at);
        for union in ["anyOf", "oneOf"] {
            self.union(ours, live, union, &at);
        }
        if let (Some(our), Some(their)) = (ours.get("items"), live.get("items")) {
            self.schema(our, their, &format!("{at}[]"));
        }
    }

    fn object(&mut self, ours: &'a Value, live: &'a Value, at: &str) {
        let is_object = |schema: &Value| {
            schema["type"] == "object"
                || schema.get("properties").is_some()
                || schema.get("required").is_some()
        };
        if !is_object(ours) && !is_object(live) {
            return;
        }
        // An object without `properties` has none.
        let properties = |schema: &'a Value| schema["properties"].as_object().into_iter().flatten();
        let (our, their) = (&ours["properties"], &live["properties"]);
        let required = |schema: &'a Value| -> BTreeSet<&'a str> {
            (schema["required"].as_array().into_iter().flatten())
                .filter_map(Value::as_str)
                .collect()
        };
        let open = &ours["additionalProperties"];
        if !(open.is_object() || open == &Value::Bool(true)) {
            for (key, _) in properties(live).filter(|(k, _)| our.get(*k).is_none()) {
                self.refuse(
                    at,
                    format!("the API sends `{key}`, which this cm does not know"),
                );
            }
        }
        if open.is_object() && live["additionalProperties"].is_object() {
            self.schema(open, &live["additionalProperties"], &format!("{at}{{}}"));
        }
        for key in required(ours).difference(&required(live)) {
            self.refuse(
                at,
                format!("this cm requires `{key}`, which the API may leave out"),
            );
        }
        for (key, our) in properties(ours) {
            if let Some(their) = their.get(key) {
                self.schema(our, their, &format!("{at}.{key}"));
            }
        }
    }

    fn scalar(&mut self, ours: &Value, live: &Value, at: &str) {
        match (ours["enum"].as_array(), live["enum"].as_array()) {
            (Some(our), Some(their)) => {
                for value in their.iter().filter(|v| !our.contains(v)) {
                    self.refuse(
                        at,
                        format!("the API sends {value}, which this cm does not know"),
                    );
                }
            }
            (Some(_), None) => self.refuse(at, "the API sends any value, and this cm knows a few"),
            _ => {}
        }
        if live["nullable"] == true && ours["nullable"] != true {
            self.refuse(at, "the API may send null, which this cm does not read");
        }
        let (Some(our), Some(their)) = (ours["type"].as_str(), live["type"].as_str()) else {
            return;
        };
        if our != their && !(our == "number" && their == "integer") {
            self.refuse(
                at,
                format!("the API sends {their}, where this cm reads {our}"),
            );
        }
    }

    /// Each named variant of the API's union, against this cm's variant of that name.
    fn union(&mut self, ours: &'a Value, live: &'a Value, union: &str, at: &str) {
        let variants = |schema: &'a Value| -> Vec<(&'a str, &'a Value)> {
            (schema[union].as_array().into_iter().flatten())
                .filter_map(|v| Some((v["$ref"].as_str()?, v)))
                .collect()
        };
        if ours.get(union).is_none() || live.get(union).is_none() {
            return;
        }
        let our = variants(ours);
        for (reference, theirs) in variants(live) {
            match our.iter().find(|(r, _)| *r == reference) {
                Some((_, our)) => self.schema(our, theirs, at),
                None => self.refuse(
                    at,
                    format!(
                        "the API sends the variant {}, which this cm does not know",
                        reference.trim_start_matches(SCHEMAS)
                    ),
                ),
            }
        }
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

    fn schemas(document: &mut Value) -> &mut Value {
        &mut document["components"]["schemas"]
    }

    fn health(document: &mut Value) -> &mut Value {
        &mut document["paths"]["/health"]["get"]["responses"]["200"]["content"]["application/json; charset=utf-8"]
            ["schema"]
    }

    fn with_extra(schema: &Value) -> Value {
        let mut schema = schema.clone();
        schema["properties"]["extra"] = json!({"type": "string"});
        schema
    }

    /// Only the refusals naming `at`, so a test is not tied to every other line.
    fn at(found: &[String], at: &str) -> Vec<String> {
        let prefix = format!("{at}: ");
        found
            .iter()
            .filter(|f| f.starts_with(&prefix))
            .cloned()
            .collect()
    }

    #[test]
    fn a_schema_is_judged_where_it_is_used_inline_or_by_another_name() {
        let mut live = ours();
        let inline = with_extra(&schemas(&mut live)["Health"]);
        *health(&mut live) = inline;
        assert_eq!(
            refusals(&ours(), &live),
            ["Health: the API sends `extra`, which this cm does not know"]
        );

        let mut live = ours();
        let submission = with_extra(&schemas(&mut live)["SubmissionView"]);
        schemas(&mut live)["StateView_OpenView"]["properties"]["submission"] = submission;
        assert_eq!(
            refusals(&ours(), &live),
            ["SubmissionView: the API sends `extra`, which this cm does not know"]
        );

        let mut live = ours();
        let lane = with_extra(&schemas(&mut live)["LaneDemand"]);
        schemas(&mut live)["Demand"]["properties"]["lanes"]["items"] = lane;
        assert_eq!(
            refusals(&ours(), &live),
            ["LaneDemand: the API sends `extra`, which this cm does not know"]
        );

        let mut live = ours();
        *health(&mut live) = json!({"$ref": "#/components/schemas/Board"});
        let found = refusals(&ours(), &live);
        assert!(!at(&found, "Board").is_empty(), "{found:?}");
    }

    #[test]
    fn a_reusable_answer_is_followed_to_its_schema() {
        let mut live = ours();
        let v2 = with_extra(&schemas(&mut live)["Health"]);
        schemas(&mut live)["HealthV2"] = v2;
        let answer = live["paths"]["/health"]["get"]["responses"]["200"].clone();
        live["components"]["responses"]["HealthResponse"] = answer;
        live["components"]["responses"]["HealthResponse"]["content"]["application/json; charset=utf-8"]
            ["schema"] = json!({"$ref": "#/components/schemas/HealthV2"});
        live["paths"]["/health"]["get"]["responses"]["200"] =
            json!({"$ref": "#/components/responses/HealthResponse"});
        assert_eq!(
            refusals(&ours(), &live),
            [
                "HealthV2: the API sends `extra`, which this cm does not know",
                "HealthV2: the API's answers use it, and this cm does not know it",
            ]
        );
    }

    #[test]
    fn an_object_without_properties_lacks_every_property_this_cm_requires() {
        let mut live = ours();
        schemas(&mut live)["Health"] = json!({"type": "object", "additionalProperties": false});
        assert_eq!(
            refusals(&ours(), &live),
            [
                "Health: this cm requires `min_client`, which the API may leave out",
                "Health: this cm requires `open`, which the API may leave out",
                "Health: this cm requires `schema`, which the API may leave out",
                "Health: this cm requires `version`, which the API may leave out",
            ]
        );
    }

    #[test]
    fn an_incomplete_document_is_refused() {
        let mut live = ours();
        schemas(&mut live).as_object_mut().unwrap().remove("Health");
        let found = refusals(&ours(), &live);
        assert!(
            found.contains(&"#/components/schemas/Health: the API's answers name it, and its document lacks it".to_owned()),
            "{found:?}"
        );

        let mut live = ours();
        live["components"] = json!({});
        assert!(!refusals(&ours(), &live).is_empty());

        let mut live = ours();
        live["paths"]["/health"]["get"]
            .as_object_mut()
            .unwrap()
            .remove("responses");
        assert_eq!(
            refusals(&ours(), &live),
            ["GET /health: the API's document gives it no answer"]
        );
    }

    #[test]
    fn a_type_null_or_open_value_this_cm_cannot_read_is_refused() {
        let mut live = ours();
        let health = &mut schemas(&mut live)["Health"]["properties"];
        health["version"] = json!({"type": "integer"});
        health["min_client"]["nullable"] = json!(true);
        claim_view(&mut live)["properties"]["kind"] = json!({"type": "string"});
        assert_eq!(
            refusals(&ours(), &live),
            [
                "Health.min_client: the API may send null, which this cm does not read",
                "Health.version: the API sends integer, where this cm reads string",
                "StateView_ClaimView.kind: the API sends any value, and this cm knows a few",
            ]
        );
    }

    #[test]
    fn a_name_with_a_line_break_stays_on_one_line() {
        let mut live = ours();
        claim_view(&mut live)["properties"]["a\nb"] = json!({"type": "string"});
        assert_eq!(
            refusals(&ours(), &live),
            ["StateView_ClaimView: the API sends `a\\nb`, which this cm does not know"]
        );
    }
}
