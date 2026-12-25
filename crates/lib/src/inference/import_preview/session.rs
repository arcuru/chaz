//! Read-only import preview at one actor-authorized legacy Session cut.
//! Agent cuts are read independently, not as an atomic cross-database snapshot.
//! Route confirmations remain explicit; this fixture never imports.

use std::collections::{BTreeMap, BTreeSet};

use eidetica::{
    Database, Snapshot,
    database::DatabaseKey,
    state::{ReadScope, StateReader},
};
use serde::Serialize;

use super::{
    AgentDb, AgentInference, ID, Mapping, Preview as AgentPreview, Reasoning, capture_agent_cut,
    public_id,
};
use crate::{
    config::ReasoningEffort,
    db_kind::{KIND_SESSION, read_marker_at},
    inference::Candidate,
    session::{
        InferenceIntentSettings as Settings, InferenceIntentValue as Intent, RecordRef, Session,
        SessionMeta,
    },
};

struct LegacySession<'a> {
    // Operator-supplied public source label, not a peer attestation.
    peer: &'a str,
    root: &'a ID,
    database: &'a Database,
    actor: &'a DatabaseKey,
}

impl LegacySession<'_> {
    async fn preview(
        &self,
        agent_sources: &[AgentDb],
        routes: &[Route],
        existing: &BTreeMap<ID, Intent>,
        reviewed: Option<&Review>,
    ) -> Result<Preview, Refusal> {
        if !public_id(self.peer) || self.root.is_empty() {
            return Err(Refusal::MissingIdentity);
        }
        if self.database.root_id() != self.root {
            return Err(Refusal::WrongSessionRoot);
        }
        let instance = self
            .database
            .instance()
            .map_err(|_| Refusal::SessionSnapshotUnavailable)?;
        // Do not use Database::snapshot: that can promote pending history.
        let cut = StateReader::new(&instance, self.actor)
            .capture(self.root, ReadScope::Verified)
            .await
            .map_err(|_| Refusal::SessionSnapshotUnavailable)?;
        let at = cut.snapshot();
        if at.tips().len() != 1 {
            return Err(Refusal::SessionNeedsSingleTip);
        }
        if !read_marker_at(self.database, at)
            .await
            .is_ok_and(|(kind, _)| kind == KIND_SESSION)
        {
            return Err(Refusal::NotSessionDatabase);
        }
        let history = Session::history_at(self.database, at)
            .await
            .map_err(|_| Refusal::SessionSnapshotUnavailable)?;
        history.require_legacy().map_err(|_| Refusal::NotLegacy)?;
        let (meta, reasoning) = history
            .legacy_import_metadata()
            .await
            .map_err(|_| Refusal::InvalidLegacyMetadata)?;
        let reasoning: Vec<_> = reasoning.into_iter().collect();
        let source = Source {
            peer: self.peer,
            root: self.root,
            at,
            meta: &meta,
            reasoning: &reasoning,
        };
        let attached = attachments(&source)?;
        let profiles = observe_profiles(&attached, agent_sources, self.actor).await?;
        map_review(&source, &attached, &profiles, routes, existing, reviewed)
    }
}

struct ObservedProfile {
    inference: AgentInference,
    config: RecordRef,
}

async fn observe_profiles(
    attached: &BTreeMap<ID, &str>,
    sources: &[AgentDb],
    actor: &DatabaseKey,
) -> Result<BTreeMap<ID, ObservedProfile>, Refusal> {
    let mut by_root = BTreeMap::new();
    for agent in sources {
        let root = agent.database().root_id();
        if !attached.contains_key(root) {
            return Err(Refusal::OrphanIdentity);
        }
        if by_root.insert(root, agent).is_some() {
            return Err(Refusal::DuplicateIdentity);
        }
    }
    if by_root.len() != attached.len() {
        return Err(Refusal::MissingAgentSource);
    }

    let mut profiles = BTreeMap::new();
    for (root, agent) in by_root {
        let at = capture_agent_cut(agent, actor)
            .await
            .map_err(Refusal::Agent)?;
        let (config, reference) = agent
            .config_record_at(&at)
            .await
            .and_then(|record| agent.bind_config_record(&at, record))
            .map_err(|_| Refusal::Agent(super::Refusal::AgentConfigUnavailable))?;
        let inference = config.inference.ok_or(Refusal::MissingAgentProfile)?;
        profiles.insert(
            root.clone(),
            ObservedProfile {
                inference,
                config: reference,
            },
        );
    }
    Ok(profiles)
}

struct Source<'a> {
    peer: &'a str,
    root: &'a ID,
    at: &'a Snapshot,
    meta: &'a SessionMeta,
    // Retained PR metadata: the map key is itself a serialized JSON pair.
    // A list lets the fixture refuse repeated keys instead of collapsing them.
    reasoning: &'a [(String, Option<ReasoningEffort>)],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Route {
    mapping: Mapping,
    selectors: BTreeSet<String>,
}

impl Route {
    /// Each selector must have been explicitly resolved to this exact route on
    /// the historical peer. A wire model or backend label alone is not evidence
    /// that an unqualified or implicitly prefixed selector meant this route.
    fn confirmed(preview: AgentPreview, selectors: &[&str]) -> Result<Self, Refusal> {
        let mapping = match preview {
            AgentPreview::NeedsReview(_) => return Err(Refusal::UnapprovedRoute),
            AgentPreview::Proposed(mapping) | AgentPreview::Unchanged(mapping) => mapping,
        };
        let mut route = Self {
            mapping,
            selectors: BTreeSet::new(),
        };
        let (backend, wire) = route.pair();
        let qualified = format!("{backend}:{wire}");
        if selectors
            .iter()
            .any(|&saved| saved != wire && saved != qualified)
        {
            return Err(Refusal::InvalidSelector);
        }
        route
            .selectors
            .extend(selectors.iter().map(|&saved| saved.to_owned()));
        Ok(route)
    }

    // A legacy Agent import approval describes exactly one alias and candidate.
    fn candidate(&self) -> &Candidate {
        &self.mapping.profile.0.candidates[0]
    }

    fn pair(&self) -> (&str, &str) {
        (&self.mapping.legacy_backend, &self.candidate().wire_model)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Refusal {
    MissingIdentity,
    WrongSessionRoot,
    SessionSnapshotUnavailable,
    SessionNeedsSingleTip,
    NotSessionDatabase,
    NotLegacy,
    InvalidLegacyMetadata,
    DuplicateIdentity,
    OrphanIdentity,
    MissingAgentSource,
    MissingAgentProfile,
    Agent(super::Refusal),
    UnapprovedRoute,
    InvalidSelector,
    MissingMapping,
    AmbiguousMapping,
    ConflictingMapping,
    InvalidReasoningKey,
    UnmappedReasoning,
    IncompatibleReasoning,
    ExistingIntentConflict,
    ReviewedMappingChanged,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AgentReview {
    pub(crate) config: RecordRef,
    default_alias: String,
    routes: BTreeMap<String, Route>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_model: Option<String>,
    pub(crate) intent: Intent,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Review {
    version: u32,
    source_peer: String,
    session_root: ID,
    at: Snapshot,
    pub(crate) agents: BTreeMap<ID, AgentReview>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Preview {
    NeedsReview(Review),
    Proposed(Review),
    Unchanged(Review),
}

fn map_review(
    source: &Source<'_>,
    attached: &BTreeMap<ID, &str>,
    profiles: &BTreeMap<ID, ObservedProfile>,
    routes: &[Route],
    existing: &BTreeMap<ID, Intent>,
    reviewed: Option<&Review>,
) -> Result<Preview, Refusal> {
    if profiles
        .keys()
        .chain(existing.keys())
        .any(|root| !attached.contains_key(root))
    {
        return Err(Refusal::OrphanIdentity);
    }
    let mut agents = BTreeMap::new();
    for root in attached.keys() {
        let profile = profiles.get(root).ok_or(Refusal::MissingMapping)?;
        agents.insert(
            root.clone(),
            AgentReview {
                config: profile.config.clone(),
                default_alias: profile.inference.default_alias().into(),
                routes: BTreeMap::new(),
                selected_model: None,
                intent: Intent::default(),
            },
        );
    }

    let mut selectors = BTreeMap::new();
    for route in routes {
        let root = &route.mapping.agent_root;
        let agent = agents.get_mut(root).ok_or(Refusal::OrphanIdentity)?;
        let alias = &route.mapping.profile.0.aliases[0];
        let candidate = route.candidate();
        let profile = &profiles[root].inference;
        if route.mapping.source_peer != source.peer
            || profile.alias(&alias.id) != Some(alias)
            || profile.candidate(&candidate.id) != Some(candidate)
        {
            return Err(Refusal::ConflictingMapping);
        }
        if agent
            .routes
            .values()
            .any(|other| other.pair() == route.pair() || other.candidate().id == candidate.id)
            || agent
                .routes
                .insert(alias.id.clone(), route.clone())
                .is_some()
        {
            return Err(Refusal::AmbiguousMapping);
        }
        for saved in &route.selectors {
            if selectors
                .insert(saved, route.pair())
                .is_some_and(|other| other != route.pair())
            {
                return Err(Refusal::AmbiguousMapping);
            }
        }
    }

    for (root, agent) in &mut agents {
        // Incomplete coverage could silently omit a shared legacy reasoning pin
        // from one recipient, or bind it to only one of several eligible aliases.
        if agent.routes.len() != profiles[root].inference.0.aliases.len() {
            return Err(Refusal::MissingMapping);
        }
        if let Some(saved) = source.meta.resolve_model_for_agent(attached[root]) {
            let (alias, _) = agent
                .routes
                .iter()
                .find(|(_, route)| route.selectors.contains(saved))
                .ok_or(Refusal::MissingMapping)?;
            agent.intent.alias = Some(alias.clone());
            agent.selected_model = Some(saved.into());
        }
    }
    apply_reasoning(source.reasoning, &mut agents)?;

    let review = Review {
        version: 1,
        source_peer: source.peer.into(),
        session_root: source.root.clone(),
        at: source.at.clone(),
        agents,
    };
    // Agent revisions, the Session cut and route approvals can change without
    // changing the resulting intent.
    if reviewed.is_some_and(|approved| *approved != review) {
        return Err(Refusal::ReviewedMappingChanged);
    }
    let proposed = nonempty(
        review
            .agents
            .iter()
            .map(|(root, agent)| (root, &agent.intent)),
    );
    let existing = nonempty(existing.iter());
    let unchanged = existing == proposed;
    if !existing.is_empty() && !unchanged {
        return Err(Refusal::ExistingIntentConflict);
    }
    Ok(match reviewed {
        None => Preview::NeedsReview(review),
        Some(_) if unchanged => Preview::Unchanged(review),
        Some(_) => Preview::Proposed(review),
    })
}

fn nonempty<'a>(
    intents: impl Iterator<Item = (&'a ID, &'a Intent)>,
) -> BTreeMap<&'a ID, &'a Intent> {
    intents
        .filter(|(_, intent)| intent.alias.is_some() || !intent.by_alias.is_empty())
        .collect()
}

fn attachments<'a>(source: &Source<'a>) -> Result<BTreeMap<ID, &'a str>, Refusal> {
    if !public_id(source.peer)
        || source.root.is_empty()
        || source.at.is_empty()
        || source.at.tips().iter().any(ID::is_empty)
        || source.meta.agents.is_empty()
    {
        return Err(Refusal::MissingIdentity);
    }
    let mut attached = BTreeMap::new();
    let mut names = BTreeSet::new();
    for agent in &source.meta.agents {
        let root = ID::parse(&agent.db_id).map_err(|_| Refusal::MissingIdentity)?;
        let name = agent.display_name.as_str();
        if root.is_empty() || name.trim().is_empty() {
            return Err(Refusal::MissingIdentity);
        }
        if !names.insert(name) || attached.insert(root, name).is_some() {
            return Err(Refusal::DuplicateIdentity);
        }
    }
    if source
        .meta
        .agent_models
        .keys()
        .any(|name| !names.contains(name.as_str()))
    {
        return Err(Refusal::OrphanIdentity);
    }
    Ok(attached)
}

fn apply_reasoning(
    pins: &[(String, Option<ReasoningEffort>)],
    agents: &mut BTreeMap<ID, AgentReview>,
) -> Result<(), Refusal> {
    let mut seen = BTreeSet::new();
    for (key, effort) in pins {
        let pair: (&str, &str) =
            serde_json::from_str(key).map_err(|_| Refusal::InvalidReasoningKey)?;
        if serde_json::to_string(&pair).expect("string pair") != *key || !seen.insert(pair) {
            return Err(Refusal::InvalidReasoningKey);
        }
        let reasoning = effort.map_or(Reasoning::ProviderDefault, Reasoning::Effort);
        let mut matched = false;
        // These old pins were session-wide by route, including routes not
        // selected right now. Retain each on all matching historical roots.
        for agent in agents.values_mut() {
            for (alias, route) in &agent.routes {
                if route.pair() == pair {
                    if route.candidate().control(reasoning).is_none() {
                        return Err(Refusal::IncompatibleReasoning);
                    }
                    matched = true;
                    agent.intent.by_alias.insert(
                        alias.clone(),
                        Settings {
                            reasoning: Some(reasoning),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        if !matched {
            return Err(Refusal::UnmappedReasoning);
        }
    }
    Ok(())
}

mod tests;
#[cfg(unix)]
pub(crate) use tests::sqlite::{SqliteFixture, entries};
