//! Scoped chat inference view. Only a scoped observation can enable it;
//! neither rendering nor input can discover routes, read history or send.

use std::collections::HashMap;

use chaz_core::config::ReasoningControl;
use chaz_core::inference::{
    AgentInference, Composer, ComposerBinding, Draft, Intent, Mode, Preference, Reasoning,
};
use chaz_core::session::{CallId, parse_mentions};
use eidetica::{Snapshot, entry::ID};

use super::{App, TuiMode};

pub(super) mod client;
mod models;
#[cfg(test)]
mod tests;
pub(super) use models::{model_row_count, models_key, models_rows, scoped_models};

#[cfg_attr(test, derive(Clone))]
struct Observation {
    incarnation: u64,
    target_name: String,
    binding: ComposerBinding,
    frontier: Snapshot,
    profile: AgentInference,
    default_alias: Option<String>,
    by_alias: HashMap<String, (Option<String>, Option<Reasoning>)>,
    mode: Mode,
    recorded: Option<RecordedSend>,
}

/// A projection of one identified, validated send and its own response. In
/// this slice only fixtures supply it. No raw provider metadata crosses this
/// boundary, and the current pin/defaults cannot fill in historical fields.
#[cfg_attr(test, derive(Clone))]
struct RecordedSend {
    session: ID,
    agent: ID,
    call: CallId,
    attempt: String,
    candidate: String,
    requested_model: String,
    reasoning: Option<ReasoningControl>,
    provider_model: Option<String>,
}

#[derive(Default)]
pub(super) struct State {
    observation: Option<Observation>,
    pending: Pending,
    models: Option<models::Editor>,
}

#[derive(Clone, Default)]
struct Pending {
    composer: Option<Composer>,
    defaults: Option<models::DefaultEdit>,
}

impl State {
    pub(super) fn has_observation(&self) -> bool {
        self.observation.is_some()
    }

    // There is intentionally no production observation feed yet. Invalidate
    // at installation, even when multiple updates arrive before the next draw.
    #[cfg(test)]
    fn install(&mut self, observation: Observation) {
        if !self.observation.as_ref().is_some_and(|old| {
            old.incarnation == observation.incarnation
                && old.target_name == observation.target_name
                && old.binding == observation.binding
                && old.mode == observation.mode
        }) {
            self.clear_pending();
        }
        self.observation = Some(observation);
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending = Pending::default();
        self.close_models();
    }

    pub(super) fn close_models(&mut self) {
        self.models = None;
    }

    pub(super) fn retain_target(&mut self, incarnation: u64, agent: Option<&ID>) {
        if self
            .observation
            .as_ref()
            .is_some_and(|obs| obs.incarnation == incarnation && agent != Some(&obs.binding.agent))
        {
            *self = Self::default();
        }
    }

    fn draft(&mut self) -> Option<Draft<'_>> {
        self.pending.draft(self.observation.as_ref()?)
    }
}

impl Pending {
    fn draft<'a>(&'a mut self, obs: &'a Observation) -> Option<Draft<'a>> {
        let intent = obs.intent(self.defaults.as_ref());
        let composer = self
            .composer
            .get_or_insert_with(|| Composer::new(obs.binding.clone(), obs.mode));
        composer.observe(&obs.binding, &obs.profile, &intent).ok()
    }
}

fn ordinary_draft(app: &App) -> bool {
    // The observed target is for ordinary chat, never an explicit recipient.
    // Don't use completion results or names in the UI to resolve mentions.
    (app.paste.literal() || !app.input.trim_start().starts_with('/'))
        && parse_mentions(&app.input).is_empty()
}

fn editable(app: &App) -> bool {
    app.inference.observation.is_some()
        && app.mode == TuiMode::Chat
        && app.overlay.is_none()
        && !app.has_pending_approval()
        && ordinary_draft(app)
}

pub(super) fn reconcile(app: &mut App) {
    if app.mode == TuiMode::Settings(super::SettingsScope::Session)
        && !app.scoped_models_seen
        && app.inference.has_observation()
    {
        app.scoped_models_seen = true;
        app.session_models_cursor = 0;
        app.scroll.session_models = 0;
    }
    let Some(obs) = &app.inference.observation else {
        app.inference.clear_pending();
        return;
    };
    let valid = app.backend_available
        && app.current().is_some_and(|tab| {
            !tab.live.unbound
                && !tab.live.worker_observer
                && tab.job.is_none()
                && tab.live.branch.is_none()
                && tab.session_db.root_id() == &obs.binding.session
                && tab.live.incarnation == obs.incarnation
                && tab.current_agent == obs.target_name
        });
    if !valid {
        app.inference = State::default();
    } else if !ordinary_draft(app) {
        app.inference.clear_pending();
    }
}

pub(super) fn cycle(app: &mut App) {
    if editable(app)
        && let Some(mut draft) = app.inference.draft()
    {
        draft.cycle_reasoning();
    }
}

pub(super) fn cancel(app: &mut App) -> bool {
    if editable(app)
        && (app.inference.pending.defaults.is_some()
            || app.inference.draft().is_some_and(|d| d.pending().is_some()))
    {
        app.inference.clear_pending();
        true
    } else {
        false
    }
}

fn reasoning(choice: Option<Reasoning>) -> &'static str {
    match choice {
        None => "inherit",
        Some(Reasoning::ProviderDefault) => "provider default",
        Some(Reasoning::Effort(effort)) => effort.as_str(),
    }
}

pub(super) fn status(app: &mut App) -> Option<Vec<String>> {
    if let Some(tab) = app.current().filter(|tab| tab.live.pinned_observer) {
        return Some(client::status(tab));
    }
    reconcile(app);
    if app.overlay.is_some() || app.has_pending_approval() {
        return None;
    }
    let draft = app.inference.draft()?;
    let inherited_alias = draft.next_default().alias.id.clone();
    let pending = match draft.pending() {
        None => "Pending: inherit".into(),
        Some(request) => {
            let mode = match request.mode {
                Mode::Prefer => "prefer",
                Mode::Require => "require",
            };
            let mut label = format!(
                "Pending ({mode}): reasoning {}",
                reasoning(request.settings.reasoning)
            );
            if let Some(alias) = request.alias {
                label.push_str(&format!(" · alias {alias}"));
            }
            if let Some(candidate) = request.settings.candidate {
                label.push_str(&format!(" · candidate {candidate}"));
            }
            label
        }
    };
    let obs = app.inference.observation.as_ref()?;
    let (alias, default) = default_status(&obs.profile, obs.intent(None))?;
    let recorded = obs
        .recorded
        .as_ref()
        .filter(|sent| sent.session == obs.binding.session && sent.agent == obs.binding.agent);
    let (sent, provider) = recorded.map_or_else(
        || {
            (
                "Actually sent: unavailable".into(),
                "Provider-reported model: unavailable".into(),
            )
        },
        |sent| {
            let control = sent.reasoning.map_or_else(
                || "reasoning omitted".into(),
                |wire| format!("{}={}", wire.field(), wire.effort().as_str()),
            );
            (
                format!(
                    "Actually sent: {control} · {} ({}) · call {}/{}/{} attempt {}",
                    sent.requested_model,
                    sent.candidate,
                    sent.call.request,
                    sent.call.branch,
                    sent.call.model_sequence,
                    sent.attempt
                ),
                format!(
                    "Provider-reported model: {}",
                    sent.provider_model.as_deref().unwrap_or("unavailable")
                ),
            )
        },
    );
    let mut rows = vec![pending];
    if app.inference.pending.defaults.is_some() {
        let mut staged = "Session defaults staged locally · not applied".to_string();
        if inherited_alias != alias {
            staged.push_str(&format!(" · alias {inherited_alias}"));
        }
        rows.push(staged);
    }
    rows.extend([default, sent, provider]);
    Some(rows)
}

fn default_status<'a>(
    profile: &'a AgentInference,
    intent: Intent<'_>,
) -> Option<(&'a str, String)> {
    let alias = profile.alias(intent.alias.unwrap_or(profile.default_alias()))?;
    let preference = intent
        .by_alias
        .get(alias.id.as_str())
        .copied()
        .unwrap_or_default();
    let mut label = format!(
        "Next default: reasoning {} · alias {}",
        reasoning(Some(
            preference.reasoning.unwrap_or(alias.default_reasoning)
        )),
        alias.id,
    );
    if let Some(candidate) = preference.candidate {
        label.push_str(&format!(" · prefer {candidate}"));
    }
    Some((&alias.id, label))
}
