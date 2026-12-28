//! Offline preview of a single, operator-selected legacy route. No activation or write path.

use eidetica::{
    Snapshot,
    database::DatabaseKey,
    entry::ID,
    state::{ReadScope, StateReader},
};
use serde::Serialize;

use super::{AgentInference, Alias, Candidate, Dialect, InferenceConfig, Reasoning};
use crate::{
    agent_db::{AgentDb, AgentDbConfig},
    backends::BackendManager,
    config::{Backend, Config, Model, ModelApi, ReasoningFormat, ReasoningSummary},
    db_kind::{KIND_AGENT, read_marker_at},
};

/// All labels in the preview are supplied explicitly as public identifiers. No labels
/// are harvested from unrelated config, and this API does not take raw YAML or paths.
pub struct Selection<'a> {
    pub source_peer: &'a str,
    pub agent_root: &'a ID,
    pub legacy_backend: &'a str,
    pub wire_model: &'a str,
    pub backend_id: &'a str,
    pub alias_id: &'a str,
    pub alias_label: &'a str,
    pub candidate_id: &'a str,
}

/// A refusal code with no underlying storage or configuration diagnostics.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    InvalidPublicIdentity,
    WrongAgentRoot,
    AgentSnapshotUnavailable,
    AgentNeedsSingleTip,
    NotAgentDatabase,
    AgentConfigUnavailable,
    AgentNeedsReconciliation,
    RootAgentDefinitions,
    MissingBackend,
    AmbiguousBackend,
    MissingModel,
    AmbiguousModel,
    ConflictingAgentModel,
    IncompatibleReasoning,
    UnsupportedSummaryOmission,
    InvalidProfile,
    ExistingProfileConflict,
    #[cfg(test)]
    ReviewedMappingChanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRequirement {
    ChooseUnspecifiedAgentModel,
    ConfirmImplicitBackend,
    ConfirmProviderDefault,
    ConfirmConfiguredEffortSupport,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unknown {
    OtherSupportedEfforts,
    ContextWindow,
    MaxOutput,
    Modalities,
    Tools,
}

/// A review artifact, not a persisted config or evidence of source identity or binding.
/// Only the existing validated `AgentInference` type represents the candidate profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Mapping {
    pub version: u32,
    pub source_peer: String,
    pub agent_root: ID,
    pub legacy_backend: String,
    pub profile: AgentInference,
    pub review: Vec<ReviewRequirement>,
    pub unknown: Vec<Unknown>,
    pub requires_local_endpoint_and_secret_confirmation: bool,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Preview {
    NeedsReview(Mapping),
    Proposed(Mapping),
    Unchanged(Mapping),
}

// Restrict public labels to plain names. Wire ids can contain namespaces and tags,
// but must not be URLs, qualified filesystem paths or contain userinfo/query text.
fn public_id(id: &str) -> bool {
    id.bytes().any(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn public_wire_model(id: &str) -> bool {
    id.split('/').all(|part| part.split(':').all(public_id))
}

impl Selection<'_> {
    fn validate(&self) -> Result<(), Refusal> {
        if self.agent_root.is_empty()
            || ![
                self.source_peer,
                self.legacy_backend,
                self.backend_id,
                self.alias_id,
                self.candidate_id,
            ]
            .into_iter()
            .all(public_id)
            || !self.alias_label.split(' ').all(public_id)
            || !public_wire_model(self.wire_model)
        {
            return Err(Refusal::InvalidPublicIdentity);
        }
        Ok(())
    }
}

/// Observe the explicitly selected legacy route on a local Agent database.
/// `actor` must have Eidetica Read access at the current verified cut. The
/// database handle selects the target; the supplied key selects the reader.
/// This neither runs verification nor opens a provider, changes an Agent, or
/// confirms an import. The source label is supplied by the caller, not attested.
/// A record without inference is eligible only if its accepted history is legacy.
pub async fn observe(
    source: &Config,
    target: &AgentDb,
    actor: &DatabaseKey,
    selection: &Selection<'_>,
) -> Result<Mapping, Refusal> {
    selection.validate()?;
    require_target_root(target, selection)?;
    let at = capture_agent_cut(target, actor).await?;
    let record = target
        .config_record_at(&at)
        .await
        .map_err(|_| Refusal::AgentConfigUnavailable)?;
    let config =
        AgentDb::decode_config_record(record).map_err(|_| Refusal::AgentConfigUnavailable)?;
    if config.inference.is_none() {
        target
            .require_legacy_model_history(&at)
            .await
            .map_err(|_| Refusal::AgentNeedsReconciliation)?;
    }
    project(source, &config, selection).map(|(mapping, _)| mapping)
}

async fn capture_agent_cut(target: &AgentDb, actor: &DatabaseKey) -> Result<Snapshot, Refusal> {
    let db = target.database();
    let instance = db
        .instance()
        .map_err(|_| Refusal::AgentSnapshotUnavailable)?;
    // Unlike Database::snapshot/current_permission, capture neither promotes
    // pending entries nor honors a diagnostic unverified view of the handle.
    let cut = StateReader::new(&instance, actor)
        .capture(db.root_id(), ReadScope::Verified)
        .await
        .map_err(|_| Refusal::AgentSnapshotUnavailable)?;
    require_agent_cut(target, cut.snapshot()).await?;
    Ok(cut.snapshot().clone())
}

fn require_target_root(target: &AgentDb, selection: &Selection<'_>) -> Result<(), Refusal> {
    if target.database().root_id() != selection.agent_root {
        return Err(Refusal::WrongAgentRoot);
    }
    Ok(())
}

async fn require_agent_cut(target: &AgentDb, at: &Snapshot) -> Result<(), Refusal> {
    if at.tips().len() != 1 {
        return Err(Refusal::AgentNeedsSingleTip);
    }
    if !read_marker_at(target.database(), at)
        .await
        .is_ok_and(|(kind, _)| kind == KIND_AGENT)
    {
        return Err(Refusal::NotAgentDatabase);
    }
    Ok(())
}

#[cfg(test)]
fn preview(
    config: &Config,
    agent: &AgentDbConfig,
    selection: &Selection<'_>,
    reviewed: Option<&Mapping>,
) -> Result<Preview, Refusal> {
    preview_selected(config, agent, selection, reviewed).map(|(preview, _)| preview)
}

// The local confirmation boundary must use the same uniquely selected backend
// as the portable preview, not resolve a second route by a provider label.
#[cfg(test)]
fn preview_selected<'a>(
    config: &'a Config,
    agent: &AgentDbConfig,
    selection: &Selection<'_>,
    reviewed: Option<&Mapping>,
) -> Result<(Preview, &'a Backend), Refusal> {
    let (mapping, backend) = project(config, agent, selection)?;
    // Bind approval to the exact portable projection, not to a raw YAML digest.
    // Changed private connection details are explicitly outside this comparison.
    let preview = match reviewed {
        None => Preview::NeedsReview(mapping),
        Some(reviewed) if *reviewed != mapping => return Err(Refusal::ReviewedMappingChanged),
        Some(_) if agent.inference.is_some() => Preview::Unchanged(mapping),
        Some(_) => Preview::Proposed(mapping),
    };
    Ok((preview, backend))
}

fn project<'a>(
    config: &'a Config,
    agent: &AgentDbConfig,
    selection: &Selection<'_>,
) -> Result<(Mapping, &'a Backend), Refusal> {
    selection.validate()?;
    // The legacy runner refuses this competing Agent config source at startup.
    if config
        .agents
        .as_ref()
        .is_some_and(|agents| !agents.is_empty())
    {
        return Err(Refusal::RootAgentDefinitions);
    }

    let backends = config.backends.as_deref().unwrap_or_default();
    let mut matching_backends = backends
        .iter()
        .filter(|b| b.get_name() == selection.legacy_backend);
    let backend = matching_backends.next().ok_or(Refusal::MissingBackend)?;
    if matching_backends.next().is_some() {
        return Err(Refusal::AmbiguousBackend);
    }
    let mut models = backend
        .models
        .iter()
        .flatten()
        .filter(|m| m.name == selection.wire_model);
    let model = models.next().ok_or(Refusal::MissingModel)?;
    if models.next().is_some() {
        return Err(Refusal::AmbiguousModel);
    }

    let route_review = review_saved_route(agent.model.as_deref(), backends, backend, model)?;
    let (profile, effort_review, unknown) = portable_profile(backend, model, selection)?;
    if agent
        .inference
        .as_ref()
        .is_some_and(|existing| *existing != profile)
    {
        return Err(Refusal::ExistingProfileConflict);
    }
    let mapping = Mapping {
        version: 1,
        source_peer: selection.source_peer.into(),
        agent_root: selection.agent_root.clone(),
        legacy_backend: selection.legacy_backend.into(),
        profile,
        review: route_review.into_iter().chain([effort_review]).collect(),
        unknown,
        requires_local_endpoint_and_secret_confirmation: true,
    };
    Ok((mapping, backend))
}

fn review_saved_route(
    saved: Option<&str>,
    backends: &[Backend],
    backend: &Backend,
    model: &Model,
) -> Result<Option<ReviewRequirement>, Refusal> {
    let Some(saved) = saved else {
        return Ok(Some(ReviewRequirement::ChooseUnspecifiedAgentModel));
    };
    let (legacy_backend, legacy_wire) =
        BackendManager::resolve_configured_model(backends, Some(saved))
            .ok_or(Refusal::ConflictingAgentModel)?;
    if !std::ptr::eq(backend, legacy_backend) || legacy_wire != model.name {
        return Err(Refusal::ConflictingAgentModel);
    }
    let qualified = backend
        .name
        .as_deref()
        .is_some_and(|name| saved.split_once(':') == Some((name, model.name.as_str())));
    if qualified {
        return Ok(None);
    }
    // Reject empty or partially qualified values even if legacy fell back to
    // the selected wire model. Only a literal saved model can be reviewed.
    if saved != model.name {
        return Err(Refusal::ConflictingAgentModel);
    }
    if backends
        .iter()
        .flat_map(|b| b.models.iter().flatten())
        .filter(|m| m.name == saved)
        .nth(1)
        .is_some()
    {
        return Err(Refusal::AmbiguousModel);
    }
    Ok(Some(ReviewRequirement::ConfirmImplicitBackend))
}

fn portable_profile(
    backend: &Backend,
    model: &Model,
    selection: &Selection<'_>,
) -> Result<(AgentInference, ReviewRequirement, Vec<Unknown>), Refusal> {
    let api = backend.api_for_model(&model.name);
    // Keep only the portable behavior, and discard diagnostics that quote legacy labels.
    let configured = model.reasoning.as_ref();
    let effort = backend
        .reasoning_control(&model.name)
        .map_err(|_| Refusal::IncompatibleReasoning)?
        .map(|control| control.effort());
    let dialect = match api {
        ModelApi::ChatCompletions => match configured.and_then(|r| r.format) {
            Some(ReasoningFormat::OpenAI) => Dialect::TopLevel,
            _ => Dialect::Object,
        },
        ModelApi::Responses => {
            // Responses sends auto by default. This profile cannot retain an explicit
            // summary opt-out; converting it to auto would change the request.
            if configured.and_then(|r| r.summary) == Some(ReasoningSummary::None) {
                return Err(Refusal::UnsupportedSummaryOmission);
            }
            Dialect::Object
        }
        ModelApi::AnthropicMessages => Dialect::Unsupported,
    };
    if effort != configured.and_then(|r| r.effort) {
        return Err(Refusal::IncompatibleReasoning);
    }
    let (default_reasoning, review) = if let Some(effort) = effort {
        // A configured wire value alone is not evidence that the route supports it.
        (
            Reasoning::Effort(effort),
            ReviewRequirement::ConfirmConfiguredEffortSupport,
        )
    } else {
        (
            Reasoning::ProviderDefault,
            ReviewRequirement::ConfirmProviderDefault,
        )
    };

    let context_window = model.context_window.map(|window| window as usize);
    // Legacy Chat never used Backend.max_tokens as its ordinary-turn output cap.
    let max_output = match api {
        ModelApi::ChatCompletions => None,
        _ => backend.max_tokens.map(|tokens| tokens as usize),
    };
    let mut unknown = vec![
        Unknown::OtherSupportedEfforts,
        Unknown::Modalities,
        Unknown::Tools,
    ];
    if context_window.is_none() {
        unknown.push(Unknown::ContextWindow);
    }
    if max_output.is_none() {
        unknown.push(Unknown::MaxOutput);
    }
    let profile = AgentInference::try_from(InferenceConfig {
        version: 2,
        default_alias: selection.alias_id.into(),
        aliases: vec![Alias {
            id: selection.alias_id.into(),
            display_name: selection.alias_label.into(),
            default_reasoning,
            candidates: vec![selection.candidate_id.into()],
        }],
        candidates: vec![Candidate {
            id: selection.candidate_id.into(),
            backend_id: selection.backend_id.into(),
            wire_model: selection.wire_model.into(),
            api,
            reasoning_dialect: dialect,
            supported_efforts: effort.into_iter().collect(),
            context_window,
            max_output,
            modalities: None,
            tools: None,
        }],
    })
    .map_err(|_| Refusal::InvalidProfile)?;
    Ok((profile, review, unknown))
}

#[cfg(test)]
mod fixture_import;
#[cfg(test)]
mod private_import;
#[cfg(test)]
mod session;
#[cfg(all(test, unix))]
pub(crate) use session::{
    Preview as SessionPreview, Review as SessionReview, SqliteFixture, entries,
};
#[cfg(test)]
mod tests;
