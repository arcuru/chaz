use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::super::{ConversationError as Error, Result};
use crate::inference::{Intent, Preference, Reasoning};

#[derive(Default, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::session) struct Value {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::session) alias: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(in crate::session) by_alias: BTreeMap<String, Settings>,
}

#[derive(Default, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::session) struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::session) candidate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::session) reasoning: Option<Reasoning>,
}

#[derive(Default, Clone, Debug)]
pub(in crate::session) struct Patch {
    pub(in crate::session) alias: Option<Change<String>>,
    pub(in crate::session) by_alias: BTreeMap<String, SettingsPatch>,
}

#[derive(Default, Clone, Debug)]
pub(in crate::session) struct SettingsPatch {
    pub(in crate::session) candidate: Option<Change<String>>,
    pub(in crate::session) reasoning: Option<Change<Reasoning>>,
}

#[derive(Clone, Debug)]
pub(in crate::session) enum Change<T> {
    Set(T),
    Reset,
}

impl Value {
    pub(in crate::session) fn patched(&self, patch: Patch) -> Result<Self> {
        let mut value = self.clone();
        apply(&mut value.alias, patch.alias);
        for (alias, patch) in patch.by_alias {
            // A reset can leave no row for final validation to inspect.
            validate_id(&alias, "by_alias key")?;
            let mut settings = value.by_alias.remove(&alias).unwrap_or_default();
            apply(&mut settings.candidate, patch.candidate);
            apply(&mut settings.reasoning, patch.reasoning);
            if !settings.is_empty() {
                value.by_alias.insert(alias, settings);
            }
        }
        value.validate()?;
        Ok(value)
    }

    pub(in crate::session) fn validate(&self) -> Result<()> {
        if let Some(alias) = &self.alias {
            validate_id(alias, "alias")?;
        }
        for (alias, settings) in &self.by_alias {
            validate_id(alias, "by_alias key")?;
            if settings.is_empty() {
                return Err(Error::Malformed(format!(
                    "empty inference intent settings for alias {alias:?}"
                )));
            }
            if let Some(candidate) = &settings.candidate {
                validate_id(candidate, "candidate")?;
            }
        }
        Ok(())
    }

    pub(in crate::session) fn intent(&self) -> Intent<'_> {
        Intent {
            alias: self.alias.as_deref(),
            by_alias: self
                .by_alias
                .iter()
                .map(|(alias, settings)| {
                    (
                        alias.as_str(),
                        Preference {
                            candidate: settings.candidate.as_deref(),
                            reasoning: settings.reasoning,
                        },
                    )
                })
                .collect(),
        }
    }
}

impl Settings {
    fn is_empty(&self) -> bool {
        self.candidate.is_none() && self.reasoning.is_none()
    }
}

fn apply<T>(value: &mut Option<T>, change: Option<Change<T>>) {
    match change {
        Some(Change::Set(new)) => *value = Some(new),
        Some(Change::Reset) => *value = None,
        None => {}
    }
}

fn validate_id(id: &str, field: &str) -> Result<()> {
    if id.is_empty() || id.trim() != id {
        return Err(Error::Malformed(format!(
            "inference intent {field} must be nonblank and trimmed"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json, to_value};

    use super::*;

    #[test]
    fn patches_only_named_settings_and_prunes_reset_rows() {
        let original: Value = from_value(json!({
            "alias": "main",
            "by_alias": {
                "main": {"candidate": "first", "reasoning": "provider_default"},
                "other": {"candidate": "second"}
            }
        }))
        .unwrap();
        let value = original
            .patched(Patch {
                by_alias: BTreeMap::from([
                    (
                        "main".into(),
                        SettingsPatch {
                            candidate: Some(Change::Set("third".into())),
                            ..Default::default()
                        },
                    ),
                    (
                        "other".into(),
                        SettingsPatch {
                            candidate: Some(Change::Reset),
                            ..Default::default()
                        },
                    ),
                ]),
                ..Default::default()
            })
            .unwrap();
        let intent = value.intent();
        assert_eq!(intent.alias, Some("main"));
        assert_eq!(intent.by_alias["main"].candidate, Some("third"));
        assert_eq!(
            intent.by_alias["main"].reasoning,
            Some(Reasoning::ProviderDefault)
        );
        assert_eq!(intent.by_alias.len(), 1);
        assert_eq!(original.intent().by_alias["main"].candidate, Some("first"));
        assert_eq!(to_value(Value::default()).unwrap(), json!({}));
    }
}
