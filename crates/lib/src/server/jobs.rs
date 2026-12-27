//! Executor validation and recovery for submitter-owned local Agent jobs.

use super::Server;
use crate::grants::Grants;
use crate::session::JobRequest;
use crate::session::jobs::{
    AcceptedAgentJob, JobPin, JobState, PinnedTargetKind, StagedAgentDefinition, read_accepted_job,
};
use crate::session::{EntryType, Session, SessionCatalogEntry, SessionStatus};
use crate::tool::ScopedTools;
use crate::types::ConversationId;
use anyhow::Context as _;
use eidetica::entry::ID;
use eidetica::store::DocStore;
use std::collections::BTreeMap;

pub(super) fn job_wait_ready(state: &JobState) -> bool {
    state.is_terminal()
        || matches!(
            state,
            JobState::Interrupted { .. } | JobState::NeedsInput { .. }
        )
}

// Keep native error details out of tool replies without turning a denied
// read into a negative membership check or a reason to try another Agent.
fn route_read_error(error: anyhow::Error) -> anyhow::Error {
    use crate::agent_db::BoundConfigError;
    let denied = error
        .downcast_ref::<eidetica::Error>()
        .is_some_and(|e| e.is_authentication_error() || e.is_permission_denied())
        || matches!(
            error.downcast_ref::<BoundConfigError>(),
            Some(BoundConfigError::Unauthorized(_))
        );
    error.context(if denied {
        "Role route access denied"
    } else {
        "Role route data unavailable"
    })
}

impl Server {
    /// Job authority cannot use the permissive per-turn hydrator: an unreadable
    /// DB must retry, not fall back to YAML or a previously hydrated snapshot.
    pub(super) async fn read_job_config(
        &self,
        entry: &crate::hosted_index::DbEntry,
    ) -> anyhow::Result<crate::agent_db::AgentDbConfig> {
        let unavailable = || format!("job authority unavailable for Agent {}", entry.display_name);
        let db = self
            .registry
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await
            .with_context(unavailable)?
            .with_context(unavailable)?;
        // read_config defaults only for a genuinely absent payload. Open, read,
        // type and decode errors stay unprefixed so adoption holds retryably.
        let config = db.read_config().await.with_context(unavailable)?;
        anyhow::ensure!(
            self.agent_folders().is_none() || config.prompt_sources.is_some(),
            "job authority unavailable: agent configuration migration blocked"
        );
        Ok(config)
    }

    fn direct_target(&self, reference: &str) -> Option<crate::hosted_index::DbEntry> {
        ID::parse(reference)
            .ok()
            .filter(|id| !id.is_empty())
            .map_or_else(
                || self.agent_index.find_by_name(reference),
                |id| self.agent_index.find_by_id(&id),
            )
    }

    fn current_pin(
        entry: &crate::hosted_index::DbEntry,
        cfg: &crate::agent_db::AgentDbConfig,
    ) -> Option<JobPin> {
        cfg.role_binding
            .as_ref()
            .map(|binding| JobPin::direct(entry.db_id.to_string(), binding.pin().clone()))
    }

    /// Check the entire order before considering its first entry. It is not
    /// evidence of membership, native access, or authority to run a job.
    fn role_order(&self, role: &str) -> anyhow::Result<Vec<ID>> {
        anyhow::ensure!(
            ID::parse(role).is_ok_and(|id| !id.is_empty() && id.to_string() == role),
            "role_ref must be a full Role DB ID"
        );
        let order = self
            .role_routes
            .get()
            .and_then(|routes| routes.get(role))
            .filter(|order| !order.is_empty())
            .context("missing Role preference order")?;
        let mut seen = std::collections::HashSet::new();
        order
            .iter()
            .map(|root| {
                let id = ID::parse(root)
                    .ok()
                    .filter(|id| !id.is_empty() && id.to_string() == *root)
                    .context("invalid Agent DB ID in Role preference order")?;
                anyhow::ensure!(
                    seen.insert(root),
                    "duplicate Agent in Role preference order"
                );
                Ok(id)
            })
            .collect()
    }

    /// On admission only verify the prefix through the selected Agent. Never
    /// consult a later candidate if that Agent lost eligibility.
    async fn role_target(
        &self,
        role: &str,
        expected: Option<&JobPin>,
    ) -> anyhow::Result<(String, JobPin)> {
        let order = self.role_order(role).map_err(|error| match expected {
            Some(_) => anyhow::anyhow!("invalid published job: {error}"),
            None => error,
        })?;
        const DRIFT: &str = "invalid published job: Role route changed";
        if let Some(pin) = expected {
            anyhow::ensure!(order.iter().any(|id| id.to_string() == pin.agent_id), DRIFT);
        }
        self.load_hosted_indices()
            .await
            .context("Role candidate index unavailable")?;
        for id in order {
            let entry = self
                .agent_index
                .find_by_id(&id)
                .context("Role candidate not hosted")?;
            anyhow::ensure!(
                self.agent_index
                    .find_unique_by_name(&entry.display_name)
                    .context("conflicting Role candidate identity")?
                    .as_ref()
                    == Some(&entry),
                "Role candidate identity unavailable"
            );
            // Unlike legacy direct jobs, absence of a record cannot prove an
            // opt-out. Require a readable accepted frontier even for skips.
            let db = self
                .registry
                .open_agent_db(&id, Some(&entry.pubkey))
                .await
                .map_err(route_read_error)?
                .context("Role candidate key unavailable")?;
            let at = db
                .database()
                .snapshot()
                .await
                .map_err(|e| route_read_error(e.into()))?;
            anyhow::ensure!(at.tips().len() == 1, "ambiguous Role candidate frontier");
            let (cfg, _) = Box::pin(db.read_config_bound(&at))
                .await
                .map_err(|e| route_read_error(e.into()))?;
            let Some(crate::role_db::RoleBinding::V1 { pin, routing: true }) =
                cfg.role_binding.filter(|b| b.pin().role_id == role)
            else {
                anyhow::ensure!(expected.is_none_or(|p| p.agent_id != id.to_string()), DRIFT);
                continue;
            };
            let selected = JobPin {
                agent_id: id.to_string(),
                role: pin,
                target_kind: PinnedTargetKind::Role,
            };
            anyhow::ensure!(expected.is_none_or(|p| p == &selected), DRIFT);
            let revision = Box::pin(self.read_role(&selected.role))
                .await
                .map_err(route_read_error)?;
            if revision.retired {
                anyhow::ensure!(expected.is_none(), DRIFT);
                anyhow::bail!("Role retired");
            }
            return Ok((entry.display_name, selected));
        }
        anyhow::bail!("no eligible Role candidate")
    }

    /// The name-keyed runtime must still represent the exact pinned identity.
    fn request_target(&self, request: &JobRequest) -> anyhow::Result<crate::hosted_index::DbEntry> {
        let target = if let Some(pin) = &request.pin {
            self.agent_index.find_by_id(&ID::parse(&pin.agent_id)?)
        } else {
            self.direct_target(&request.target)
        }
        .context("target Agent not hosted on executor")?;
        anyhow::ensure!(
            request.pin.is_none()
                || (request.target == target.display_name
                    && self
                        .agent_index
                        .find_by_name(&target.display_name)
                        .is_some_and(|e| e.db_id == target.db_id)),
            "invalid published job: pinned target differs"
        );
        Ok(target)
    }

    /// Derive authority from the parent and hosted target. Only the executor validates jobs.
    async fn derive_job_definition(
        &self,
        request: &JobRequest,
    ) -> anyhow::Result<(StagedAgentDefinition, crate::hosted_index::DbEntry)> {
        let parent_id = request.parent_id.as_str();
        let parent_row = self
            .registry
            .list_sessions()
            .await?
            .into_iter()
            .find(|row| row.session_db_id == parent_id)
            .ok_or_else(|| anyhow::anyhow!("parent session not indexed"))?;
        anyhow::ensure!(
            !parent_row
                .source
                .as_deref()
                .is_some_and(|s| s.starts_with("spawn:")),
            "spawned parent has no recoverable job authority"
        );
        anyhow::ensure!(
            !parent_row
                .source
                .as_deref()
                .is_some_and(|source| source.starts_with("job-stage:")
                    && !source.starts_with("job-stage:submitter:")),
            "obsolete staged job cannot be a parent"
        );
        let (_, parent_db) = self.registry.open_session(parent_id).await?;
        let inherited = if parent_row
            .source
            .as_deref()
            .is_some_and(|s| s.starts_with("job-stage:submitter:"))
        {
            let accepted = read_accepted_job(&parent_db)
                .await?
                .ok_or_else(|| anyhow::anyhow!("job parent is not accepted"))?;
            Some(accepted.definition)
        } else {
            None
        };
        let parent = Session::new(ConversationId(parent_id.to_string()), parent_db.clone()).await;
        let meta = parent.read_meta().await;
        anyhow::ensure!(
            meta.agents.len() == 1
                && meta
                    .host_agent_db_id
                    .as_deref()
                    .is_none_or(|id| id == meta.agents[0].db_id),
            "job parent requires exactly one hosted Agent"
        );
        let parent_name = &meta.agents[0].display_name;
        self.agents
            .get(parent_name)
            .ok_or_else(|| anyhow::anyhow!("parent Agent not hosted"))?;
        let parent_host = self
            .agent_index
            .find_by_name(parent_name)
            .ok_or_else(|| anyhow::anyhow!("invalid published job: parent Agent not hosted"))?;
        anyhow::ensure!(
            meta.agents[0].db_id == parent_host.db_id.to_string()
                && meta.agents[0].home_pubkey.as_deref()
                    == Some(parent_host.pubkey.to_string().as_str()),
            "invalid published job: parent Agent is not home on executor"
        );
        let parent_agent = self
            .agents
            .build_from_db_config(parent_name, &self.read_job_config(&parent_host).await?);
        let strict_capabilities = strict_session_capabilities(&parent_db).await?;
        anyhow::ensure!(
            meta.capabilities == strict_capabilities
                && inherited.as_ref().map_or(
                    strict_capabilities == Grants::default(),
                    |authority| strict_capabilities == authority.capability_ceiling
                        && authority.target == *parent_name
                ),
            "narrow or malformed parent scope is not supported by local broad jobs"
        );
        let target = self.request_target(request)?;
        let target_name = target.display_name.clone();
        self.agents
            .get(&target_name)
            .ok_or_else(|| anyhow::anyhow!("target Agent runtime unavailable"))?;
        let target_agent = self
            .agents
            .build_from_db_config(&target_name, &self.read_job_config(&target).await?);
        let parent_active = self
            .active_extensions_for_agent(parent_id, parent_name)
            .await;
        let parent_tools = ScopedTools::new(self.tools.clone(), parent_agent.allowed_tools.clone())
            .with_active_extensions(Some(parent_active));
        let mut tool_ceilings = BTreeMap::new();
        for name in parent_tools.permitted_names() {
            if name == "spawn_worker"
                || inherited
                    .as_ref()
                    .is_some_and(|authority| !authority.tool_ceilings.contains_key(&name))
            {
                continue;
            }
            let tool = parent_tools
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("parent tool disappeared during admission"))?;
            let policy = self.policies.resolve(tool.as_ref());
            let grants = policy
                .grants
                .attenuate(Some(&strict_capabilities))
                .attenuate(Some(&parent_agent.capabilities))
                .attenuate(parent_agent.grants.get(&name))
                .attenuate(
                    inherited
                        .as_ref()
                        .and_then(|authority| authority.tool_ceilings.get(&name)),
                );
            tool_ceilings.insert(name, grants);
        }
        let ceiling = strict_capabilities.attenuate(Some(&parent_agent.capabilities));
        let definition = StagedAgentDefinition {
            target: target_name.clone(),
            task: request.task.clone(),
            executor_pubkey: target.pubkey.to_string(),
            call_depth: inherited
                .as_ref()
                .map_or(1, |authority| authority.call_depth + 1),
            max_call_depth: inherited
                .as_ref()
                .map_or(parent_agent.max_spawn_depth as usize, |authority| {
                    authority.max_call_depth
                })
                .min(target_agent.max_spawn_depth as usize),
            allowed_tools: tool_ceilings.keys().cloned().collect(),
            tool_ceilings,
            capability_ceiling: ceiling.clone(),
        };
        anyhow::ensure!(
            definition.call_depth <= definition.max_call_depth && definition.call_depth <= 128,
            "spawn depth exceeds Agent ceiling"
        );
        Ok((definition, target))
    }

    /// Publication metadata alone is not admission. Keep the transcript and
    /// executor-only checks out of local provenance reads.
    pub(crate) async fn published_request(
        group: &eidetica::Database,
        db: &eidetica::Database,
        child_txn: &eidetica::Transaction,
    ) -> anyhow::Result<JobRequest> {
        let id = db.root_id().to_string();
        let request = crate::session::SessionRegistry::read_job_request_in_txn(child_txn).await?;
        let label = JobRequest::source(&id, request.pin.as_ref())?;
        let txn = group.new_transaction().await?;
        let routing = txn
            .get_store::<DocStore>("sessions")
            .await?
            .get_all()
            .await?;
        let catalog = txn
            .get_store::<DocStore>("session_catalog")
            .await?
            .get_all()
            .await?;
        let route: Option<String> = routing.get(&id).map(|value| value.try_into()).transpose()?;
        let entry = SessionCatalogEntry::from_catalog(&catalog, &id)
            .map_err(|error| anyhow::anyhow!("invalid published job: {error:#}"))?;
        anyhow::ensure!(
            route.as_deref() == Some(label.as_str())
                && entry.is_some_and(|row| row.source.as_deref() == Some(label.as_str())
                    && row.status == SessionStatus::Active),
            "invalid published job: catalog differs"
        );
        let txn = child_txn;
        let marker = txn.get_store::<DocStore>("meta").await?.get_all().await?;
        let kind: Option<String> = marker.get("kind").map(|v| v.try_into()).transpose()?;
        let name: Option<String> = marker
            .get("display_name")
            .map(|v| v.try_into())
            .transpose()?;
        anyhow::ensure!(
            kind.as_deref() == Some(crate::db_kind::KIND_SESSION)
                && name.as_deref() == Some(label.as_str()),
            "invalid published job: marker differs"
        );
        anyhow::ensure!(
            !request.parent_id.is_empty()
                && !request.target.is_empty()
                && !request.task.is_empty()
                && request.parent_id != id,
            "invalid published job: empty request or self-parent"
        );
        let root = ID::parse(&request.parent_id)
            .map_err(|error| anyhow::anyhow!("invalid published job: parent ID: {error}"))?;
        let settings = db
            .get_settings()
            .await?
            .get_auth_doc_for_validation()
            .await?;
        let key = format!("delegations.{root}");
        let delegation = match settings.get(&key) {
            Some(eidetica::crdt::doc::Value::Doc(doc)) => {
                eidetica::auth::types::DelegatedTreeRef::try_from(doc).map_err(|error| {
                    anyhow::anyhow!("invalid published job: delegation: {error}")
                })?
            }
            _ => anyhow::bail!("invalid published job: no parent delegation"),
        };
        anyhow::ensure!(
            delegation.tree.root == root
                && delegation.permission_bounds.max == eidetica::auth::types::Permission::Admin(0)
                && delegation.permission_bounds.min.is_none(),
            "invalid published job: parent delegation differs"
        );
        Ok(request)
    }

    /// Prewritten requests are data, not execution authority. A malformed
    /// published child is rejected; unavailable parent/Agent state retries.
    async fn inspect_published_job(
        &self,
        db: &eidetica::Database,
    ) -> anyhow::Result<(JobRequest, String, Option<AcceptedAgentJob>)> {
        let id = db.root_id().to_string();
        let snapshot = db.snapshot().await?;
        let txn = db.new_transaction_at(&snapshot).await?;
        let request = Self::published_request(self.registry.chaz_group(), db, &txn).await?;
        let child = Box::pin(Session::try_new_at(
            ConversationId(id),
            db.clone(),
            &snapshot,
        ))
        .await?;
        let accepted = crate::session::jobs::read_accepted_job_in_txn(&txn).await?;
        let mut entries = child.entries_with_ids();
        let (directive_id, first) = match accepted.as_ref() {
            Some(job) => entries.find(|(id, _)| id.as_str() == job.directive_id),
            None => entries.next(),
        }
        .ok_or_else(|| anyhow::anyhow!("invalid published job: missing Directive"))?;
        let remaining = || {
            child
                .entries_with_ids()
                .filter(|(id, _)| *id != directive_id)
        };
        if let Some(job) = &accepted {
            let ids: Vec<_> = remaining()
                .filter(|(_, entry)| entry.entry_type == EntryType::Directive)
                .map(|(id, _)| id.as_str())
                .collect();
            Box::pin(crate::session::jobs::input::validate_directives_in_txn(
                &txn, job, &ids,
            ))
            .await?;
        }
        anyhow::ensure!(
            first.entry_type == EntryType::Directive
                && first.content == request.task
                && first.sender == "submitter"
                && (accepted.is_some() || remaining().next().is_none()),
            "invalid published job: altered or multiple Directives"
        );
        if let Some(job) = &accepted {
            // Execution writes the admitted Agent name, not the submitted reference.
            anyhow::ensure!(
                !remaining().any(|(_, entry)| entry.entry_type == EntryType::Message
                    && entry.sender != job.definition.target),
                "invalid published job: Message sender differs from accepted target"
            );
        }
        Ok((request, directive_id.as_str().to_string(), accepted))
    }

    /// Complete the parent's admission check before deriving a nested child's
    /// authority, rather than nesting two large validators on one poll stack.
    /// Ancestor validation failures hold rather than permanently rejecting a
    /// descendant so transient parent/ancestor read errors remain retryable.
    async fn validate_job_parent(&self, parent_id: &str) -> anyhow::Result<()> {
        let (_, parent_db) = self.registry.open_session(parent_id).await?;
        let parent_is_job = self.registry.list_sessions().await?.iter().any(|row| {
            row.session_db_id == parent_id
                && row
                    .source
                    .as_deref()
                    .is_some_and(|source| source.starts_with("job-stage:"))
        });
        if parent_is_job {
            anyhow::ensure!(
                Box::pin(self.validate_accepted_job(&parent_db))
                    .await
                    .with_context(|| "job parent validation failed")?
                    .is_some(),
                "job parent is not accepted"
            );
        }
        Ok(())
    }

    async fn accept_published_job(&self, db: &eidetica::Database) -> anyhow::Result<()> {
        anyhow::ensure!(self.executor_authorized, "client cannot admit agent jobs");
        let (request, directive_id, _) = Box::pin(self.inspect_published_job(db)).await?;
        Box::pin(self.validate_job_parent(&request.parent_id)).await?;
        let (definition, target) = Box::pin(self.derive_job_definition(&request))
            .await
            .map_err(|error| {
                if error
                    .to_string()
                    .contains("narrow or malformed parent scope")
                    || error.to_string().contains("spawn depth exceeds")
                    || error
                        .to_string()
                        .contains("target Agent not hosted on executor")
                {
                    anyhow::anyhow!("invalid published job: {error}")
                } else {
                    error
                }
            })?;
        let id = db.root_id().to_string();
        if let Some(existing) = read_accepted_job(db).await? {
            anyhow::ensure!(
                existing.parent_id == request.parent_id
                    && existing.pin == request.pin
                    && existing.directive_id == directive_id
                    && existing.definition == definition,
                "invalid published job: acceptance differs"
            );
            return Ok(());
        }
        // Another adopter may attach the Agent between reads. Validate one
        // strict snapshot, not a fallback view against a newer strict view.
        let meta = crate::session::try_read_meta_from_db(db)
            .await
            .map_err(|error| anyhow::anyhow!("invalid published job: metadata: {error}"))?;
        anyhow::ensure!(
            meta.host_agent_db_id
                .as_deref()
                .is_none_or(|home| home == target.db_id.to_string()),
            "invalid published job: malformed Agent/home scope"
        );
        anyhow::ensure!(
            (meta.agents.is_empty()
                || (meta.agents.len() == 1
                    && meta.agents[0].db_id == target.db_id.to_string()
                    && meta.agents[0].display_name == target.display_name
                    && meta.agents[0].home_pubkey.as_deref()
                        == Some(target.pubkey.to_string().as_str())))
                && (meta.capabilities == Grants::default()
                    || meta.capabilities == definition.capability_ceiling),
            "invalid published job: includes untrusted execution scope"
        );
        // Attachment grants session membership. Check pending routes before
        // that write as well as at the final acceptance boundary below.
        let routed = request
            .pin
            .as_ref()
            .filter(|p| p.target_kind == PinnedTargetKind::Role);
        if let Some(pin) = routed {
            Box::pin(self.role_target(&pin.role.role_id, Some(pin))).await?;
        }
        if meta.agents.is_empty() {
            self.registry.attach_agent_to_session(&id, &target).await?;
        }
        Session::new(ConversationId(id.clone()), db.clone())
            .await
            .update_meta(|meta| meta.capabilities = definition.capability_ceiling.clone())
            .await?;
        anyhow::ensure!(
            self.peer_is_home_for(&id, &target.display_name).await,
            "target Agent is hosted on another peer"
        );
        // Membership matters only at acceptance. Later checks still rederive
        // live scope and require current native access to the accepted pin.
        if let Some(pin) = routed {
            let (name, _) = Box::pin(self.role_target(&pin.role.role_id, Some(pin))).await?;
            anyhow::ensure!(
                name == request.target,
                "invalid published job: Role target differs"
            );
        } else {
            anyhow::ensure!(
                Self::current_pin(&target, &self.read_job_config(&target).await?) == request.pin,
                "invalid published job: adopted Role differs from request"
            );
            if let Some(pin) = &request.pin {
                self.read_role(&pin.role).await?;
            }
        }
        let accepted = AcceptedAgentJob {
            pin: request.pin,
            parent_id: request.parent_id,
            definition,
            directive_id,
        };
        let txn = db.new_transaction().await?;
        accepted.write(&txn).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Install a restartable child runtime only after child-scope revalidation.
    pub(super) async fn register_accepted_job(
        &self,
        child_db: &eidetica::Database,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(self.executor_authorized, "client cannot adopt agent jobs");
        if crate::session::jobs::read_job_rejection(child_db)
            .await?
            .is_some()
        {
            return Ok(true);
        }
        // Only a published submitter child can be adopted; legacy staged rows
        // must not be treated as runnable.
        let submitter_row = crate::db_kind::read_marker(child_db)
            .await
            .is_some_and(|(_, marker)| marker.starts_with("job-stage:submitter:"));
        if !submitter_row {
            return Ok(false);
        }
        if read_accepted_job(child_db).await?.is_none()
            && let Err(error) = Box::pin(self.accept_published_job(child_db)).await
        {
            if error.to_string().starts_with("invalid published job:") {
                crate::session::jobs::reject_job(child_db, &error.to_string()).await?;
                return Ok(true);
            }
            return Err(error);
        }
        let Some(accepted) = self.validate_accepted_job(child_db).await? else {
            return Ok(false);
        };
        let session_db_id = child_db.root_id().to_string();
        let participating = match self.agent_index.find_by_name(&accepted.definition.target) {
            Some(target) => {
                let executor = crate::session::execution::job_executor(
                    &target.db_id.to_string(),
                    &target.pubkey.to_string(),
                );
                crate::session::execution::participants(child_db)
                    .await?
                    .iter()
                    .any(|participation| participation.executor == executor)
            }
            None => false,
        };
        if participating
            && self
                .peer_is_home_for(&session_db_id, &accepted.definition.target)
                .await
        {
            // A crash may have split participation/start/receipt from its
            // projection. Reconstruct it without replaying an attempt.
            self.record_participating_job(child_db, &accepted).await?;
        }
        if self.watched.lock().await.contains(&session_db_id) {
            return Ok(true);
        }
        let allowed = Some(accepted.definition.allowed_tools.clone());
        self.sessions.lock().await.insert(
            session_db_id.clone(),
            super::SessionRuntime {
                accepted_job: Some(accepted.clone()),
                backend: self.default_backend.clone(),
                agent_override: Some(accepted.definition.target.clone()),
                worker_prompt: None,
                worker_model: None,
                worker_role_suffix: None,
                approval_tx: None,
                call_depth: accepted.definition.call_depth,
                max_call_depth: accepted.definition.max_call_depth,
                parent_tools: Some(ScopedTools::new(self.tools.clone(), allowed)),
                completion_tx: None,
            },
        );
        if let Err(error) = self
            .claim_runtime(
                child_db,
                accepted.definition.target.clone(),
                accepted.definition.call_depth,
                crate::config::RuntimeMode::Always,
            )
            .await
        {
            self.sessions.lock().await.remove(&session_db_id);
            return Err(error);
        }
        let tx = self.notify_tx.clone();
        let sid = session_db_id.clone();
        let callback = child_db
            .on_write(move |_, _| {
                let tx = tx.clone();
                let sid = sid.clone();
                Box::pin(async move {
                    let _ = tx.send(super::ProcessingCommand::Wake(sid)).await;
                    Ok(())
                })
            })
            .await;
        match callback {
            Ok(callback) => callback.detach(),
            Err(error) => {
                self.deregister_session(&session_db_id).await;
                return Err(error.into());
            }
        }
        self.watched.lock().await.insert(session_db_id.clone());
        // Reconcile the persisted Directive even if the acceptance commit
        // preceded this callback or the process restarted after acceptance.
        let _ = self
            .notify_tx
            .send(super::ProcessingCommand::Wake(session_db_id))
            .await;
        Ok(true)
    }

    /// Walk from child to root instead of recursively polling large service
    /// futures: even a two-level job chain exceeds a normal test-thread stack.
    async fn validate_published_chain(
        &self,
        child_db: &eidetica::Database,
    ) -> anyhow::Result<AcceptedAgentJob> {
        let mut original = None;
        let mut current = child_db.clone();
        for _ in 0..128 {
            let (request, directive_id, accepted) =
                Box::pin(self.inspect_published_job(&current)).await?;
            let accepted =
                accepted.ok_or_else(|| anyhow::anyhow!("job ancestor has no acceptance"))?;
            original.get_or_insert_with(|| accepted.clone());
            anyhow::ensure!(
                (1..=128).contains(&accepted.definition.call_depth)
                    && accepted.definition.call_depth <= accepted.definition.max_call_depth,
                "accepted job has invalid depth"
            );
            anyhow::ensure!(
                request.parent_id == accepted.parent_id
                    && directive_id == accepted.directive_id
                    && request.pin == accepted.pin,
                "accepted job request differs"
            );
            let (_, parent_db) = self.registry.open_session(&request.parent_id).await?;
            let parent_row = self
                .registry
                .list_sessions()
                .await?
                .into_iter()
                .find(|row| row.session_db_id == request.parent_id)
                .ok_or_else(|| anyhow::anyhow!("job ancestor parent is not indexed"))?;
            if parent_row
                .source
                .as_deref()
                .is_some_and(|source| source.starts_with("job-stage:submitter:"))
            {
                let parent = read_accepted_job(&parent_db)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("job ancestor parent is not accepted"))?;
                anyhow::ensure!(
                    parent.definition.call_depth.checked_add(1)
                        == Some(accepted.definition.call_depth),
                    "accepted job parent chain has invalid depth"
                );
            }
            let (mut expected, target) = Box::pin(self.derive_job_definition(&request)).await?;
            if let Some(pin) = &accepted.pin {
                self.read_role(&pin.role).await?;
            }
            // Upgrading the core registry must neither strand older jobs nor
            // add job_reply to their pinned tool scope.
            if !accepted.definition.tool_ceilings.contains_key("job_reply") {
                expected.tool_ceilings.remove("job_reply");
                expected.allowed_tools.retain(|name| name != "job_reply");
            }
            anyhow::ensure!(
                accepted.definition == expected,
                "accepted job authority differs from parent"
            );
            let meta = Session::new(
                ConversationId(current.root_id().to_string()),
                current.clone(),
            )
            .await
            .read_meta()
            .await;
            anyhow::ensure!(
                meta.agents == strict_session_agents(&current).await?
                    && meta.agents.len() == 1
                    && meta.agents[0].db_id == target.db_id.to_string()
                    && meta.agents[0].display_name == target.display_name
                    && meta
                        .host_agent_db_id
                        .as_deref()
                        .is_none_or(|home| home == target.db_id.to_string())
                    && meta.agents[0].home_pubkey.as_deref()
                        == Some(target.pubkey.to_string().as_str())
                    && strict_session_capabilities(&current).await? == expected.capability_ceiling,
                "accepted job Agent/home or scope differs"
            );
            if !parent_row
                .source
                .as_deref()
                .is_some_and(|source| source.starts_with("job-stage:submitter:"))
            {
                return original.ok_or_else(|| anyhow::anyhow!("job has no acceptance"));
            }
            current = parent_db;
        }
        anyhow::bail!("accepted job parent chain exceeds depth limit")
    }

    /// Use the runtime installed by admission, not a best-effort marker read,
    /// to choose the dispatch path. Recheck persisted evidence on every wake.
    pub(super) async fn execution_job(
        &self,
        db: &eidetica::Database,
    ) -> anyhow::Result<Option<AcceptedAgentJob>> {
        let accepted = self.validate_accepted_job(db).await?;
        self.require_execution_registration(db, accepted.as_ref())
            .await?;
        Ok(accepted)
    }

    pub(super) async fn require_execution_registration(
        &self,
        db: &eidetica::Database,
        accepted: Option<&AcceptedAgentJob>,
    ) -> anyhow::Result<()> {
        let registered = self
            .sessions
            .lock()
            .await
            .get(&db.root_id().to_string())
            .and_then(|runtime| runtime.accepted_job.clone());
        anyhow::ensure!(
            accepted == registered.as_ref(),
            "job acceptance differs from registration"
        );
        if accepted.is_none() {
            self.registry.require_non_job(db).await?;
        }
        Ok(())
    }

    /// A marker or Directive alone cannot authorize local execution.
    pub(super) async fn validate_accepted_job(
        &self,
        child_db: &eidetica::Database,
    ) -> anyhow::Result<Option<AcceptedAgentJob>> {
        if read_accepted_job(child_db).await?.is_none() {
            return Ok(None);
        }
        Ok(Some(
            Box::pin(self.validate_published_chain(child_db)).await?,
        ))
    }
}

async fn strict_session_agents(
    db: &eidetica::Database,
) -> anyhow::Result<Vec<crate::session::AgentRef>> {
    let txn = db.new_transaction().await?;
    let doc = txn.get_store::<DocStore>("meta").await?.get_all().await?;
    match doc.get("agents") {
        None => Ok(Vec::new()),
        Some(value) => {
            let json: String = value.try_into()?;
            Ok(serde_json::from_str(&json)?)
        }
    }
}

async fn strict_session_capabilities(db: &eidetica::Database) -> anyhow::Result<Grants> {
    let txn = db.new_transaction().await?;
    let doc = txn.get_store::<DocStore>("meta").await?.get_all().await?;
    match doc.get("capabilities") {
        None => Ok(Grants::default()),
        Some(value) => {
            let json: String = value.try_into()?;
            Ok(serde_json::from_str(&json)?)
        }
    }
}

impl Server {
    /// Inspect a job by its session DB ID. A handle is not an authorization
    /// grant; opening the DB still enforces Eidetica session permissions.
    pub async fn job_status(
        &self,
        session_db_id: &str,
    ) -> anyhow::Result<crate::session::jobs::JobStatus> {
        let (_, db) = match self.registry.open_session(session_db_id).await {
            Ok(opened) => opened,
            Err(_) => self.registry.open_job_session(session_db_id).await?,
        };
        let live = self.live_attempts.lock().await.clone();
        crate::session::jobs::status_from_db(&db, &live, self.executor_authorized).await
    }

    /// One execution branch's transcript, bounded, through the same session
    /// access as `job_status`. Peer transcripts are evidence, not input.
    pub async fn job_execution_transcript(
        &self,
        session_db_id: &str,
        execution_id: &str,
        search: &str,
        offset: usize,
        limit: usize,
    ) -> anyhow::Result<Vec<crate::session::TurnTranscriptRecord>> {
        let (_, db) = match self.registry.open_session(session_db_id).await {
            Ok(opened) => opened,
            Err(_) => self.registry.open_job_session(session_db_id).await?,
        };
        crate::session::execution::view_transcript(&db, execution_id, search, offset, limit).await
    }

    /// Ordering corrections appended after a branch had already delivered.
    /// The delivered receipt is unchanged; this is how a parent learns of it.
    pub async fn job_execution_corrections(
        &self,
        session_db_id: &str,
    ) -> anyhow::Result<Vec<String>> {
        let (_, db) = match self.registry.open_session(session_db_id).await {
            Ok(opened) => opened,
            Err(_) => self.registry.open_job_session(session_db_id).await?,
        };
        let mut corrections: Vec<_> = crate::session::execution::notices(&db)
            .await?
            .into_iter()
            .filter(|notice| notice.correction)
            .collect();
        corrections.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(corrections
            .into_iter()
            .take(4)
            .map(|notice| notice.text)
            .collect())
    }

    /// Serialize local answers with adoption. An ID is correlation, not authority.
    pub(crate) async fn reply_agent_job(
        &self,
        parent_id: &str,
        session_db_id: &str,
        question_id: &str,
        reply: &str,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.executor_authorized, "only an executor can answer jobs");
        let (_, db) = self.registry.open_job_session(session_db_id).await?;
        let lock = self.registration_lock(session_db_id).await;
        let _guard = lock.lock().await;
        let accepted = Box::pin(self.validate_accepted_job(&db))
            .await?
            .ok_or_else(|| anyhow::anyhow!("job not accepted"))?;
        anyhow::ensure!(
            accepted.parent_can_reply(),
            "job clarification unavailable: direct parent tool scope lacks job_reply"
        );
        anyhow::ensure!(
            accepted.parent_id == parent_id
                && self
                    .peer_is_home_for(session_db_id, &accepted.definition.target)
                    .await,
            "job parent or home differs"
        );
        crate::session::jobs::input::reply(&db, &accepted, question_id, reply).await
    }

    /// A timed-out wait returns current durable status; execution continues.
    pub async fn wait_job(
        &self,
        session_db_id: &str,
        deadline: std::time::Duration,
    ) -> anyhow::Result<crate::session::jobs::JobStatus> {
        anyhow::ensure!(
            deadline <= std::time::Duration::from_secs(300),
            "job wait must be bounded to 300 seconds"
        );
        let (_, db) = match self.registry.open_session(session_db_id).await {
            Ok(opened) => opened,
            Err(_) => self.registry.open_job_session(session_db_id).await?,
        };
        let notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let notify_on_write = notify.clone();
        let _callback = db
            .on_write(move |_, _| {
                let notify = notify_on_write.clone();
                async move {
                    notify.notify_one();
                    Ok(())
                }
            })
            .await?;
        let observation = async {
            loop {
                let status = self.job_status(session_db_id).await?;
                if job_wait_ready(&status.state) {
                    return Ok(status);
                }
                tokio::select! {
                    _ = notify.notified() => {},
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {},
                }
            }
        };
        // Keep the nested status read out of the timeout's inline storage.
        // Moving it through the timeout can overflow a spawned turn's debug stack.
        match tokio::time::timeout(deadline, Box::pin(observation)).await {
            Ok(result) => result,
            Err(_) => self.job_status(session_db_id).await,
        }
    }
}

impl Server {
    /// Publish a delegated child to the watched catalog without executing it.
    /// An uncertain publication is not safe to retry: inspect the catalog first.
    pub async fn submit_agent_job(
        &self,
        parent_id: &str,
        agent_ref: &str,
        task: &str,
    ) -> anyhow::Result<String> {
        self.submit_agent_job_with_contract(parent_id, agent_ref, task, None)
            .await
    }

    /// Submit to one locally preferred, consenting Agent. Role IDs are never
    /// inferred from names or accepted as an alternative on the direct path.
    pub async fn submit_role_job(
        &self,
        parent_id: &str,
        role_ref: &str,
        task: &str,
    ) -> anyhow::Result<String> {
        self.submit_role_job_with_contract(parent_id, role_ref, task, None)
            .await
    }

    pub(crate) async fn submit_role_job_with_contract(
        &self,
        parent_id: &str,
        role_ref: &str,
        task: &str,
        contract: Option<&crate::output_contract::Contract>,
    ) -> anyhow::Result<String> {
        let (target, pin) = Box::pin(self.role_target(role_ref, None)).await?;
        let request = JobRequest {
            parent_id: parent_id.to_owned(),
            target,
            task: task.to_owned(),
            pin: Some(pin),
        };
        // Admission is not a filter over the list. Fail here on the chosen
        // Agent; the executor must still derive its own authority later.
        Box::pin(self.validate_job_parent(parent_id)).await?;
        Box::pin(self.derive_job_definition(&request)).await?;
        self.publish_job(parent_id, &request.target, task, request.pin, contract)
            .await
    }

    pub(crate) async fn submit_agent_job_with_contract(
        &self,
        parent_id: &str,
        agent_ref: &str,
        task: &str,
        contract: Option<&crate::output_contract::Contract>,
    ) -> anyhow::Result<String> {
        // Unknown names retain the existing executor-side rejection path.
        // Never treat an unreadable hosted definition as unbound.
        let target = self.direct_target(agent_ref);
        let pin = match &target {
            Some(entry) => Self::current_pin(entry, &Box::pin(self.read_job_config(entry)).await?),
            None => None,
        };
        // Preserve the original reference on v1; converting an explicit DB
        // ID to a display name could silently retarget a name collision.
        let name = match (&target, &pin) {
            (Some(entry), Some(_)) => entry.display_name.as_str(),
            _ => agent_ref,
        };
        self.publish_job(parent_id, name, task, pin, contract).await
    }

    async fn publish_job(
        &self,
        parent_id: &str,
        name: &str,
        task: &str,
        pin: Option<JobPin>,
        contract: Option<&crate::output_contract::Contract>,
    ) -> anyhow::Result<String> {
        let prepared = Box::pin(
            self.registry
                .prepare_agent_job_with_options(parent_id, name, task, pin, contract),
        )
        .await?;
        let handle = prepared.db.root_id().to_string();
        let result = self.registry.publish_agent_job(prepared).await;
        #[cfg(test)]
        let result = result.and_then(|id| {
            anyhow::ensure!(
                !self
                    .lose_publication_ack
                    .swap(false, std::sync::atomic::Ordering::Relaxed),
                "lost acknowledgement"
            );
            Ok(id)
        });
        result.map(|id| id.0).with_context(|| format!(
            "job publication outcome uncertain for {handle}; inspect this session in the catalog, do not resubmit"
        ))
    }
}

impl Server {
    /// Only the executor with the accepted Agent/home identity participates. A
    /// pubkey identifies the home peer, not a process generation.
    pub(super) async fn participate_in_accepted_job(
        &self,
        db: &eidetica::Database,
        accepted: &AcceptedAgentJob,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(self.executor_authorized, "client cannot claim agent jobs");
        let target = self
            .agent_index
            .find_by_name(&accepted.definition.target)
            .ok_or_else(|| anyhow::anyhow!("claim target Agent is not hosted"))?;
        anyhow::ensure!(
            target.pubkey.to_string() == accepted.definition.executor_pubkey
                && self
                    .peer_is_home_for(&db.root_id().to_string(), &target.display_name)
                    .await,
            "claimant does not hold target Agent/home identity"
        );
        // Recheck the full inherited authority before taking an ownership turn.
        anyhow::ensure!(
            self.validate_accepted_job(db).await?.as_ref() == Some(accepted),
            "job admission authority changed"
        );
        // Participation is idempotent and non-exclusive: it neither expires
        // nor needs renewal, and grants nothing beyond the checks above.
        // Competing executions are arbitrated per branch by entry order.
        if let Err(error) = Box::pin(crate::session::execution::activate_fresh(db)).await {
            tracing::warn!(%error, session_db_id = %db.root_id(), "Job session is not on the execution-participation protocol; holding");
            return Ok(false);
        }
        Box::pin(crate::session::execution::participate(
            db,
            &crate::session::execution::job_executor(
                &target.db_id.to_string(),
                &target.pubkey.to_string(),
            ),
        ))
        .await?;
        // This write is an execution gate: persisted participation alone
        // must never launch model/tool work without a discoverable queue row.
        self.record_participating_job(db, accepted).await?;
        Ok(true)
    }

    pub(super) async fn record_participating_job(
        &self,
        session: &eidetica::Database,
        accepted: &AcceptedAgentJob,
    ) -> anyhow::Result<(eidetica::Database, String, String)> {
        let target = self
            .agent_index
            .find_by_name(&accepted.definition.target)
            .ok_or_else(|| anyhow::anyhow!("job target no longer hosted"))?;
        let (db, peer) = self
            .registry
            .ensure_executor_db(&target.db_id, &target.pubkey)
            .await?;
        let live = self.live_attempts.lock().await.clone();
        crate::executor_db::reconcile_job(
            &db,
            session,
            accepted,
            &target.db_id.to_string(),
            &peer.to_string(),
            &live,
        )
        .await?;
        Ok((db, target.db_id.to_string(), peer.to_string()))
    }
}

impl Server {
    /// Observation and input publication never register/adopt this session.
    pub async fn job_inputs(
        &self,
        session_db_id: &str,
    ) -> anyhow::Result<Vec<crate::session::steering::JobInput>> {
        let (id, db) = self.registry.open_job_session(session_db_id).await?;
        Session::new(id, db).await.job_inputs().await
    }

    pub async fn submit_job_input(
        &self,
        session_db_id: &str,
        request: crate::session::steering::JobInputRequest,
    ) -> anyhow::Result<crate::session::steering::JobInput> {
        let (id, db) = self.registry.open_job_session(session_db_id).await?;
        Session::new(id, db).await.submit_job_input(request).await
    }
}
