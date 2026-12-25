//! Validated, provider-connection-independent inference routes for an agent.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::config::{ModelApi, ReasoningEffort};

mod compose;
mod resolve;
mod submission;
pub use compose::*;
pub use resolve::*;
pub use submission::*;

#[cfg(test)]
mod import_preview;
#[cfg(test)]
pub(crate) mod selection_tests;

pub(crate) fn present_profile<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<AgentInference>, D::Error> {
    AgentInference::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "InferenceConfig")]
pub struct AgentInference(InferenceConfig);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InferenceConfig {
    version: u32,
    default_alias: String,
    aliases: Vec<Alias>,
    candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alias {
    pub id: String,
    pub display_name: String,
    pub default_reasoning: Reasoning,
    pub candidates: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub id: String,
    pub backend_id: String,
    pub wire_model: String,
    pub api: ModelApi,
    pub reasoning_dialect: Dialect,
    pub supported_efforts: Vec<ReasoningEffort>,
    pub context_window: Option<usize>,
    pub max_output: Option<usize>,
    pub modalities: Option<Vec<String>>,
    pub tools: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dialect {
    Object,
    TopLevel,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reasoning {
    ProviderDefault,
    Effort(ReasoningEffort),
}

impl AgentInference {
    pub fn default_alias(&self) -> &str {
        &self.0.default_alias
    }

    pub fn aliases(&self) -> impl Iterator<Item = &Alias> {
        self.0.aliases.iter()
    }

    pub fn alias(&self, id: &str) -> Option<&Alias> {
        self.aliases().find(|alias| alias.id == id)
    }

    pub fn candidate(&self, id: &str) -> Option<&Candidate> {
        self.0
            .candidates
            .iter()
            .find(|candidate| candidate.id == id)
    }
}

fn validate_id(id: &str, field: &str) -> Result<(), String> {
    if id.is_empty() || id.trim() != id {
        return Err(format!("{field} must be nonblank and trimmed"));
    }
    Ok(())
}

impl TryFrom<InferenceConfig> for AgentInference {
    type Error = String;

    fn try_from(config: InferenceConfig) -> Result<Self, Self::Error> {
        if config.version != 2 {
            return Err("inference version must be 2".into());
        }
        validate_id(&config.default_alias, "default_alias")?;

        let mut candidates = HashMap::new();
        let mut bindings = HashSet::new();
        for candidate in &config.candidates {
            validate_id(&candidate.id, "candidate.id")?;
            validate_id(&candidate.backend_id, "candidate.backend_id")?;
            validate_id(&candidate.wire_model, "candidate.wire_model")?;
            if candidates
                .insert(candidate.id.as_str(), candidate)
                .is_some()
            {
                return Err(format!("duplicate candidate ID '{}'", candidate.id));
            }
            if !bindings.insert((
                &candidate.backend_id,
                &candidate.wire_model,
                candidate.api.as_str(),
            )) {
                return Err("ambiguous candidate binding".into());
            }
            candidate.validate()?;
        }

        let mut aliases = HashSet::new();
        for alias in &config.aliases {
            validate_id(&alias.id, "alias.id")?;
            if !aliases.insert(alias.id.as_str()) {
                return Err(format!("duplicate alias ID '{}'", alias.id));
            }
            if alias.candidates.is_empty() {
                return Err("alias has no candidates".into());
            }
            let mut supports_default = false;
            let mut refs = HashSet::new();
            for id in &alias.candidates {
                validate_id(id, "alias candidate reference")?;
                if !refs.insert(id.as_str()) {
                    return Err(format!("alias '{}' repeats candidate '{id}'", alias.id));
                }
                let candidate = candidates.get(id.as_str()).ok_or_else(|| {
                    format!("alias '{}' refers to unknown candidate '{id}'", alias.id)
                })?;
                supports_default |= candidate.control(alias.default_reasoning).is_some();
            }
            if !supports_default {
                return Err("no candidate supports the alias default".into());
            }
        }
        if !aliases.contains(config.default_alias.as_str()) {
            return Err(format!("unknown default alias '{}'", config.default_alias));
        }

        Ok(Self(config))
    }
}

impl Candidate {
    fn validate(&self) -> Result<(), String> {
        if self.context_window == Some(0)
            || self.max_output == Some(0)
            || matches!((self.context_window, self.max_output), (Some(context), Some(output)) if output > context)
        {
            return Err(format!("candidate '{}' has invalid token limits", self.id));
        }
        match (self.api, self.reasoning_dialect) {
            (ModelApi::ChatCompletions, _)
            | (ModelApi::Responses, Dialect::Object)
            | (ModelApi::AnthropicMessages, Dialect::Unsupported) => {}
            _ => {
                return Err(format!(
                    "candidate '{}' has an invalid reasoning dialect for its API",
                    self.id
                ));
            }
        }
        let mut efforts = HashSet::new();
        for effort in &self.supported_efforts {
            if self.reasoning_dialect == Dialect::Unsupported
                || (self.api == ModelApi::Responses && *effort == ReasoningEffort::Max)
            {
                return Err(format!(
                    "candidate '{}' cannot send effort '{}' with its API and dialect",
                    self.id,
                    effort.as_str()
                ));
            }
            if !efforts.insert(effort.as_str()) {
                return Err(format!(
                    "candidate '{}' repeats effort '{}'",
                    self.id,
                    effort.as_str()
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, from_value, json, to_value};

    use super::*;

    fn fixture() -> Value {
        json!({
            "version": 2,
            "default_alias": "main",
            "aliases": [{
                "id": "main", "display_name": "Main",
                "default_reasoning": {"effort": "low"}, "candidates": ["first", "second"]
            }],
            "candidates": [{
                "id": "first", "backend_id": "local", "wire_model": "model-a",
                "api": "chat-completions", "reasoning_dialect": "top_level",
                "supported_efforts": ["low"], "context_window": 100, "max_output": 10
            }, {
                "id": "second", "backend_id": "remote", "wire_model": "model-b",
                "api": "responses", "reasoning_dialect": "object", "supported_efforts": ["low"]
            }]
        })
    }

    fn reject(value: Value, expected: &str) {
        let error = from_value::<AgentInference>(value).unwrap_err().to_string();
        assert!(
            error.contains(expected),
            "expected {expected:?}, got {error}"
        );
    }

    #[test]
    fn preserves_wire_shape_and_resolves_ids() {
        let config: AgentInference = from_value(fixture()).unwrap();
        let alias = config.alias(config.default_alias()).unwrap();
        assert_eq!(
            alias.default_reasoning,
            Reasoning::Effort(ReasoningEffort::Low)
        );
        assert_eq!(
            config.candidate(&alias.candidates[0]).unwrap().wire_model,
            "model-a"
        );
        let serialized = to_value(&config).unwrap();
        assert_eq!(serialized["version"], 2);
        assert_eq!(
            serialized["aliases"][0]["default_reasoning"],
            json!({"effort": "low"})
        );
        assert_eq!(from_value::<AgentInference>(serialized).unwrap(), config);
    }

    #[test]
    fn rejects_invalid_schema_and_references() {
        for (path, replacement, expected) in [
            ("/version", json!(1), "version must be 2"),
            (
                "/aliases/0/candidates",
                json!([]),
                "alias has no candidates",
            ),
            (
                "/default_alias",
                json!(" main"),
                "default_alias must be nonblank and trimmed",
            ),
            ("/default_alias", json!("missing"), "unknown default alias"),
            (
                "/aliases/0/id",
                json!(""),
                "alias.id must be nonblank and trimmed",
            ),
            (
                "/aliases/0/candidates/1",
                json!("first"),
                "repeats candidate",
            ),
            (
                "/aliases/0/candidates/1",
                json!("missing"),
                "unknown candidate",
            ),
            ("/candidates/1/id", json!("first"), "duplicate candidate ID"),
            (
                "/candidates/0/backend_id",
                json!(" "),
                "backend_id must be nonblank and trimmed",
            ),
            (
                "/candidates/0/wire_model",
                json!("model-a "),
                "wire_model must be nonblank and trimmed",
            ),
        ] {
            let mut value = fixture();
            *value.pointer_mut(path).unwrap() = replacement;
            reject(value, expected);
        }
        let mut value = fixture();
        value["candidates"][1] = value["candidates"][0].clone();
        value["candidates"][1]["id"] = json!("second");
        reject(value, "ambiguous candidate binding");

        let mut value = fixture();
        let alias = value["aliases"][0].clone();
        value["aliases"].as_array_mut().unwrap().push(alias);
        reject(value, "duplicate alias ID");

        for path in ["", "/aliases/0", "/candidates/0"] {
            let mut value = fixture();
            value.pointer_mut(path).unwrap()["extra_field"] = json!(true);
            reject(value, "unknown field `extra_field`");
        }
    }

    #[test]
    fn rejects_inconsistent_capabilities() {
        for (path, replacement, expected) in [
            (
                "/candidates/0/context_window",
                json!(0),
                "invalid token limits",
            ),
            ("/candidates/0/max_output", json!(0), "invalid token limits"),
            (
                "/candidates/0/max_output",
                json!(101),
                "invalid token limits",
            ),
            (
                "/candidates/0/supported_efforts",
                json!(["low", "low"]),
                "repeats effort",
            ),
            (
                "/candidates/0/reasoning_dialect",
                json!("unsupported"),
                "cannot send effort",
            ),
            (
                "/candidates/0/api",
                json!("anthropic-messages"),
                "invalid reasoning dialect",
            ),
            (
                "/candidates/1/reasoning_dialect",
                json!("top_level"),
                "invalid reasoning dialect",
            ),
            (
                "/candidates/1/reasoning_dialect",
                json!("unsupported"),
                "invalid reasoning dialect",
            ),
            (
                "/candidates/1/supported_efforts",
                json!(["max"]),
                "cannot send effort 'max'",
            ),
            (
                "/aliases/0/default_reasoning",
                json!({"effort":"high"}),
                "no candidate supports the alias default",
            ),
        ] {
            let mut value = fixture();
            *value.pointer_mut(path).unwrap() = replacement;
            reject(value, expected);
        }
    }
}
