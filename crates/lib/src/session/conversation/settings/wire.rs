use super::{Output, Settings};
use crate::{
    cache::CacheOptions,
    config::{ModelApi, ReasoningControl},
    inference::{Dialect, Resolved},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;

impl Settings {
    /// Verify the serialized model controls against the resolved call. This
    /// does not validate input packing or grant permission to send or record.
    #[cfg_attr(
        not(all(unix, any(test, feature = "tui-inference-fixture"))),
        allow(dead_code)
    )]
    pub(in crate::session) fn from_serialized(
        resolved: &Resolved<'_>,
        cache: &CacheOptions,
        wire: &Value,
    ) -> Result<Self> {
        let candidate = resolved.candidate;
        let model = wire["model"].as_str().context("missing model")?;
        let (limit_key, output): (_, fn(u32) -> Output) =
            match (candidate.api, candidate.reasoning_dialect) {
                (ModelApi::ChatCompletions, Dialect::Object) => ("max_tokens", Output::MaxTokens),
                (ModelApi::ChatCompletions, Dialect::TopLevel) => {
                    ("max_completion_tokens", Output::MaxCompletionTokens)
                }
                (ModelApi::Responses, Dialect::Object) => {
                    ("max_output_tokens", Output::MaxOutputTokens)
                }
                _ => anyhow::bail!("unsupported API or reasoning dialect"),
            };
        for key in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
            ensure!(
                key == limit_key || wire.get(key).is_none(),
                "unexpected output limit {key}"
            );
        }
        let limit =
            serde_json::from_value(wire[limit_key].clone()).context("invalid output limit")?;
        let responses = candidate.api == ModelApi::Responses;
        if responses {
            for key in ["messages", "prompt_cache_key"] {
                ensure!(wire.get(key).is_none(), "unexpected Responses field {key}");
            }
        }
        let object_dialect = candidate.reasoning_dialect == Dialect::Object;
        let effort = if object_dialect {
            ensure!(
                wire.get("reasoning_effort").is_none(),
                "mixed reasoning dialects"
            );
            if let Some(reasoning) = wire.get("reasoning") {
                let object = reasoning.as_object().context("invalid reasoning object")?;
                ensure!(
                    object
                        .iter()
                        .all(|(k, v)| k == "effort" || (responses && k == "summary" && v == "auto"))
                        && (responses || object.contains_key("effort")),
                    "invalid reasoning fields"
                );
            }
            wire["reasoning"].get("effort")
        } else {
            ensure!(wire.get("reasoning").is_none(), "mixed reasoning dialects");
            wire.get("reasoning_effort")
        };
        let reasoning = effort
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .context("invalid reasoning effort")?
            .map(|effort| {
                if object_dialect {
                    ReasoningControl::Object(effort)
                } else {
                    ReasoningControl::TopLevel(effort)
                }
            });
        ensure!(
            model == candidate.wire_model
                && limit != 0
                && limit as usize == resolved.output_reserve
                && reasoning == resolved.reasoning,
            "serialized request differs from resolution"
        );
        let used = Self {
            candidate_id: candidate.id.clone(),
            requested_model: model.into(),
            reasoning,
            output: Some(output(limit)),
            window: candidate.context_window,
            context_ceiling: resolved.context_ceiling,
            output_reserve: resolved.output_reserve,
            cache: cache.clone(),
        };
        used.api()?;
        Ok(used)
    }
}
