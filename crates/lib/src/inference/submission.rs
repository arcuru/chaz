//! Owned, non-writing choices for one submitted message. These are not
//! storage records or a grant to execute anything.

use std::collections::BTreeMap;

use eidetica::Snapshot;

use super::{CallRequest, ComposerBinding, Mode, Reasoning};

/// The choice's original observation, not permission to select a host pin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedChoice {
    pub binding: ComposerBinding,
    pub frontier: Snapshot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change<T> {
    Set(T),
    Reset,
}

impl<T: PartialEq> Change<T> {
    pub fn between(observed: Option<T>, desired: Option<T>) -> Option<Self> {
        (observed != desired).then(|| desired.map_or(Self::Reset, Self::Set))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsPatch {
    pub candidate: Option<Change<String>>,
    pub reasoning: Option<Change<Reasoning>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefaultsPatch {
    pub alias: Option<Change<String>>,
    pub by_alias: BTreeMap<String, SettingsPatch>,
}

impl DefaultsPatch {
    /// Remove rows for which the editor has no remaining explicit changes.
    pub fn prune(&mut self) -> bool {
        self.by_alias
            .retain(|_, edit| edit.candidate.is_some() || edit.reasoning.is_some());
        self.alias.is_some() || !self.by_alias.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnswerRequest {
    pub mode: Mode,
    pub alias: Option<String>,
    pub candidate: Option<String>,
    pub reasoning: Option<Reasoning>,
}

impl From<CallRequest<'_>> for AnswerRequest {
    fn from(request: CallRequest<'_>) -> Self {
        Self {
            mode: request.mode,
            alias: request.alias.map(str::to_owned),
            candidate: request.settings.candidate.map(str::to_owned),
            reasoning: request.settings.reasoning,
        }
    }
}

/// A client edit is sparse. The fixture can use a different edit payload for
/// explicit conflict resolution without putting it in the TUI contract.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Submission<E = DefaultsPatch> {
    #[default]
    Ordinary,
    Edit {
        observed: ObservedChoice,
        edit: E,
        one_call: Option<AnswerRequest>,
    },
    OneCall {
        observed: ObservedChoice,
        request: AnswerRequest,
    },
}
