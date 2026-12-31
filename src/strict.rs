//! The generated types refuse a key the document does not give, but serde's error for
//! a union names no key. This walks an answer against the document itself and names
//! the first key it does not know, with its path.
//!
//! serde reads more than one form into a type: an array into a struct by field order
//! (`["accept",[]]` for `{"verdict":"accept","findings":[]}`), and a one-key object holding
//! `null` into a unit variant (`{"accept":null}` for `"accept"`). So every decode of JSON from
//! outside cm writes what it read back to JSON and requires the value it was given, by value,
//! so key order does not count (the service's exact read-back, ruling 172). An absent key, a
//! `null` and `[]` are the same value: an `Option` or a list holding none, which the generated
//! types may leave out. [`from_slice`], [`from_value`] and
//! [`exact`] also refuse a key the type does not read. [`subset`] is for writers cm does not
//! control, `gh` and a worker's harness, which may add keys cm never reads; every key cm
//! does read must still come back as it was given.

use serde::Serialize;
use serde::de::{DeserializeOwned, Error as _};
use serde_json::Value;

use crate::api::DOCUMENT;

/// `serde_json::from_slice`, refusing JSON that what was read does not write back.
pub fn from_slice<T: DeserializeOwned + Serialize>(text: &[u8]) -> serde_json::Result<T> {
    let read = serde_json::from_slice(text)?;
    back(read, &serde_json::from_slice(text)?, false)
}

/// [`from_slice`] for a writer that may add keys cm does not read.
pub fn subset<T: DeserializeOwned + Serialize>(text: &[u8]) -> serde_json::Result<T> {
    let read = serde_json::from_slice(text)?;
    back(read, &serde_json::from_slice(text)?, true)
}

/// `serde_json::from_value`, refusing JSON that what was read does not write back.
pub fn from_value<T: DeserializeOwned + Serialize>(given: Value) -> serde_json::Result<T> {
    back(T::deserialize(&given)?, &given, false)
}

/// `read`, when it writes back as `given`, the JSON it was read from.
pub fn exact<T: Serialize>(read: T, given: &Value) -> serde_json::Result<T> {
    back(read, given, false)
}

fn back<T: Serialize>(read: T, given: &Value, open: bool) -> serde_json::Result<T> {
    match differs(&serde_json::to_value(&read)?, given, open, "$") {
        Some(why) => Err(serde_json::Error::custom(why)),
        None => Ok(read),
    }
}

/// The first place `given` is not `read`; with `open`, a key only `given` has is skipped.
fn differs(read: &Value, given: &Value, open: bool, at: &str) -> Option<String> {
    let kind = |v: &Value| match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    };
    match (read, given) {
        (Value::Object(read), Value::Object(given)) => (given.keys())
            .chain(read.keys().filter(|key| !given.contains_key(*key)))
            .find_map(|key| {
                let at = format!("{at}.{key}");
                let none = |v: &Value| v.is_null() || v.as_array().is_some_and(Vec::is_empty);
                match (read.get(key), given.get(key)) {
                    (Some(read), Some(given)) => differs(read, given, open, &at),
                    (None, Some(v)) | (Some(v), None) if none(v) => None,
                    (None, Some(_)) if open => None,
                    (None, Some(_)) => Some(format!("{at} is a key cm does not read")),
                    _ => Some(format!("{at} is absent where cm reads a value")),
                }
            }),
        (Value::Array(read), Value::Array(given)) if read.len() == given.len() => (read.iter())
            .zip(given)
            .enumerate()
            .find_map(|(i, (read, given))| differs(read, given, open, &format!("{at}[{i}]"))),
        _ if read == given => None,
        _ if kind(read) == kind(given) => Some(format!("{at} does not read back as written")),
        _ => Some(format!(
            "{at} is {} where {} belongs",
            kind(given),
            kind(read)
        )),
    }
}

const JSON: &str = "application/json; charset=utf-8";

/// The first key in `body` that `operation`'s answer, or a refusal, does not give. The
/// body is read against whichever of the two it has fewer unknown keys for.
pub fn unknown_key(operation: &str, body: &[u8]) -> Option<String> {
    let document: Value = serde_json::from_str(DOCUMENT).ok()?;
    let body: Value = serde_json::from_slice(body).ok()?;
    let responses = document["paths"]
        .as_object()?
        .values()
        .filter_map(Value::as_object)
        .flat_map(|item| item.values())
        .find(|op| op["operationId"] == operation)
        .map(|op| &op["responses"])?;
    let read = |status: &str| {
        let mut keys = Vec::new();
        unknown(
            &document,
            &responses[status]["content"][JSON]["schema"],
            &body,
            "$",
            &mut keys,
        );
        keys
    };
    let (answer, refusal) = (read("200"), read("default"));
    let keys = match refusal.len() < answer.len() {
        true => refusal,
        false => answer,
    };
    keys.into_iter().next()
}

/// The schema a `$ref` names, or the schema itself.
pub fn resolve<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
    match schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/components/schemas/"))
    {
        Some(name) => &document["components"]["schemas"][name],
        None => schema,
    }
}

/// For a union, the variant its discriminator names in `value`.
pub fn variant<'a>(document: &'a Value, schema: &'a Value, value: &Value) -> Option<&'a Value> {
    let discriminator = schema.get("discriminator")?;
    let tag = value
        .get(discriminator["propertyName"].as_str()?)?
        .as_str()?;
    let target = discriminator["mapping"][tag].as_str()?;
    let name = target.strip_prefix("#/components/schemas/")?;
    Some(&document["components"]["schemas"][name])
}

/// Every key under `value` that `schema` does not give, in document order.
fn unknown(document: &Value, schema: &Value, value: &Value, at: &str, keys: &mut Vec<String>) {
    let schema = resolve(document, schema);
    if schema.get("anyOf").is_some() {
        match variant(document, schema, value) {
            Some(variant) => unknown(document, variant, value, at, keys),
            // No variant for its tag, so the union gives none of its keys.
            None => keys.extend(
                value
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(key, _)| format!("{at}.{key}")),
            ),
        }
        return;
    }
    match value {
        Value::Object(map) => {
            // UntilBody is an untagged choice between a word and an object.
            if let Some(choices) = schema["oneOf"].as_array()
                && let Some(object) = choices
                    .iter()
                    .map(|s| resolve(document, s))
                    .find(|s| s["type"] == "object")
            {
                return unknown(document, object, value, at, keys);
            }
            for (key, inner) in map {
                let property = schema["properties"]
                    .get(key)
                    .unwrap_or(&schema["additionalProperties"]);
                match property {
                    Value::Object(_) => {
                        unknown(document, property, inner, &format!("{at}.{key}"), keys)
                    }
                    Value::Bool(false) => keys.push(format!("{at}.{key}")),
                    _ => {}
                }
            }
        }
        Value::Array(items) => {
            for (i, inner) in items.iter().enumerate() {
                unknown(
                    document,
                    &schema["items"],
                    inner,
                    &format!("{at}[{i}]"),
                    keys,
                );
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{from_slice, subset, unknown_key};
    use serde::{Deserialize, Serialize};

    #[derive(Deserialize, Serialize, Debug, PartialEq)]
    #[serde(rename_all = "lowercase")]
    enum Word {
        Accept,
        Fix,
    }

    /// No `deny_unknown_fields`, so only the read-back refuses a key it does not read.
    #[derive(Deserialize, Serialize, Debug, PartialEq)]
    struct Judged {
        verdict: Word,
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rows: Vec<String>,
    }

    /// Review 7's R7-1: the rule is the read-back, whatever lenient form serde takes.
    #[test]
    fn only_what_writes_back_as_given_is_read() {
        let refused = |text: &str| {
            from_slice::<Judged>(text.as_bytes())
                .unwrap_err()
                .to_string()
        };
        let accept = Judged {
            verdict: Word::Accept,
            note: None,
            rows: Vec::new(),
        };
        for text in [
            r#"{"verdict":"accept"}"#,
            r#"{"verdict":"accept","note":null,"rows":[]}"#,
        ] {
            assert_eq!(
                from_slice::<Judged>(text.as_bytes()).unwrap(),
                accept,
                "{text}"
            );
        }
        let unit = r#"{"verdict":{"accept":null}}"#;
        assert!(refused(unit).contains("$.verdict is an object where a string belongs"));
        assert!(refused(r#"["accept",null]"#).contains("$ is an array where an object belongs"));
        let extra = r#"{"verdict":"fix","by":"gh"}"#;
        assert!(refused(extra).contains("$.by is a key cm does not read"));
        assert_eq!(
            subset::<Judged>(extra.as_bytes()).unwrap().verdict,
            Word::Fix
        );
        assert!(subset::<Judged>(unit.as_bytes()).is_err());
    }

    #[test]
    fn an_extra_key_is_named_with_its_path() {
        let health = br#"{"version":"0.1.0","schema":1,"open":[],"min_client":"0.20.0","extra":1}"#;
        assert_eq!(
            unknown_key("get_health", health).as_deref(),
            Some("$.extra")
        );
        let claim = br#"{"kind":"capped","repeated":false,"bugs":[],"surprise":true}"#;
        assert_eq!(unknown_key("claim", claim).as_deref(), Some("$.surprise"));
    }

    #[test]
    fn a_refusal_with_an_extra_key_is_named_too() {
        let problem = br#"{"code":"no_such_card","sentence":"no","why":"x"}"#;
        assert_eq!(unknown_key("get_card", problem).as_deref(), Some("$.why"));
    }

    #[test]
    fn a_known_answer_names_nothing() {
        let health = br#"{"version":"0.1.0","schema":1,"open":[],"min_client":"0.20.0"}"#;
        assert_eq!(unknown_key("get_health", health), None);
    }

    /// Newer servers send a working card's claim id; older ones leave it out.
    #[test]
    fn a_working_claim_reads_with_or_without_its_id() {
        use crate::api::types::StateView;
        let read = |given: serde_json::Value| match super::from_value::<StateView>(given) {
            Ok(StateView::ClaimView(claim)) => claim.claim,
            other => panic!("not a working claim: {other:?}"),
        };
        let with = serde_json::json!(
            {"kind":"working","claim":"c-1","generation":1,"cut":false,"launch":"l-1"}
        );
        let without = serde_json::json!(
            {"kind":"working","generation":1,"cut":false,"launch":"l-1"}
        );
        assert_eq!(read(with).as_deref(), Some("c-1"));
        assert_eq!(read(without), None);
    }
}
