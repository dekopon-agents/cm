//! The generated types refuse a key the document does not give, but serde's error for
//! a union names no key. This walks an answer against the document itself and names
//! the first key it does not know, with its path.

use serde_json::Value;

use crate::api::DOCUMENT;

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
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return;
            };
            let closed = schema["additionalProperties"] == Value::Bool(false);
            for (key, inner) in map {
                match properties.get(key) {
                    Some(property) => {
                        unknown(document, property, inner, &format!("{at}.{key}"), keys)
                    }
                    None if closed => keys.push(format!("{at}.{key}")),
                    None => {}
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
    use super::unknown_key;

    #[test]
    fn an_extra_key_is_named_with_its_path() {
        let health = br#"{"version":"0.1.0","schema":1,"min_client":"0.20.0","extra":1}"#;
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
        let health = br#"{"version":"0.1.0","schema":1,"min_client":"0.20.0"}"#;
        assert_eq!(unknown_key("get_health", health), None);
    }
}
