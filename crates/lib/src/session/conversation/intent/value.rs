use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::super::{ConversationError as Error, Result};
use crate::inference::{AgentInference, CallRequest, Intent, Mode, Preference, Reasoning};
#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
use crate::inference::{AnswerRequest, Change, DefaultsPatch};

#[derive(Default, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Value {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) alias: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) by_alias: BTreeMap<String, Settings>,
}

#[derive(Default, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) candidate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning: Option<Reasoning>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::session) struct Request {
    pub(in crate::session) mode: Mode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::session) alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::session) candidate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::session) reasoning: Option<Reasoning>,
}

impl Request {
    pub(in crate::session) fn borrowed(&self) -> CallRequest<'_> {
        CallRequest {
            mode: self.mode,
            alias: self.alias.as_deref(),
            settings: Preference {
                candidate: self.candidate.as_deref(),
                reasoning: self.reasoning,
            },
        }
    }
}

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
impl From<AnswerRequest> for Request {
    fn from(request: AnswerRequest) -> Self {
        Self {
            mode: request.mode,
            alias: request.alias,
            candidate: request.candidate,
            reasoning: request.reasoning,
        }
    }
}

impl Value {
    #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
    pub(in crate::session) fn patched(&self, patch: DefaultsPatch) -> Result<Self> {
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

    /// Check pinned membership only; reasoning support is a resolver concern.
    pub(in crate::session) fn validate_selection(
        &self,
        profile: &AgentInference,
        request: Option<&Request>,
    ) -> Result<()> {
        self.validate()?;
        let check_membership = |id: &str, candidate: Option<&str>| {
            let alias = profile
                .alias(id)
                .ok_or_else(|| Error::Malformed(format!("unknown inference alias {id:?}")))?;
            if let Some(candidate) = candidate
                && !alias.candidates.iter().any(|key| key == candidate)
            {
                return Err(Error::Malformed(format!(
                    "inference candidate {candidate:?} is not in alias {id:?}"
                )));
            }
            Ok(())
        };
        let inherited = self.alias.as_deref().unwrap_or(profile.default_alias());
        check_membership(inherited, None)?;
        for (alias, settings) in &self.by_alias {
            check_membership(alias, settings.candidate.as_deref())?;
        }
        if let Some(request) = request {
            let request = request.borrowed();
            if request.alias.is_none()
                && request.settings.candidate.is_none()
                && request.settings.reasoning.is_none()
            {
                return Err(Error::Malformed("empty inference call request".into()));
            }
            check_membership(
                request.alias.unwrap_or(inherited),
                request.settings.candidate,
            )?;
        }
        Ok(())
    }

    pub fn intent(&self) -> Intent<'_> {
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

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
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
    use crate::inference::SettingsPatch;
    use crate::inference::selection_tests::profile;

    #[test]
    fn validates_all_intent_defaults_against_the_profile() {
        let profile = profile("release");
        for raw in [
            json!({"alias": "missing"}),
            json!({"by_alias": {"missing": {"reasoning": "provider_default"}}}),
            json!({"by_alias": {"small": {"candidate": "o"}}}),
        ] {
            let value: Value = from_value(raw).unwrap();
            assert!(matches!(
                value.validate_selection(&profile, None),
                Err(Error::Malformed(_))
            ));
        }
    }

    #[test]
    fn validates_request_membership_without_checking_availability() {
        let profile = profile("release");
        let value: Value = from_value(json!({"alias": "small"})).unwrap();
        for raw in [
            json!({"mode": "prefer"}),
            json!({"mode": "require", "alias": ""}),
            json!({"mode": "require", "alias": "missing"}),
            json!({"mode": "require", "candidate": "o"}),
        ] {
            let request = from_value(raw).unwrap();
            assert!(matches!(
                value.validate_selection(&profile, Some(&request)),
                Err(Error::Malformed(_))
            ));
        }
        let request = from_value(json!({"mode": "require", "candidate": "o"})).unwrap();
        Value::default()
            .validate_selection(&profile, Some(&request))
            .unwrap();
        let request = from_value(json!({
            "mode": "require", "alias": "flash", "candidate": "o", "reasoning": {"effort": "none"}
        }))
        .unwrap();
        value.validate_selection(&profile, Some(&request)).unwrap();
    }

    #[test]
    fn request_round_trips_sparsely_and_borrows_selection() {
        let raw = json!({"mode": "prefer", "alias": "flash", "candidate": "o"});
        let request: Request = from_value(raw.clone()).unwrap();
        assert_eq!(to_value(&request).unwrap(), raw);
        assert_eq!(from_value::<Request>(raw).unwrap(), request);
        let borrowed = request.borrowed();
        assert_eq!(borrowed.mode, Mode::Prefer);
        assert_eq!(borrowed.alias, Some("flash"));
        assert_eq!(borrowed.settings.candidate, Some("o"));
        assert_eq!(borrowed.settings.reasoning, None);
        let raw = json!({"mode": "require", "reasoning": "provider_default"});
        let request: Request = from_value(raw.clone()).unwrap();
        assert_eq!(to_value(&request).unwrap(), raw);
        assert_eq!(
            request.borrowed().settings.reasoning,
            Some(Reasoning::ProviderDefault)
        );
        assert!(from_value::<Request>(json!({"alias": "flash"})).is_err());
        assert!(from_value::<Request>(json!({"mode": "prefer", "extra": true})).is_err());
    }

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
            .patched(DefaultsPatch {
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
