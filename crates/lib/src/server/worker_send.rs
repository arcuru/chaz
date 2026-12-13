//! Continuations require a live issuance. Display links alone never restore one.
use super::{ScopedTools, Server, SessionEntry, TurnRequestId};
use crate::{
    grants::Grants,
    session::{
        self,
        worker_links::{self, WorkerCallSite, WorkerSpawn},
    },
    tool::ToolContext,
};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Mutex;

type Output = Option<Arc<jsonschema::Validator>>;

#[derive(Clone)]
pub(super) struct WorkerPrompt {
    pub system: String,
    ceilings: Arc<HashMap<String, Grants>>,
    parent_id: String,
    owner: Option<(String, String)>,
    current: Arc<Mutex<Request>>,
}

struct Request {
    id: TurnRequestId,
    link: Option<WorkerSpawn>,
    output: Output,
}

impl WorkerPrompt {
    pub(super) fn attenuate(&self, grants: &mut HashMap<String, Grants>) {
        for (name, ceiling) in self.ceilings.iter() {
            grants.insert(name.clone(), ceiling.attenuate(grants.get(name)));
        }
    }

    pub(super) async fn output_for(&self, id: &TurnRequestId) -> Output {
        let current = self.current.lock().await;
        if current.id == *id {
            current.output.clone()
        } else {
            None
        }
    }
}

fn owner(ctx: &ToolContext) -> Option<(String, String)> {
    ctx.agent_identity
        .as_ref()
        .map(|a| (a.db_id.to_string(), a.pubkey.to_string()))
}

impl Server {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn worker_scope(
        &self,
        ctx: &ToolContext,
        tools: ScopedTools,
        system: String,
        output: Output,
        parent: &eidetica::Database,
        spawn_id: &str,
        child: &str,
        id: &TurnRequestId,
        call: Option<&WorkerCallSite>,
    ) -> (WorkerPrompt, ScopedTools) {
        let ceilings: HashMap<_, _> = tools
            .permitted_names()
            .into_iter()
            .filter_map(|name| {
                let tool = tools.get(&name)?;
                let policy = self.policies.resolve(tool.as_ref());
                let grants = ctx.resolve_call_grants(&policy.grants, &name);
                Some((name, grants))
            })
            .collect();
        let names: Vec<_> = ceilings.keys().cloned().collect();
        let link = call.map(|call| WorkerSpawn {
            version: 1,
            spawn_id: spawn_id.into(),
            call: call.clone(),
            child_session_id: child.into(),
            directive_id: id.clone(),
        });
        (
            WorkerPrompt {
                system,
                ceilings: Arc::new(ceilings),
                parent_id: parent.root_id().to_string(),
                owner: owner(ctx),
                current: Arc::new(Mutex::new(Request {
                    id: id.clone(),
                    link,
                    output,
                })),
            },
            tools.narrow(Some(&names)),
        )
    }

    pub(crate) async fn send_worker(
        &self,
        ctx: &ToolContext,
        id: &str,
        directive: SessionEntry,
        output: Output,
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
        let mut current = worker.current.lock().await;
        let previous = current
            .link
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Unlinked Worker"))?;
        anyhow::ensure!(
            worker.parent_id == parent.root_id().to_string()
                && worker.owner == owner(ctx)
                && previous.call.agent == ctx.agent_name,
            "Wrong Worker owner"
        );
        let parent = session::current_session_writer(&parent, key.as_ref()).await?;
        session::jobs::require_observer_write(&parent).await?;
        session::require_session_participant(&parent, &ctx.agent_name, ctx.agent_identity.as_ref())
            .await?;
        let original = worker_links::worker_spawns(&parent)
            .await?
            .into_iter()
            .find(|s| s.spawn_id == previous.spawn_id)
            .ok_or_else(|| anyhow::anyhow!("Wrong parent"))?;
        worker_links::joinable_worker_spawn(&parent, id, &original.call).await?;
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
        worker_links::verify_worker_spawn(&parent, &child, previous).await?;
        anyhow::ensure!(
            worker_links::latest_worker_outcome(&child, &previous.directive_id)
                .await?
                .is_some(),
            "Worker not finished"
        );
        let txn = child.new_transaction().await?;
        let directive_id = TurnRequestId::parse(
            txn.get_store::<eidetica::store::Table<SessionEntry>>("entries")
                .await?
                .insert(directive)
                .await?,
        );
        let send = WorkerSpawn {
            directive_id: directive_id.clone(),
            call: call.clone(),
            ..previous.clone()
        };
        worker_links::publish_send(&parent, previous, &send).await?;
        // A partial submission must not replay. Keep the lock until the subscription
        // can read the exact output contract for the newly committed Directive.
        *current = Request {
            id: directive_id,
            link: Some(send.clone()),
            output,
        };
        txn.commit().await?;
        Ok(send)
    }
}
