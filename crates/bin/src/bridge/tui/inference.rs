//! Scoped chat inference view. Only a scoped observation can enable it;
//! neither rendering nor input can discover routes, read history or send.

use std::collections::HashMap;

use chaz_core::inference::{
    AgentInference, Change, Composer, ComposerBinding, DefaultsPatch, Draft, Intent, Mode,
    ObservedChoice, Preference, Reasoning,
};
use chaz_core::session::{PublishedSend as RecordedSend, parse_mentions};
use eidetica::{Snapshot, entry::ID};

use super::{App, TuiMode};

pub(super) mod client;
mod models;
#[cfg(all(test, unix))]
mod submission_tests;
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

#[derive(Default)]
pub(super) struct State {
    observation: Option<Observation>,
    pending: Pending,
    models: Option<models::Editor>,
}

#[derive(Clone, Default)]
struct Pending {
    composer: Option<Composer>,
    defaults: Option<DefaultsPatch>,
    observed: Option<ObservedChoice>,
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
        if self
            .observed
            .as_ref()
            .is_some_and(|o| o.binding != obs.binding)
        {
            return None;
        }
        let intent = obs.intent(self.defaults.as_ref());
        let composer = self
            .composer
            .get_or_insert_with(|| Composer::new(obs.binding.clone(), obs.mode));
        composer.observe(&obs.binding, &obs.profile, &intent).ok()
    }

    fn track(&mut self, obs: &Observation) {
        if self.defaults.is_some() || self.composer.as_ref().is_some_and(Composer::has_request) {
            // Preserve the cut on which the explicit draft began, even if
            // unrelated Session updates arrive before Keep or submission.
            self.observed.get_or_insert_with(|| ObservedChoice {
                binding: obs.binding.clone(),
                frontier: obs.frontier.clone(),
            });
        } else {
            self.observed = None;
        }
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

fn active_observation(app: &App, obs: &Observation) -> bool {
    app.backend_available
        && app.current().is_some_and(|tab| {
            !tab.live.unbound
                && !tab.live.worker_observer
                && tab.job.is_none()
                && tab.live.branch.is_none()
                && tab.session_db.root_id() == &obs.binding.session
                && tab.live.incarnation == obs.incarnation
                && tab.current_agent == obs.target_name
        })
}

/// Extract only in the disposable submission harness. No Enter path calls
/// this; extracting does not consume the draft or touch the database.
#[cfg(test)]
fn fixture_submission(app: &App) -> anyhow::Result<chaz_core::inference::Submission> {
    use anyhow::{Context, ensure};
    use chaz_core::inference::Submission;

    let state = &app.inference;
    let obs = state
        .observation
        .as_ref()
        .context("missing scoped observation")?;
    ensure!(
        editable(app) && active_observation(app, obs),
        "draft is outside the observed Session or Agent"
    );
    let pending = &state.pending;
    let one_call = pending
        .composer
        .as_ref()
        .map(|composer| composer.owned_request(&obs.binding))
        .transpose()?
        .flatten();
    match (&pending.defaults, one_call) {
        (None, None) => Ok(Submission::Ordinary),
        (edit, request) => {
            let observed = pending
                .observed
                .clone()
                .context("missing explicit draft binding")?;
            ensure!(
                observed.binding == obs.binding,
                "stale explicit draft binding"
            );
            if let Some(edit) = edit {
                Ok(Submission::Edit {
                    observed,
                    edit: edit.clone(),
                    one_call: request,
                })
            } else {
                Ok(Submission::OneCall {
                    observed,
                    request: request.context("missing answer request")?,
                })
            }
        }
    }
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
    if !active_observation(app, obs) {
        app.inference = State::default();
    } else if !ordinary_draft(app) {
        app.inference.clear_pending();
    }
}

pub(super) fn cycle(app: &mut App) {
    if !editable(app) {
        return;
    }
    let state = &mut app.inference;
    if let Some(obs) = state.observation.as_ref()
        && let Some(mut draft) = state.pending.draft(obs)
    {
        draft.cycle_reasoning();
        state.pending.track(obs);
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

fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Prefer => "prefer",
        Mode::Require => "require",
    }
}

fn request_details(
    alias: Option<&str>,
    candidate: Option<&str>,
    effort: Option<Reasoning>,
) -> String {
    let mut label = format!("reasoning {}", reasoning(effort));
    if let Some(alias) = alias {
        label.push_str(&format!(" · alias {alias}"));
    }
    if let Some(candidate) = candidate {
        label.push_str(&format!(" · candidate {candidate}"));
    }
    label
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
        Some(request) => format!(
            "Pending ({}): {}",
            mode_label(request.mode),
            request_details(
                request.alias,
                request.settings.candidate,
                request.settings.reasoning
            )
        ),
    };
    let obs = app.inference.observation.as_ref()?;
    let (alias, default) = default_status(&obs.profile, obs.intent(None))?;
    let recorded = obs.recorded.as_ref().filter(|sent| {
        sent.answer.database == obs.binding.session.to_string() && sent.agent == obs.binding.agent
    });
    let mut rows = vec![pending];
    if app.inference.pending.defaults.is_some() {
        let mut staged = "Session defaults staged locally · not applied".to_string();
        if inherited_alias != alias {
            staged.push_str(&format!(" · alias {inherited_alias}"));
        }
        rows.push(staged);
    }
    rows.push(default);
    rows.extend(recorded_status(recorded, None));
    Some(rows)
}

fn recorded_status(recorded: Option<&RecordedSend>, answer_number: Option<usize>) -> [String; 2] {
    let Some(sent) = recorded else {
        return [
            "Actually sent: unavailable".into(),
            "Provider-reported model: unavailable".into(),
        ];
    };
    let answer = answer_number.map_or_else(String::new, |n| format!("answer #{n} · "));
    let control = sent.reasoning.map_or_else(
        || "reasoning omitted".into(),
        |wire| format!("{}={}", wire.field(), wire.effort().as_str()),
    );
    [
        format!(
            "Actually sent: {answer}{control} · {} ({}) · transport {} · call {}/{}/{} attempt {}",
            sent.requested_model,
            sent.candidate,
            sent.ordinal,
            sent.call.request,
            sent.call.branch,
            sent.call.model_sequence,
            sent.attempt
        ),
        format!(
            "Provider-reported model: {}",
            sent.provider_model.as_deref().unwrap_or("unavailable")
        ),
    ]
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
