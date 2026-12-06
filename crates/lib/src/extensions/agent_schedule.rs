//! Agent-owned schedule extension — the routine handler for
//! [`crate::routine::AgentSchedulePayload`].
//!
//! The routine engine fires agent-owned schedules and dispatches them to
//! this extension's routine handler. Unlike the legacy session-routine path, which
//! writes a Directive entry and lets `process_session` handle the turn,
//! agent schedules use a **standalone execution path**: load the agent,
//! build context, run the ReAct loop directly via
//! [`crate::runtime::execute`], write results, and attribute cost to
//! the agent's `schedule_fires` store.
//!
//! The handler acknowledges dispatch after spawning a `tokio` task, so the
//! engine's fire loop isn't blocked on LLM latency. Recurrence is therefore
//! anchored after successful handler completion (dispatch), not agent-turn
//! completion.
//!
//! An Agent that selected an owned scheduling Executor uses the handoff
//! instead: the handler awaits the bounded prepare/publish of the popped slot
//! and acknowledges only that committed publication. Delivery to the target
//! Session runs afterwards in the server's processing loop.

use crate::extension::handler::{HandlerFuture, RoutineHandler};
use crate::extension::instance::{ExtensionInstance, InstantiateFuture, ScopeCtx};
use crate::extension::manifest::ExtensionManifest;
use crate::extension::{Extension, ExtensionRef, HookKind};
use std::sync::Arc;

pub struct AgentScheduleExtension {
    server_slot: crate::instance::ServerSlot,
}

impl AgentScheduleExtension {
    pub fn new(server_slot: crate::instance::ServerSlot) -> Self {
        Self { server_slot }
    }
}

impl Extension for AgentScheduleExtension {
    fn name(&self) -> &'static str {
        "agent_schedule"
    }

    fn supported_hooks(&self) -> &[HookKind] {
        &[]
    }

    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest {
            name: self.name().to_string(),
            extension_ref: ExtensionRef::builtin(self.name()),
            supported_hooks: Vec::new(),
            required_capabilities: Vec::new(),
            requested_capabilities: Vec::new(),
            provides_capabilities: Vec::new(),
        }
    }

    fn instantiate<'a>(&'a self, _scope_ctx: ScopeCtx<'a>) -> InstantiateFuture<'a> {
        let manifest = self.manifest();
        let server_slot = self.server_slot.clone();
        Box::pin(async move {
            Ok(Arc::new(AgentScheduleInstance {
                manifest,
                server_slot,
            }) as Arc<dyn ExtensionInstance>)
        })
    }
}

struct AgentScheduleInstance {
    manifest: ExtensionManifest,
    server_slot: crate::instance::ServerSlot,
}

impl ExtensionInstance for AgentScheduleInstance {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn routine_handler(&self) -> Option<Arc<dyn RoutineHandler>> {
        Some(Arc::new(AgentScheduleRoutineHandler {
            server_slot: self.server_slot.clone(),
        }))
    }
}

struct AgentScheduleRoutineHandler {
    server_slot: crate::instance::ServerSlot,
}

impl RoutineHandler for AgentScheduleRoutineHandler {
    fn on_fire<'a>(&'a self, payload: serde_json::Value) -> HandlerFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let payload: crate::routine::AgentSchedulePayload = serde_json::from_value(payload)
                .map_err(|e| anyhow::anyhow!("invalid agent_schedule payload: {e}"))?;

            let server = self
                .server_slot
                .get()
                .ok_or_else(|| anyhow::anyhow!("agent_schedule fired before server initialized"))?;

            if server.schedule_uses_handoff(&payload).await {
                return server.hand_off_agent_schedule(payload).await;
            }

            // Spawn the actual agent turn — don't block the engine's fire loop.
            let task_server = server.clone();
            server.track_task(tokio::spawn(async move {
                if let Err(e) = task_server.fire_agent_schedule(payload).await {
                    tracing::error!(error = %e, "agent_schedule fire failed");
                }
            }));

            Ok(())
        })
    }
}
