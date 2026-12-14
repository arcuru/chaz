//! Bounded JSON output contracts for agent replies.

use std::collections::HashSet;
use std::fmt::Write as _;

use eidetica::{Transaction, store::Table};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const STORE: &str = "spawn_output_contracts";
const VERSION: u32 = 1;
const MAX_SCHEMA_BYTES: usize = 4096;
const MAX_SCHEMA_DEPTH: usize = 8;
const MAX_REPLY_BYTES: usize = 16384;

#[derive(Clone, Debug)]
pub(crate) struct Contract {
    schema: Value,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredContract {
    version: u32,
    schema: Value,
}

pub(crate) async fn stage(
    txn: &Transaction,
    directive: &str,
    contract: Option<&Contract>,
) -> anyhow::Result<()> {
    if let Some(contract) = contract {
        txn.get_store::<Table<StoredContract>>(STORE)
            .await?
            .set(
                directive,
                StoredContract {
                    version: VERSION,
                    schema: contract.schema.clone(),
                },
            )
            .await?;
    }
    Ok(())
}

pub(crate) async fn read(txn: &Transaction, directive: &str) -> anyhow::Result<Option<Contract>> {
    match txn
        .get_store::<Table<StoredContract>>(STORE)
        .await?
        .get(directive)
        .await
    {
        Ok(record) => {
            anyhow::ensure!(
                record.version == VERSION,
                "unsupported spawn output contract version"
            );
            parse(Some(&record.schema))
                .map_err(|error| anyhow::anyhow!("invalid stored spawn output contract: {error}"))
        }
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn parameter() -> Value {
    serde_json::json!({
        "type": "object",
        "description": "Optional bounded JSON schema for one final JSON object. Supports type, properties, required, additionalProperties (boolean), and items. Returns artifact or contract_error on observation."
    })
}

pub(crate) fn parse(schema: Option<&Value>) -> Result<Option<Contract>, String> {
    let Some(schema) = schema else {
        return Ok(None);
    };
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err("output schema root must have type object".into());
    }
    // Count schema nodes along each path, including the root, not keyword containers.
    check_schema(schema, 1)?;
    if schema.to_string().len() > MAX_SCHEMA_BYTES {
        return Err(format!("output schema exceeds {MAX_SCHEMA_BYTES} bytes"));
    }
    Ok(Some(Contract {
        schema: schema.clone(),
    }))
}

impl Contract {
    pub(crate) fn schema(&self) -> &Value {
        &self.schema
    }

    pub(crate) fn instruct(&self, directive: &mut String) {
        write!(
            directive,
            "\n\nReply with only one JSON object matching this schema. Do not include Markdown, code fences, or any other text.\n{}\n",
            self.schema()
        )
        .expect("writing to a String cannot fail");
    }

    pub(crate) fn validate(&self, reply: Option<&str>) -> Result<Value, &'static str> {
        let reply = reply.ok_or("empty_reply")?;
        if reply.len() > MAX_REPLY_BYTES {
            return Err("too_large");
        }
        if reply.trim().is_empty() {
            return Err("empty_reply");
        }
        let value = serde_json::from_str(reply).map_err(|_| "invalid_json")?;
        if !matches_schema(self.schema(), &value) {
            return Err("schema_mismatch");
        }
        Ok(value)
    }
}

fn check_schema(schema: &Value, depth: usize) -> Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!("output schema exceeds depth {MAX_SCHEMA_DEPTH}"));
    }
    let node = schema.as_object().ok_or("schema node must be an object")?;
    let kind = node.get("type").and_then(Value::as_str);
    let allowed: &[&str] = match kind {
        Some("object") => &["properties", "required", "additionalProperties"],
        Some("array") => &["items"],
        Some("string" | "boolean" | "integer" | "number") => &[],
        _ => return Err("schema node must declare a supported type".into()),
    };
    for key in node.keys() {
        if key != "type" && !allowed.contains(&key.as_str()) {
            return Err(format!("unsupported schema keyword {key:?}"));
        }
    }
    if kind == Some("array") {
        let items = node.get("items").ok_or("array schema requires items")?;
        return check_schema(items, depth + 1);
    }
    let properties = node
        .get("properties")
        .map(|value| value.as_object().ok_or("properties must be an object"))
        .transpose()?;
    if let Some(required) = node.get("required") {
        let mut seen = HashSet::new();
        for name in required.as_array().ok_or("required must be an array")? {
            let name = name.as_str().ok_or("required names must be strings")?;
            if !properties.is_some_and(|props| props.contains_key(name)) || !seen.insert(name) {
                return Err("required names must be unique and declared in properties".into());
            }
        }
    }
    if node
        .get("additionalProperties")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err("additionalProperties must be a boolean".into());
    }
    if let Some(properties) = properties {
        for child in properties.values() {
            check_schema(child, depth + 1)?;
        }
    }
    Ok(())
}

// Only schemas accepted by check_schema reach this function.
fn matches_schema(schema: &Value, value: &Value) -> bool {
    match schema["type"].as_str() {
        Some("string") => value.is_string(),
        Some("boolean") => value.is_boolean(),
        Some("integer") => value.as_f64().is_some_and(|n| n.fract() == 0.0),
        Some("number") => value.is_number(),
        Some("array") => value.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|item| matches_schema(&schema["items"], item))
        }),
        Some("object") => value.as_object().is_some_and(|object| {
            let has_required = schema["required"].as_array().is_none_or(|required| {
                required
                    .iter()
                    .all(|name| name.as_str().is_some_and(|name| object.contains_key(name)))
            });
            has_required
                && object
                    .iter()
                    .all(|(key, value)| match schema["properties"].get(key) {
                        Some(child) => matches_schema(child, value),
                        None => schema["additionalProperties"].as_bool().unwrap_or(true),
                    })
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn checks_nested_objects_arrays_and_primitive_types() {
        let schema = json!({
            "type": "object",
            "properties": {
                "records": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"}, "active": {"type": "boolean"},
                        "count": {"type": "integer"}, "score": {"type": "number"}
                    },
                    "required": ["name", "active", "count"],
                    "additionalProperties": false
                }}
            },
            "required": ["records"]
        });
        let contract = parse(Some(&schema)).unwrap().unwrap();
        let mut valid = json!({
            "records": [{"name": "a", "active": true, "count": 2.0, "score": 1.5}],
            "extra": null
        });
        assert_eq!(
            contract.validate(Some(&valid.to_string())),
            Ok(valid.clone())
        );
        for (name, bad_value) in [
            ("name", json!(null)),
            ("active", json!(1)),
            ("count", json!(1.5)),
            ("score", json!("1.5")),
            ("extra", json!(true)),
        ] {
            let mut invalid = valid.clone();
            invalid["records"][0][name] = bad_value;
            assert_eq!(
                contract.validate(Some(&invalid.to_string())),
                Err("schema_mismatch")
            );
        }
        valid["records"][0].as_object_mut().unwrap().remove("score");
        assert_eq!(contract.validate(Some(&valid.to_string())), Ok(valid));
        for reply in [
            "{}",
            "[]",
            "null",
            r#"{"records":{}}"#,
            r#"{"records":[{}]}"#,
        ] {
            assert_eq!(
                contract.validate(Some(reply)),
                Err("schema_mismatch"),
                "{reply}"
            );
        }
    }

    #[test]
    fn rejects_invalid_schema_nodes_and_keywords() {
        assert!(parse(None).unwrap().is_none());
        for schema in [
            Value::Null,
            json!({"type": "array", "items": {"type": "string"}}),
            json!({"type": "object", "properties": []}),
            json!({"type": "object", "required": "x"}),
            json!({"type": "object", "required": ["x"]}),
            json!({"type": "object", "required": [1]}),
            json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x", "x"]}),
            json!({"type": "object", "additionalProperties": {"type": "string"}}),
            json!({"type": "object", "items": {"type": "string"}}),
            json!({"type": "object", "properties": {"a": {"type": "array"}}}),
            json!({"type": "object", "properties": {"a": {"type": "array", "items": [{}]}}}),
            json!({"type": "object", "properties": {"a": {}}}),
            json!({"type": "object", "properties": {"a": {"type": ["string", "null"]}}}),
            json!({"type": "object", "properties": {"a": {"type": "null"}}}),
            json!({"type": "object", "properties": {"a": {"type": "string", "enum": ["a"]}}}),
        ] {
            assert!(parse(Some(&schema)).is_err(), "{schema}");
        }
    }

    #[test]
    fn enforces_schema_depth_and_compact_byte_limits() {
        let nested = |arrays| {
            let mut child = json!({"type": "string"});
            for _ in 0..arrays {
                child = json!({"type": "array", "items": child});
            }
            json!({"type": "object", "properties": {"value": child}})
        };
        assert!(parse(Some(&nested(6))).is_ok());
        assert!(parse(Some(&nested(7))).is_err());

        let schema_with_key =
            |key: String| json!({"type": "object", "properties": {key: {"type": "boolean"}}});
        let key_bytes = MAX_SCHEMA_BYTES - schema_with_key(String::new()).to_string().len();
        assert!(parse(Some(&schema_with_key("a".repeat(key_bytes)))).is_ok());
        assert!(
            parse(Some(&schema_with_key(format!(
                "{}é",
                "a".repeat(key_bytes - 1)
            ))))
            .is_err()
        );
    }

    #[test]
    fn appends_schema_and_classifies_reply_errors() {
        let schema = json!({"type": "object", "additionalProperties": false});
        let contract = parse(Some(&schema)).unwrap().unwrap();
        assert_eq!(contract.schema(), &schema);
        let mut directive = String::from("Existing directive");
        contract.instruct(&mut directive);
        assert!(directive.starts_with("Existing directive\n"));
        assert!(directive.ends_with(&format!("\n{schema}\n")));

        assert_eq!(contract.validate(None), Err("empty_reply"));
        assert_eq!(contract.validate(Some(" \t\n")), Err("empty_reply"));
        for reply in ["```json\n{}\n```", "{} {}", "{} trailing text"] {
            assert_eq!(contract.validate(Some(reply)), Err("invalid_json"));
        }
        let max = format!("{{}}{}", " ".repeat(MAX_REPLY_BYTES - 2));
        assert_eq!(contract.validate(Some(&max)), Ok(json!({})));
        assert_eq!(contract.validate(Some(&(max + " "))), Err("too_large"));
        assert_eq!(
            contract.validate(Some("{\"extra\":true}")),
            Err("schema_mismatch")
        );
    }
}
