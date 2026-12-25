//! Local Settings editor for a fixture-observed Agent. Keeping changes only
//! stages them beside the chat draft; this page has no submission path.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent};

use super::super::{SessionSettingsCategory, SettingsFocus, SettingsScope};
use super::*;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Change<T> {
    Set(T),
    Reset,
}

impl<T: PartialEq> Change<T> {
    fn between(observed: Option<T>, desired: Option<T>) -> Option<Self> {
        if observed == desired {
            None
        } else {
            Some(desired.map_or(Self::Reset, Self::Set))
        }
    }
}

fn value<'a, T, V>(
    observed: Option<V>,
    change: Option<&'a Change<T>>,
    project: impl FnOnce(&'a T) -> V,
) -> Option<V> {
    match change {
        None => observed,
        Some(Change::Set(value)) => Some(project(value)),
        Some(Change::Reset) => None,
    }
}

#[derive(Clone, Default)]
struct AliasEdit {
    candidate: Option<Change<String>>,
    reasoning: Option<Change<Reasoning>>,
}

#[derive(Clone)]
pub(super) struct DefaultEdit {
    binding: ComposerBinding,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "retained for a later explicit submission")
    )]
    frontier: Snapshot,
    alias: Option<Change<String>>,
    by_alias: BTreeMap<String, AliasEdit>,
}

impl DefaultEdit {
    fn new(obs: &Observation) -> Self {
        Self {
            binding: obs.binding.clone(),
            frontier: obs.frontier.clone(),
            alias: None,
            by_alias: BTreeMap::new(),
        }
    }

    fn prune(&mut self) -> bool {
        self.by_alias
            .retain(|_, edit| edit.candidate.is_some() || edit.reasoning.is_some());
        self.alias.is_some() || !self.by_alias.is_empty()
    }
}

impl Observation {
    pub(super) fn preference(&self, alias: &str) -> Preference<'_> {
        self.by_alias
            .get(alias)
            .map_or_else(Preference::default, |(candidate, reasoning)| Preference {
                candidate: candidate.as_deref(),
                reasoning: *reasoning,
            })
    }

    fn default_alias_at<'a>(&'a self, edit: Option<&'a DefaultEdit>) -> Option<&'a str> {
        value(
            self.default_alias.as_deref(),
            edit.and_then(|e| e.alias.as_ref()),
            String::as_str,
        )
    }

    fn preference_at<'a>(&'a self, id: &str, edit: Option<&'a DefaultEdit>) -> Preference<'a> {
        let observed = self.preference(id);
        let Some(edit) = edit.and_then(|e| e.by_alias.get(id)) else {
            return observed;
        };
        Preference {
            candidate: value(observed.candidate, edit.candidate.as_ref(), String::as_str),
            reasoning: value(observed.reasoning, edit.reasoning.as_ref(), |choice| {
                *choice
            }),
        }
    }

    pub(super) fn intent<'a>(&'a self, edit: Option<&'a DefaultEdit>) -> Intent<'a> {
        let edit = edit.filter(|edit| edit.binding == self.binding);
        Intent {
            alias: self.default_alias_at(edit),
            by_alias: self
                .by_alias
                .keys()
                .chain(edit.into_iter().flat_map(|e| e.by_alias.keys()))
                .map(|id| (id.as_str(), self.preference_at(id, edit)))
                .collect(),
        }
    }
}

pub(super) struct Editor {
    pending: Pending,
    fields_alias: Option<String>,
}

#[derive(Clone, Copy)]
enum Row {
    DefaultAlias,
    FieldsAlias,
    DefaultCandidate,
    DefaultReasoning,
    AnswerMode,
    AnswerAlias,
    AnswerCandidate,
    AnswerReasoning,
    Keep,
}

impl Row {
    const ALL: [Self; 9] = [
        Self::DefaultAlias,
        Self::FieldsAlias,
        Self::DefaultCandidate,
        Self::DefaultReasoning,
        Self::AnswerMode,
        Self::AnswerAlias,
        Self::AnswerCandidate,
        Self::AnswerReasoning,
        Self::Keep,
    ];
}

pub(in crate::bridge::tui) fn scoped_models(
    app: &App,
    scope: SettingsScope,
    category: usize,
) -> bool {
    scope == SettingsScope::Session
        && SessionSettingsCategory::ALL.get(category) == Some(&SessionSettingsCategory::Models)
        && (app.scoped_models_seen || app.inference.observation.is_some())
}

fn next<T: Copy + PartialEq>(choices: impl Iterator<Item = T>, current: T) -> Option<T> {
    choices.skip_while(|value| *value != current).nth(1)
}

fn cycle_id<'a>(
    ids: impl Iterator<Item = &'a str>,
    current: Option<&'a str>,
    reset: bool,
) -> Option<String> {
    if reset {
        None
    } else {
        next(std::iter::once(None).chain(ids.map(Some)), current)
            .flatten()
            .map(str::to_owned)
    }
}

fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Prefer => "prefer",
        Mode::Require => "require",
    }
}

fn field(label: &str, value: &str, changed: bool) -> String {
    format!("{}{label}: {value}", if changed { "* " } else { "  " })
}

impl Editor {
    fn fields_alias<'a>(&'a self, obs: &'a Observation) -> &'a str {
        self.fields_alias
            .as_deref()
            .or_else(|| obs.default_alias_at(self.pending.defaults.as_ref()))
            .unwrap_or(obs.profile.default_alias())
    }

    fn defaults_rows(&self, obs: &Observation) -> [String; 4] {
        let id = self.fields_alias(obs);
        let edit = self.pending.defaults.as_ref();
        let fields = edit.and_then(|e| e.by_alias.get(id));
        let preference = obs.preference_at(id, edit);
        let alias = obs.default_alias_at(edit);
        [
            field(
                "Default alias",
                alias.unwrap_or("inherit"),
                edit.is_some_and(|e| e.alias.is_some()),
            ),
            field("Edit defaults for alias", id, false),
            field(
                "Default prefer",
                preference.candidate.unwrap_or("inherit"),
                fields.is_some_and(|e| e.candidate.is_some()),
            ),
            field(
                "Default reasoning",
                reasoning(preference.reasoning),
                fields.is_some_and(|e| e.reasoning.is_some()),
            ),
        ]
    }

    fn step_default(&mut self, obs: &Observation, row: Row, reset: bool) {
        let id = self.fields_alias(obs);
        let Some(alias) = obs.profile.alias(id) else {
            return;
        };
        let aliases = || obs.profile.aliases().map(|alias| alias.id.as_str());
        let observed = obs.preference(id);
        let desired = obs.preference_at(id, self.pending.defaults.as_ref());
        let current_alias = obs.default_alias_at(self.pending.defaults.as_ref());
        if matches!(row, Row::FieldsAlias) {
            self.fields_alias = (!reset).then(|| {
                next(aliases(), id)
                    .or_else(|| aliases().next())
                    .unwrap_or(obs.profile.default_alias())
                    .to_owned()
            });
            return;
        }

        let mut edit = self
            .pending
            .defaults
            .clone()
            .unwrap_or_else(|| DefaultEdit::new(obs));
        let mut alias_changed = false;
        match row {
            Row::DefaultAlias => {
                let selected = cycle_id(aliases(), current_alias, reset);
                let inherited = obs.profile.default_alias();
                alias_changed =
                    current_alias.unwrap_or(inherited) != selected.as_deref().unwrap_or(inherited);
                edit.alias = Change::between(obs.default_alias.clone(), selected);
                self.fields_alias = None;
            }
            Row::DefaultCandidate => {
                let selected = cycle_id(
                    alias.candidates.iter().map(String::as_str),
                    desired.candidate,
                    reset,
                );
                edit.by_alias.entry(id.to_owned()).or_default().candidate =
                    Change::between(observed.candidate.map(str::to_owned), selected);
            }
            Row::DefaultReasoning => {
                let selected = if reset {
                    None
                } else {
                    next(
                        obs.profile.reasoning_choices(alias, None),
                        desired.reasoning,
                    )
                    .flatten()
                };
                edit.by_alias.entry(id.to_owned()).or_default().reasoning =
                    Change::between(observed.reasoning, selected);
            }
            _ => unreachable!("not a default field"),
        }
        if alias_changed
            && self
                .pending
                .draft(obs)
                .and_then(|d| d.pending().map(|r| r.alias.is_none()))
                == Some(true)
            && let Some(composer) = self.pending.composer.as_mut()
        {
            // An inherited answer field was scoped to the previous alias.
            composer.clear();
        }
        self.pending.defaults = edit.prune().then_some(edit);
    }

    fn step_answer(&mut self, obs: &Observation, row: Row, reset: bool) {
        let Some(mut draft) = self.pending.draft(obs) else {
            return;
        };
        match row {
            Row::AnswerMode => draft.set_mode(if reset {
                obs.mode
            } else {
                match draft.mode() {
                    Mode::Prefer => Mode::Require,
                    Mode::Require => Mode::Prefer,
                }
            }),
            Row::AnswerAlias => {
                let selected = cycle_id(
                    obs.profile.aliases().map(|alias| alias.id.as_str()),
                    draft.pending().and_then(|r| r.alias),
                    reset,
                );
                // Values only come from the pinned list (or inherit).
                let _ = draft.select_alias(selected.as_deref());
            }
            Row::AnswerCandidate => {
                let ids = draft.selected_alias().candidates.iter().map(String::as_str);
                let selected = cycle_id(
                    ids,
                    draft.pending().and_then(|r| r.settings.candidate),
                    reset,
                );
                let _ = draft.select_candidate(selected.as_deref());
            }
            Row::AnswerReasoning if reset => draft.reset_reasoning(),
            Row::AnswerReasoning => draft.cycle_reasoning(),
            _ => unreachable!("not an answer field"),
        }
    }
}

pub(in crate::bridge::tui) fn models_rows(app: &mut App) -> Option<(String, Vec<String>)> {
    if !ordinary_draft(app) {
        return None;
    }
    let state = &mut app.inference;
    let obs = state.observation.as_ref()?;
    let editor = state.models.get_or_insert_with(|| Editor {
        pending: state.pending.clone(),
        fields_alias: None,
    });
    let mut rows = Vec::from(editor.defaults_rows(obs));
    let Some(draft) = editor.pending.draft(obs) else {
        state.models = None;
        return None;
    };
    let request = draft.pending();
    let answer_alias = request.and_then(|r| r.alias).map_or_else(
        || format!("inherit ({})", draft.next_default().alias.id),
        str::to_owned,
    );
    rows.extend([
        field(
            "Answer mode",
            mode_label(draft.mode()),
            draft.mode() != obs.mode,
        ),
        field(
            "Answer alias",
            &answer_alias,
            request.is_some_and(|r| r.alias.is_some()),
        ),
        field(
            "Answer candidate",
            request
                .and_then(|r| r.settings.candidate)
                .unwrap_or("inherit"),
            request.is_some_and(|r| r.settings.candidate.is_some()),
        ),
        field(
            "Answer reasoning",
            reasoning(request.and_then(|r| r.settings.reasoning)),
            request.is_some_and(|r| r.settings.reasoning.is_some()),
        ),
        "  Keep staged for draft".into(),
    ]);
    Some((obs.target_name.clone(), rows))
}

// Only called after the Settings modal/approval gates. `true` consumes an
// action even when the observation is no longer available: no legacy fallback.
pub(in crate::bridge::tui) fn models_key(app: &mut App, key: KeyEvent) -> bool {
    let focus = app.settings_focus;
    if key.code == KeyCode::Enter && focus == SettingsFocus::Category {
        if app.inference.observation.is_some() {
            app.settings_focus = SettingsFocus::List;
        }
        return true;
    }
    if focus != SettingsFocus::List || !matches!(key.code, KeyCode::Enter | KeyCode::Char('r')) {
        return false;
    }
    if !key.modifiers.is_empty() || !ordinary_draft(app) {
        return true;
    }
    let state = &mut app.inference;
    let Some(obs) = state.observation.as_ref() else {
        return true;
    };
    // Don't apply input to an unseen replacement observation in the same
    // event batch, even when its target name and row numbers look unchanged.
    let Some(editor) = state.models.as_mut() else {
        return true;
    };
    let row = Row::ALL[app.session_models_cursor.min(Row::ALL.len() - 1)];
    let reset = key.code == KeyCode::Char('r');
    match row {
        Row::DefaultAlias | Row::FieldsAlias | Row::DefaultCandidate | Row::DefaultReasoning => {
            editor.step_default(obs, row, reset)
        }
        Row::AnswerMode | Row::AnswerAlias | Row::AnswerCandidate | Row::AnswerReasoning => {
            editor.step_answer(obs, row, reset)
        }
        Row::Keep if !reset => {
            state.pending = state.models.take().expect("rendered editor").pending;
            app.close_settings();
        }
        Row::Keep => {}
    }
    true
}

pub(in crate::bridge::tui) fn model_row_count(app: &App) -> usize {
    if app.inference.observation.is_some() {
        Row::ALL.len()
    } else {
        0
    }
}
