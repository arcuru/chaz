//! Continuations require a live issuance. Display links alone never restore one.
use super::{ScopedTools, Server, SessionEntry, TurnRequestId};
use crate::{
    grants::Grants,
    output_contract,
    session::{
        self,
        worker_links::{self, WorkerCallSite, WorkerSpawn},
    },
    tool::ToolContext,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Weak},
};
use tokio::sync::Mutex;

type Ceilings = Arc<HashMap<String, Grants>>;

#[derive(Clone)]
pub(super) struct WorkerPrompt {
    pub system: String,
    parent_id: String,
    owner: Option<(String, String)>,
    current: Arc<Mutex<State>>,
    #[cfg(test)]
    pub(super) fail_after_publish: bool,
}

enum State {
    Live(Box<Request>),
    Uncertain,
    Expired,
}

struct Request {
    id: TurnRequestId,
    link: Option<WorkerSpawn>,
    original: Ceilings,
    effective: Ceilings,
}

/// Only completed requests enter the FIFO. A new submission supersedes the
/// previous ticket, and removing a runtime immediately releases its payload.
#[derive(Default)]
pub(super) struct CompletedWorkers(Mutex<VecDeque<(Weak<Mutex<State>>, TurnRequestId)>>);

const COMPLETED_LIMIT: usize = 128;

impl CompletedWorkers {
    pub(super) async fn retain(&self, worker: &WorkerPrompt, id: &TurnRequestId) {
        let expired = {
            let mut tickets = self.0.lock().await;
            tickets.push_back((Arc::downgrade(&worker.current), id.clone()));
            if tickets.len() <= COMPLETED_LIMIT {
                return;
            }
            tickets.pop_front()
        };
        if let Some((weak, id)) = expired
            && let Some(current) = weak.upgrade()
        {
            let mut state = current.lock().await;
            if matches!(&*state, State::Live(request) if request.id == id) {
                *state = State::Expired;
            }
        }
    }
}

impl WorkerPrompt {
    pub(super) async fn permits(&self, id: &TurnRequestId) -> bool {
        matches!(&*self.current.lock().await, State::Live(request) if request.id == *id)
    }

    pub(super) async fn scope_for(
        &self,
        id: &TurnRequestId,
        grants: &mut HashMap<String, Grants>,
    ) -> Option<Vec<String>> {
        let current = self.current.lock().await;
        let State::Live(request) = &*current else {
            return None;
        };
        if request.id != *id {
            return None;
        }
        for (name, ceiling) in request.effective.iter() {
            grants.insert(name.clone(), ceiling.attenuate(grants.get(name)));
        }
        Some(request.effective.keys().cloned().collect())
    }
}

fn owner(ctx: &ToolContext) -> Option<(String, String)> {
    ctx.agent_identity
        .as_ref()
        .map(|a| (a.db_id.to_string(), a.pubkey.to_string()))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SendFailure {
    #[error("Worker submission uncertain; inspect both transcripts, do not replay")]
    Uncertain,
    #[error("Worker not finished")]
    Busy,
    #[error("Worker continuation expired; inspect the transcript")]
    Expired,
}

impl Server {
    fn worker_grant(&self, ctx: &ToolContext, name: &str) -> Option<Grants> {
        let tool = ctx.tools.get(name)?;
        let policy = self.policies.resolve(tool.as_ref());
        Some(ctx.resolve_call_grants(&policy.grants, name))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn worker_scope(
        &self,
        ctx: &ToolContext,
        tools: &ScopedTools,
        system: String,
        parent: &eidetica::Database,
        spawn_id: &str,
        child: &str,
        id: &TurnRequestId,
        call: Option<&WorkerCallSite>,
    ) -> WorkerPrompt {
        let original: Ceilings = Arc::new(
            tools
                .permitted_names()
                .into_iter()
                .filter_map(|name| self.worker_grant(ctx, &name).map(|g| (name, g)))
                .collect(),
        );
        let link = call.map(|call| WorkerSpawn {
            version: 1,
            spawn_id: spawn_id.into(),
            call: call.clone(),
            child_session_id: child.into(),
            directive_id: id.clone(),
        });
        WorkerPrompt {
            system,
            parent_id: parent.root_id().to_string(),
            owner: owner(ctx),
            #[cfg(test)]
            fail_after_publish: false,
            current: Arc::new(Mutex::new(State::Live(Box::new(Request {
                id: id.clone(),
                link,
                effective: original.clone(),
                original,
            })))),
        }
    }

    pub(crate) async fn send_worker(
        &self,
        ctx: &ToolContext,
        id: &str,
        content: String,
        contract: Option<&output_contract::Contract>,
    ) -> anyhow::Result<WorkerSpawn> {
        let call = ctx
            .tool_call_site
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Missing native call"))?;
        anyhow::ensure!(
            self.executor_authorized && call.agent == ctx.agent_name,
            "Invalid caller"
        );
        let (parent, key) = {
            let s = ctx.session.lock().await;
            (s.database().clone(), s.signing_key())
        };
        let worker = self
            .sessions
            .lock()
            .await
            .get(id)
            .and_then(|r| r.worker_prompt.clone())
            .ok_or_else(|| anyhow::anyhow!("No live Worker"))?;
        anyhow::ensure!(
            worker.parent_id == parent.root_id().to_string() && worker.owner == owner(ctx),
            "Wrong Worker owner"
        );
        let mut current = worker.current.lock().await;
        let parent = session::current_session_writer(&parent, key.as_ref()).await?;
        session::jobs::require_observer_write(&parent).await?;
        session::require_session_participant(&parent, &ctx.agent_name, ctx.agent_identity.as_ref())
            .await?;
        let request = match &*current {
            State::Live(request) => request,
            State::Uncertain => return Err(SendFailure::Uncertain.into()),
            State::Expired => return Err(SendFailure::Expired.into()),
        };
        let previous = request
            .link
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Unlinked Worker"))?;
        anyhow::ensure!(previous.call.agent == ctx.agent_name, "Wrong Worker Agent");
        let original = worker_links::verify_latest_worker_turn(&parent, previous).await?;
        let (_, child) = self.registry.open_worker_session(id).await?;
        let child = session::current_session_writer(&child, key.as_ref()).await?;
        // Service-bound handles may not expose a private key. Never substitute
        // the catalog's child writer if it signs as a different identity.
        let signer = parent
            .auth_identity()
            .and_then(|s| s.hint().pubkey.as_ref());
        anyhow::ensure!(
            signer.is_some()
                && signer == child.auth_identity().and_then(|s| s.hint().pubkey.as_ref()),
            "Worker writer does not match parent signer"
        );
        session::jobs::require_observer_write(&child).await?;
        let txn = child.new_transaction().await?;
        let after =
            worker_links::worker_completion_floor(&parent, &child, &txn, &original, previous)
                .await?
                .ok_or(SendFailure::Busy)?;
        // Sample the clock under admission, after observing the exact prior
        // outcome. History uses timestamps before row IDs, so a tie is unsafe.
        let directive = SessionEntry {
            sender: ctx.agent_name.clone(),
            content,
            timestamp: followup_timestamp(chrono::Utc::now(), after)?,
            entry_type: crate::session::EntryType::Directive,
            metadata: None,
            routing: None,
        };
        let directive_id = TurnRequestId::parse(
            txn.get_store::<eidetica::store::Table<SessionEntry>>("entries")
                .await?
                .insert(directive)
                .await?,
        );
        output_contract::stage(&txn, directive_id.as_str(), contract).await?;
        let send = WorkerSpawn {
            directive_id: directive_id.clone(),
            call: call.clone(),
            ..previous.clone()
        };
        let previous = previous.clone();
        let original = request.original.clone();
        let effective = Arc::new(
            original
                .iter()
                .filter_map(|(name, ceiling)| {
                    self.worker_grant(ctx, name)
                        .map(|now| (name.clone(), ceiling.attenuate(Some(&now))))
                })
                .collect(),
        );
        // Either commit may have taken effect even if cancelled or reporting
        // failure. Poison before publication and keep dispatch behind this lock.
        *current = State::Uncertain;
        if let Err(error) = async {
            worker_links::publish_send(&parent, &previous, &send).await?;
            #[cfg(test)]
            anyhow::ensure!(!worker.fail_after_publish, "injected child commit failure");
            txn.commit().await?;
            Ok::<_, anyhow::Error>(())
        }
        .await
        {
            tracing::warn!(%error, child = id, "Worker submission uncertain");
            return Err(SendFailure::Uncertain.into());
        }
        *current = State::Live(Box::new(Request {
            id: directive_id,
            link: Some(send.clone()),
            original,
            effective,
        }));
        Ok(send)
    }
}

fn followup_timestamp(
    now: chrono::DateTime<chrono::Utc>,
    after: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    if now > after {
        return Ok(now);
    }
    after
        .checked_add_signed(chrono::TimeDelta::nanoseconds(1))
        .ok_or_else(|| anyhow::anyhow!("Worker history timestamp cannot advance"))
}

#[cfg(test)]
#[test]
fn worker_followup_sorts_after_terminal_with_a_stale_or_tied_clock() {
    use chrono::{DateTime, TimeDelta};
    let terminal = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let later = terminal + TimeDelta::seconds(1);
    for now in [terminal - TimeDelta::seconds(1), terminal] {
        let next = followup_timestamp(now, terminal).unwrap();
        // The new row key would sort first if the timestamps tied.
        assert!((next, "a-followup") > (terminal, "z-terminal"));
    }
    assert_eq!(followup_timestamp(later, terminal).unwrap(), later);
}

#[cfg(test)]
#[tokio::test]
async fn worker_retention_expires_only_the_matching_request() {
    let queue = CompletedWorkers::default();
    let id = TurnRequestId::parse("current");
    let grants = Arc::new(HashMap::from([("probe".to_owned(), Grants::default())]));
    let payload = Arc::downgrade(&grants);
    let worker = WorkerPrompt {
        system: String::new(),
        parent_id: String::new(),
        owner: None,
        fail_after_publish: false,
        current: Arc::new(Mutex::new(State::Live(Box::new(Request {
            id: id.clone(),
            link: None,
            original: grants.clone(),
            effective: grants,
        })))),
    };
    let previous = TurnRequestId::parse("previous");
    queue.retain(&worker, &previous).await;
    queue.retain(&worker, &id).await;
    for _ in 1..COMPLETED_LIMIT {
        queue.retain(&worker, &previous).await;
    }
    assert!(worker.scope_for(&id, &mut HashMap::new()).await.is_some());
    queue.retain(&worker, &previous).await;
    assert!(worker.scope_for(&id, &mut HashMap::new()).await.is_none());
    assert!(payload.upgrade().is_none());
}
