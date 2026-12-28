//! Local staging for one answer. Nothing here reads or writes a database,
//! resolves an executor, or describes what was actually sent.

use std::collections::BTreeSet;

use eidetica::entry::ID;

use super::{
    AgentInference, Alias, AnswerRequest, CallRequest, Intent, Mode, Preference, Reasoning,
};
use crate::config::ReasoningEffort as Effort;

#[cfg(test)]
mod tests;

/// Identity of the observations the draft was composed against. Use the
/// addressed Agent's intent-writing heads, not the whole Session frontier:
/// unrelated messages and other Agents' edits don't change these choices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerBinding {
    pub session: ID,
    pub agent: ID,
    pub pin: ID,
    pub intent_heads: BTreeSet<ID>,
}

/// Inherited intent for the next ordinary answer, not a resolved route.
pub struct NextDefault<'a> {
    pub alias: &'a Alias,
    pub candidate_preference: Option<&'a str>,
    pub reasoning: Reasoning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ComposerError {
    #[error("the draft's Session, Agent, pin or intent changed")]
    StaleBinding,
    #[error("alias or candidate is not in the pinned selection")]
    UnknownSelection,
}

#[derive(Clone)]
pub struct Composer {
    binding: ComposerBinding,
    mode: Mode,
    alias: Option<String>,
    candidate: Option<String>,
    reasoning: Option<Reasoning>,
}

impl Composer {
    pub fn new(binding: ComposerBinding, mode: Mode) -> Self {
        Self {
            binding,
            mode,
            alias: None,
            candidate: None,
            reasoning: None,
        }
    }

    /// Observe again before editing or extracting the request for submission.
    /// The caller supplies the agreed intent and profile from this binding.
    /// This comparison doesn't replace host validation at the acceptance cut.
    pub fn observe<'a>(
        &'a mut self,
        binding: &ComposerBinding,
        profile: &'a AgentInference,
        intent: &Intent<'a>,
    ) -> Result<Draft<'a>, ComposerError> {
        if *binding != self.binding {
            self.clear();
            return Err(ComposerError::StaleBinding);
        }
        let alias = profile
            .alias(intent.inherited_alias(profile, None))
            .ok_or(ComposerError::UnknownSelection)?;
        let preference = intent.preference(&alias.id);
        if let Some(id) = preference.candidate {
            check_candidate(alias, id)?;
        }
        Ok(Draft {
            composer: self,
            profile,
            next_default: NextDefault {
                alias,
                candidate_preference: preference.candidate,
                reasoning: preference.reasoning.unwrap_or(alias.default_reasoning),
            },
        })
    }

    pub fn clear(&mut self) {
        self.alias = None;
        self.candidate = None;
        self.reasoning = None;
    }

    pub fn has_request(&self) -> bool {
        self.alias.is_some() || self.candidate.is_some() || self.reasoning.is_some()
    }

    pub fn owned_request(
        &self,
        binding: &ComposerBinding,
    ) -> Result<Option<AnswerRequest>, ComposerError> {
        if *binding != self.binding {
            return Err(ComposerError::StaleBinding);
        }
        Ok(self.pending().map(AnswerRequest::from))
    }

    fn pending(&self) -> Option<CallRequest<'_>> {
        self.has_request().then_some(CallRequest {
            mode: self.mode,
            alias: self.alias.as_deref(),
            settings: Preference {
                candidate: self.candidate.as_deref(),
                reasoning: self.reasoning,
            },
        })
    }
}

pub struct Draft<'a> {
    composer: &'a mut Composer,
    profile: &'a AgentInference,
    next_default: NextDefault<'a>,
}

impl Draft<'_> {
    pub fn next_default(&self) -> &NextDefault<'_> {
        &self.next_default
    }

    pub fn mode(&self) -> Mode {
        self.composer.mode
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.composer.mode = mode;
    }

    pub fn pending(&self) -> Option<CallRequest<'_>> {
        self.composer.pending()
    }

    pub fn select_alias(&mut self, id: Option<&str>) -> Result<(), ComposerError> {
        let alias = match id {
            Some(id) => self
                .profile
                .alias(id)
                .ok_or(ComposerError::UnknownSelection)?,
            None => self.next_default.alias,
        };
        // Even shared candidates and supported efforts were chosen for the
        // old alias. Don't silently transfer explicit fields to a new model.
        if alias.id != self.selected_alias().id {
            self.composer.candidate = None;
            self.composer.reasoning = None;
        }
        self.composer.alias = id.map(str::to_owned);
        Ok(())
    }

    pub fn select_candidate(&mut self, id: Option<&str>) -> Result<(), ComposerError> {
        if let Some(id) = id {
            check_candidate(self.selected_alias(), id)?;
        }
        self.composer.candidate = id.map(str::to_owned);
        self.clear_unsupported_reasoning();
        Ok(())
    }

    /// Capability choices only. A session candidate preference is not exact;
    /// a staged candidate is. Neither mode derives support from its fallback.
    pub fn reasoning_choices(&self) -> impl Iterator<Item = Option<Reasoning>> + '_ {
        self.profile
            .reasoning_choices(self.selected_alias(), self.composer.candidate.as_deref())
    }

    pub fn cycle_reasoning(&mut self) {
        let next = self
            .reasoning_choices()
            .skip_while(|choice| *choice != self.composer.reasoning)
            .nth(1)
            .flatten();
        self.composer.reasoning = next;
    }

    pub fn reset_reasoning(&mut self) {
        self.composer.reasoning = None;
    }

    pub fn selected_alias(&self) -> &Alias {
        self.composer
            .alias
            .as_deref()
            .and_then(|id| self.profile.alias(id))
            .unwrap_or(self.next_default.alias)
    }

    fn clear_unsupported_reasoning(&mut self) {
        if self.composer.reasoning.is_some_and(|reasoning| {
            !self
                .reasoning_choices()
                .any(|choice| choice == Some(reasoning))
        }) {
            self.composer.reasoning = None;
        }
    }
}

impl AgentInference {
    /// Authoring choices for this alias, not a promise of executor eligibility.
    /// A preference is not exact; only a one-answer exact candidate narrows this list.
    pub fn reasoning_choices<'a>(
        &'a self,
        alias: &'a Alias,
        exact: Option<&'a str>,
    ) -> impl Iterator<Item = Option<Reasoning>> + 'a {
        [None, Some(Reasoning::ProviderDefault)].into_iter().chain(
            [
                Effort::None,
                Effort::Minimal,
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::XHigh,
                Effort::Max,
            ]
            .into_iter()
            .map(Reasoning::Effort)
            .filter(move |&choice| {
                alias.candidates.iter().any(|id| {
                    exact.is_none_or(|exact| id == exact)
                        && self
                            .candidate(id)
                            .is_some_and(|c| c.control(choice).is_some())
                })
            })
            .map(Some),
        )
    }
}

fn check_candidate(alias: &Alias, id: &str) -> Result<(), ComposerError> {
    if alias.candidates.iter().any(|key| key == id) {
        Ok(())
    } else {
        Err(ComposerError::UnknownSelection)
    }
}
