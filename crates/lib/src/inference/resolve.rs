//! Selection for one already-addressed logical call. These are borrowed views,
//! not session records. No backend lookup, discovery, credentials or I/O.

use super::{AgentInference, Alias, Candidate, Dialect, Reasoning};
use crate::{agent_db::AgentDbConfig, config::ReasoningControl};
use std::collections::HashMap;

#[derive(Default)]
pub struct Intent<'a> {
    pub alias: Option<&'a str>,
    pub by_alias: HashMap<&'a str, Preference<'a>>,
}

impl<'a> Intent<'a> {
    pub(super) fn inherited_alias<'b>(
        &'b self,
        profile: &'b AgentInference,
        worker_or_preset: Option<&'b str>,
    ) -> &'b str {
        self.alias
            .or(worker_or_preset)
            .unwrap_or(profile.default_alias())
    }

    pub(super) fn preference(&self, alias: &str) -> Preference<'a> {
        self.by_alias.get(alias).copied().unwrap_or_default()
    }
}

#[derive(Default, Clone, Copy)]
pub struct Preference<'a> {
    pub candidate: Option<&'a str>,
    pub reasoning: Option<Reasoning>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug, serde::Serialize, serde::Deserialize))]
#[cfg_attr(test, serde(rename_all = "snake_case"))]
pub enum Mode {
    Prefer,
    Require,
}

#[derive(Clone, Copy)]
pub struct CallRequest<'a> {
    pub mode: Mode,
    pub alias: Option<&'a str>,
    pub settings: Preference<'a>,
}

pub struct Selection<'a> {
    pub intent: &'a Intent<'a>,
    pub worker_or_preset: Option<&'a str>,
    pub request: Option<CallRequest<'a>>,
    pub needs_tools: bool,
    pub modalities: &'a [&'a str],
    /// A hard fit requires a known window, not just a packing budget.
    pub required_input: Option<usize>,
    pub requested_output: usize,
    pub fallback_context: usize,
}

/// Supplied only for an authorized route. Both caps can narrow, never
/// enlarge, the limits in the pinned profile.
pub struct RouteLimits {
    pub context: Option<usize>,
    pub output: Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Resolved<'a> {
    pub alias: &'a Alias,
    pub candidate: &'a Candidate,
    pub reasoning: Option<ReasoningControl>,
    pub context_ceiling: usize,
    pub output_reserve: usize,
    pub fallback: Option<Refusal>,
}

impl Resolved<'_> {
    pub fn input_budget(&self) -> usize {
        self.context_ceiling - self.output_reserve
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("no pinned inference profile")]
    Legacy,
    #[error("empty call override")]
    EmptyRequest,
    #[error("alias or candidate is not in the pinned selection")]
    UnknownSelection,
    #[error("no permitted route can honor the selection")]
    NoEligibleRoute,
}

impl AgentDbConfig {
    /// `authorize` must check this exact candidate and control against current
    /// executor bindings, payer, privacy, replay and output-enforcement policy.
    /// Return None for any unmet requirement, including an unknown hard fact.
    /// A resolution is not a grant to dispatch or reuse an earlier packed input.
    pub fn resolve_inference(
        &self,
        selection: &Selection<'_>,
        authorize: impl Fn(&Candidate, Option<ReasoningControl>) -> Option<RouteLimits>,
    ) -> Result<Resolved<'_>, Refusal> {
        let profile = self.inference.as_ref().ok_or(Refusal::Legacy)?;
        let inherited = selection
            .intent
            .inherited_alias(profile, selection.worker_or_preset);
        let choose = |id: &str, settings: Preference<'_>| {
            let alias = profile.alias(id).ok_or(Refusal::UnknownSelection)?;
            let defaults = selection.intent.preference(id);
            let reasoning = settings
                .reasoning
                .or(defaults.reasoning)
                .unwrap_or(alias.default_reasoning);
            let preferred = settings.candidate.or(defaults.candidate);
            if preferred
                .is_some_and(|key| !alias.candidates.iter().any(|candidate| candidate == key))
            {
                return Err(Refusal::UnknownSelection);
            }
            // A session preference reorders the list. An explicit call candidate
            // is exact for this pass; a prefer fallback starts over from scratch.
            preferred
                .into_iter()
                .chain(
                    alias
                        .candidates
                        .iter()
                        .map(String::as_str)
                        .filter(|&key| settings.candidate.is_none() && Some(key) != preferred),
                )
                .find_map(|key| {
                    let candidate = profile.candidate(key)?;
                    let control = candidate.control(reasoning)?;
                    let limits = authorize(candidate, control)?;
                    selection.fit(alias, candidate, control, self.max_context_tokens, limits)
                })
                .ok_or(Refusal::NoEligibleRoute)
        };
        let Some(request) = selection.request else {
            return choose(inherited, Preference::default());
        };
        if request.alias.is_none()
            && request.settings.candidate.is_none()
            && request.settings.reasoning.is_none()
        {
            return Err(Refusal::EmptyRequest);
        }
        match choose(request.alias.unwrap_or(inherited), request.settings) {
            Err(reason @ Refusal::NoEligibleRoute) if request.mode == Mode::Prefer => {
                let mut fallback = choose(inherited, Preference::default())?;
                fallback.fallback = Some(reason);
                Ok(fallback)
            }
            result => result,
        }
    }
}

impl Candidate {
    // Outer None rejects the route; Some(None) deliberately omits the field.
    pub(super) fn control(&self, reasoning: Reasoning) -> Option<Option<ReasoningControl>> {
        let Reasoning::Effort(effort) = reasoning else {
            return Some(None);
        };
        if !self.supported_efforts.contains(&effort) {
            return None;
        }
        Some(Some(match self.reasoning_dialect {
            Dialect::Object => ReasoningControl::Object(effort),
            Dialect::TopLevel => ReasoningControl::TopLevel(effort),
            Dialect::Unsupported => return None,
        }))
    }
}

impl Selection<'_> {
    fn fit<'a>(
        &self,
        alias: &'a Alias,
        candidate: &'a Candidate,
        reasoning: Option<ReasoningControl>,
        agent_cap: Option<usize>,
        limits: RouteLimits,
    ) -> Option<Resolved<'a>> {
        if (self.needs_tools && candidate.tools != Some(true))
            || !self.modalities.iter().all(|&required| {
                candidate
                    .modalities
                    .as_ref()
                    .is_some_and(|known| known.iter().any(|m| m == required))
            })
        {
            return None;
        }
        let budget = candidate
            .context_window
            .or(agent_cap)
            .unwrap_or(self.fallback_context);
        let context_ceiling = [agent_cap, limits.context]
            .into_iter()
            .flatten()
            .fold(budget, usize::min);
        let output_reserve = [candidate.max_output, limits.output]
            .into_iter()
            .flatten()
            .fold(self.requested_output, usize::min);
        if output_reserve == 0 || output_reserve >= context_ceiling {
            return None;
        }
        let resolved = Resolved {
            alias,
            candidate,
            reasoning,
            context_ceiling,
            output_reserve,
            fallback: None,
        };
        if self.required_input.is_some_and(|tokens| {
            candidate.context_window.is_none() || tokens > resolved.input_budget()
        }) {
            return None;
        }
        Some(resolved)
    }
}
