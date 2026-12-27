use super::{
    AgentDbConfig, Ceiling, Inspector, Model, Read, ReadFailure, Revision, model_sources,
    open_local, paired, record_error, revision, root,
};
use crate::{
    db_kind::{KIND_SESSION, read_marker_at},
    server::Server,
    session::{
        SessionMeta, SessionRegistry,
        jobs::{PinnedTargetKind, read_accepted_job_in_txn, require_observer_write},
        roots::{self, RootKind},
        try_read_meta_at,
        workers::is_worker_source,
    },
};
use eidetica::{Database, Snapshot, entry::ID};

#[derive(Debug)]
pub struct SessionReport {
    pub session_id: ID,
    /// Absent for a request with no roster attachment. No name-only pins.
    pub settings: Option<SessionSettings>,
    pub assignment: Option<Assignment>,
}

#[derive(Debug)]
pub struct SessionSettings {
    pub model: Model,
    pub differs_from_default: Option<bool>,
    /// Direct session membership of the tracked local Agent key, not the operator.
    pub local_writer: Read<bool>,
    pub ceiling: Ceiling,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    Direct,
    Role,
}

#[derive(Debug)]
pub struct Assignment {
    pub target: Target,
    pub pin: Option<Read<Revision>>,
    /// Agreement of two stored records only. None means no acceptance record,
    /// not necessarily pending. Neither implies execution or resource use.
    pub acceptance: Option<RecordedCeiling>,
}

#[derive(Debug)]
pub struct RecordedCeiling {
    pub tools: usize,
    pub capabilities: Ceiling,
}

impl Inspector<'_> {
    pub(super) async fn session(
        &self,
        raw: &str,
        agent: &ID,
        name: &str,
        cfg: &AgentDbConfig,
    ) -> Read<SessionReport> {
        let session_id = root(raw)?;
        let (db, at) = open_local(self.user, &session_id).await?;
        let (kind, source) = read_marker_at(&db, &at).await?;
        if kind != KIND_SESSION || is_worker_source(Some(&source)) {
            return Err(ReadFailure::Invalid);
        }
        let job = source.starts_with("job-stage:");
        if job {
            // Read access alone is insufficient for local-v1 job observation.
            require_observer_write(&db).await.map_err(|error| {
                if error.downcast_ref::<eidetica::Error>().is_some() {
                    record_error(error)
                } else if matches!(
                    db.auth_identity(),
                    Some(eidetica::auth::SigKey::Delegation { .. })
                ) {
                    ReadFailure::Unavailable
                } else {
                    ReadFailure::Denied
                }
            })?;
        }
        let meta = try_read_meta_at(&db, &at).await.map_err(record_error)?;
        let attached = paired(&meta, name, agent)
            && meta
                .agents
                .iter()
                .filter(|a| a.db_id == agent.to_string())
                .count()
                == 1;
        if !(attached || job && meta.agents.is_empty()) {
            return Err(ReadFailure::Stale);
        }
        let assignment = if job {
            Some(self.assignment(&db, &at, &meta, agent, name).await?)
        } else {
            None
        };
        let settings = if attached {
            let local_writer = async {
                let tracked = self
                    .user
                    .tracked_database(agent)
                    .await?
                    .ok_or(ReadFailure::Unavailable)?;
                let keys = SessionRegistry::direct_writer_keys_at(&db, &at)
                    .await
                    .map_err(record_error)?;
                Ok(keys.contains(&tracked.key_id))
            }
            .await;
            let models = model_sources(self.config, cfg.model.as_deref(), Some((&meta, name)));
            Some(SessionSettings {
                local_writer,
                model: (&models.effective).into(),
                differs_from_default: models.resolutions_differ(),
                ceiling: (&meta.capabilities).into(),
            })
        } else {
            None
        };
        Ok(SessionReport {
            session_id,
            settings,
            assignment,
        })
    }

    async fn assignment(
        &self,
        db: &Database,
        at: &Snapshot,
        meta: &SessionMeta,
        agent: &ID,
        name: &str,
    ) -> Read<Assignment> {
        let group_id = roots::referenced(self.user, RootKind::Group)
            .await
            .map_err(|_| ReadFailure::Unavailable)?
            .ok_or(ReadFailure::Unavailable)?;
        let (group, _) = open_local(self.user, &group_id).await?;
        let txn = db.new_transaction_at(at).await?;
        let request = Server::published_request(&group, db, &txn)
            .await
            .map_err(record_error)?;
        let accepted = read_accepted_job_in_txn(&txn).await.map_err(record_error)?;
        let id = agent.to_string();
        // A pre-attachment request must itself identify the exact Agent. Never
        // resolve an old alias against today's index or route a Role again.
        if meta.agents.len() > 1
            || meta
                .host_agent_db_id
                .as_ref()
                .is_some_and(|host| host != &id)
            || match &request.pin {
                Some(pin) => pin.agent_id != id || request.target != name,
                None => request.target != id && (meta.agents.is_empty() || request.target != name),
            }
        {
            return Err(ReadFailure::Stale);
        }
        let acceptance = if let Some(job) = accepted {
            let definition = job.definition;
            let [only] = meta.agents.as_slice() else {
                return Err(ReadFailure::Stale);
            };
            if job.pin != request.pin
                || job.parent_id != request.parent_id
                || job.directive_id.is_empty()
                || definition.target != name
                || definition.task != request.task
                || only.home_pubkey.as_ref() != Some(&definition.executor_pubkey)
                || !(1..=128).contains(&definition.call_depth)
                || definition.call_depth > definition.max_call_depth
                || !definition
                    .tool_ceilings
                    .keys()
                    .eq(&definition.allowed_tools)
            {
                return Err(ReadFailure::Invalid);
            }
            Some(RecordedCeiling {
                tools: definition.allowed_tools.len(),
                capabilities: (&definition.capability_ceiling).into(),
            })
        } else {
            None
        };
        let mut target = Target::Direct;
        let pin = if let Some(pin) = request.pin {
            if pin.target_kind == PinnedTargetKind::Role {
                target = Target::Role;
            }
            Some(revision(self.user, &pin.role).await)
        } else {
            None
        };
        Ok(Assignment {
            target,
            pin,
            acceptance,
        })
    }
}
