use crate::backends::BackendManager;
use crate::security::SecurityContext;
use crate::session::worker_links::{self, WorkerTerminal};
use crate::session::{EntryType, Session, SessionEntry};
use crate::tool::{
    ApprovalRequirement, RiskLevel, Tool, ToolContext, ToolDescriptor, ToolError, ToolPolicy,
};
use futures::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tracing::info;

/// Spawn a Worker — a configured child session declared per-Agent.
///
/// Resolves `name` against the calling Agent's Worker registry (no
/// global lookup, no cross-Agent fallback). The Worker has no identity
/// of its own: entries written to the child session are signed by the
/// parent Agent's key, inherited via the parent→child DelegatedTreeRef
/// that [`Server::register_child_session`] wires in. The child session
/// DB persists per eidetica's retention settings, giving an inspectable
/// audit trail without the ephemeral-key dance the previous
/// `spawn_task` performed.
///
/// For delegating to a long-lived peer Agent with its own keys and
/// persistent state, use `spawn_agent`.
pub struct SpawnWorker {
    pub server: crate::instance::ServerSlot,
    pub backend: BackendManager,
    pub security: SecurityContext,
}

impl Tool for SpawnWorker {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "spawn_worker".to_string(),
            description: "Invoke a Worker template declared under the calling Agent. Use async to get a session handle for worker_wait and worker_send. Workers are child sessions — no identity, no keys; entries are signed by the parent Agent. The child session DB persists for audit and inspection. Use this for delegated work that doesn't need persistent identity. For delegating to a named peer Agent (e.g. Chaz) with its own keys, use spawn_agent.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the Worker template (must be declared under the calling Agent's workers list)."
                    },
                    "task": {
                        "type": "string",
                        "description": "What the Worker should accomplish."
                    },
                    "context": {
                        "type": "string",
                        "description": "Optional background info appended to the task as additional context."
                    },
                    "preset": {
                        "type": "string",
                        "description": "Optional preset name on the Worker template that overrides model/max_spawn_depth/tools/role_suffix."
                    },
                    "tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of tool names the Worker is allowed to use. Narrows the resolved tool scope; must be a subset of what the Worker template + parent Agent allow."
                    },
                    "model": {
                        "type": "string",
                        "description": "Override the model for this invocation."
                    },
                    "max_spawn_depth": {
                        "type": "integer",
                        "description": "Override the Worker's maximum nested spawn depth. It does not limit tool calls: the Worker keeps calling tools until the model replies without one."
                    },
                    "output_schema": {
                        "type": "object",
                        "description": "Optional self-contained JSON Schema for the final answer. Returns compact JSON or fails after one correction. No external references."
                    },
                    "async": {
                        "type": "boolean",
                        "description": "If true, return the child session DB handle immediately; use worker_wait in this same invocation if available. If omitted or false, wait inline."
                    }
                },
                "required": ["name", "task"]
            }),
        }
    }

    fn default_policy(&self) -> ToolPolicy {
        ToolPolicy {
            risk: RiskLevel::Medium,
            approval: ApprovalRequirement::UnlessAutoApproved,
            timeout: Some(300),
            ..ToolPolicy::default()
        }
    }

    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let server = self
                .server
                .get()
                .ok_or_else(|| "SpawnWorker: server not initialized".to_string())?;

            if ctx.call_depth >= ctx.max_call_depth {
                return Err(format!(
                    "Maximum spawn depth ({}) reached. Cannot spawn further workers.",
                    ctx.max_call_depth
                )
                .into());
            }

            let name = arguments
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing 'name' argument (Worker template name)".to_string())?;
            let task = arguments
                .get("task")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing 'task' argument".to_string())?;
            let context_str = arguments.get("context").and_then(|v| v.as_str());
            let preset = arguments.get("preset").and_then(|v| v.as_str());
            let tools_override: Option<Vec<String>> = arguments
                .get("tools")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                });
            let model_override = arguments.get("model").and_then(|v| v.as_str());
            let max_spawn_depth_override = arguments
                .get("max_spawn_depth")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let is_async = arguments
                .get("async")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            // Resolve the Worker template against the *calling Agent's* registry.
            // There is no global Worker lookup — Workers are per-Agent.
            let caller_agent = server
                .agents()
                .get(&ctx.agent_name)
                .ok_or_else(|| format!("Caller agent '{}' not found", ctx.agent_name))?;
            let worker = caller_agent.find_worker(name).ok_or_else(|| {
                let mut available: Vec<&str> =
                    caller_agent.workers.keys().map(String::as_str).collect();
                available.sort_unstable();
                format!(
                    "Unknown worker '{}'. Caller agent '{}' has: [{}]",
                    name,
                    ctx.agent_name,
                    available.join(", ")
                )
            })?;

            // Resolve overrides: Worker template defaults → preset → inline.
            // Optional template fields fall back to the parent Agent's defaults.
            let mut resolved_model = worker
                .default_model
                .clone()
                .or_else(|| caller_agent.default_model.clone());
            let mut resolved_max_spawn_depth = worker
                .max_spawn_depth
                .unwrap_or(caller_agent.max_spawn_depth);
            let mut resolved_tools = worker
                .allowed_tools
                .clone()
                .or_else(|| caller_agent.allowed_tools.clone());
            let mut role_suffix: Option<String> = None;

            if let Some(preset_name) = preset
                && let Some(p) = worker.presets.get(preset_name)
            {
                if let Some(ref m) = p.model {
                    resolved_model = Some(m.clone());
                }
                if let Some(mi) = p.max_spawn_depth {
                    resolved_max_spawn_depth = mi;
                }
                if let Some(ref t) = p.tools {
                    resolved_tools = Some(intersect_tools(&resolved_tools, t));
                }
                role_suffix = p.role_suffix.clone();
            }

            if let Some(m) = model_override {
                resolved_model = Some(m.to_string());
            }
            if let Some(mi) = max_spawn_depth_override {
                resolved_max_spawn_depth = mi;
            }
            if let Some(ref t) = tools_override {
                resolved_tools = Some(intersect_tools(&resolved_tools, t));
            }

            // Build the scoped tool set for the child by narrowing the
            // parent's scope to the resolved Worker tools.
            let child_tools = match resolved_tools.as_deref() {
                Some(list) => ctx.tools.narrow(Some(list)),
                None => ctx.tools.clone(),
            };

            // The resolved model and preset role_suffix propagate into the
            // child's `SessionRuntime` below: `spawn_agent_task` applies
            // them per turn, so the child's LLM request carries the
            // resolved model and the suffix rides on the worker prompt.
            let parent_db = ctx.session.lock().await.database().clone();
            let parent_session_db_id = parent_db.root_id().to_string();
            if ctx.turn_attempt.is_some() && ctx.tool_call_site.is_none() {
                return Err("Recorded Worker spawn requires its native tool call site".into());
            }
            let linked = ctx.tool_call_site.is_some();
            let mut directive = task.to_string();
            if let Some(ctx_str) = context_str {
                directive = format!("{directive}\n\nContext: {ctx_str}");
            }

            let output = prepare_output(&arguments, &mut directive)?;

            info!(
                worker = %name,
                caller = %ctx.agent_name,
                depth = ctx.call_depth,
                parent_session = %parent_session_db_id,
                "Spawning Worker via server"
            );

            // Register the narrowed session before yielding executor capacity.
            let (conversation_id, session_db, mut completion_rx, directive_id) = server
                .register_worker_request(
                    &parent_db,
                    SessionEntry {
                        sender: ctx.agent_name.clone(),
                        content: directive,
                        timestamp: chrono::Utc::now(),
                        entry_type: EntryType::Directive,
                        metadata: None,
                        routing: None,
                    },
                    ctx.tool_call_site.clone(),
                    &ctx.agent_name,
                    self.backend.clone(),
                    self.security.approval_callback.clone(),
                    ctx.call_depth + 1,
                    resolved_max_spawn_depth as usize,
                    child_tools,
                    worker.system_prompt.clone(),
                    output,
                    ctx,
                    resolved_model,
                    role_suffix,
                )
                .await
                .map_err(|e| format!("Failed to submit worker '{name}': {e}"))?;

            let child_session_db_id = conversation_id.0.clone();

            if is_async {
                return Ok(format!(
                    "Worker '{name}' spawned asynchronously in session {child_session_db_id}"
                ));
            }

            ctx.yield_for_observation();
            let completion = completion_rx.recv().await;
            completion.ok_or_else(|| "Worker dropped without completing".to_string())?;
            if linked {
                return exact_reply(&session_db, &directive_id).await;
            }
            let session = Session::new(conversation_id, session_db).await;
            match session.latest_entry() {
                Some(e) if e.entry_type == EntryType::Message => Ok(e.content.clone()),
                Some(e) if e.entry_type == EntryType::Error => Err(e.content.clone().into()),
                _ => Err("No response from worker".into()),
            }
        })
    }
}

fn prepare_output(
    arguments: &Value,
    directive: &mut String,
) -> Result<Option<std::sync::Arc<jsonschema::Validator>>, String> {
    arguments.get("output_schema").map(|schema| {
                if !schema.is_object() {
                    return Err("output_schema must be a JSON Schema object".to_string());
                }
                let text = schema.to_string();
                if text.len() > 16_384 {
                    return Err("output_schema exceeds 16 KiB".to_string());
                }
                // No HTTP or file resolvers. Use the linear-time regex engine for
                // model-supplied patterns, with a bounded compiled size.
                let validator = jsonschema::options()
                    .with_pattern_options(jsonschema::PatternOptions::regex().size_limit(1 << 20))
                    .build(schema)
                    .map_err(|e| format!("Invalid output_schema: {e}"))?;
                directive.push_str("\n\nReturn only one JSON value matching this schema, without Markdown or commentary: ");
                directive.push_str(&text);
                Ok(std::sync::Arc::new(validator))
            }).transpose()
}

async fn exact_reply(
    session_db: &eidetica::Database,
    directive_id: &crate::session::TurnRequestId,
) -> Result<String, ToolError> {
    let child_session_db_id = session_db.root_id();
    let Some((outcome, final_entry)) =
        crate::session::worker_links::latest_worker_outcome(session_db, directive_id)
            .await
            .map_err(|e| format!("Worker result unavailable in {child_session_db_id}: {e}"))?
    else {
        return Err(format!(
            "Worker result unavailable in {child_session_db_id}: no committed outcome"
        )
        .into());
    };
    match (outcome.terminal, final_entry) {
        (crate::session::worker_links::WorkerTerminal::Reply, Some(entry)) => Ok(entry.content),
        (_, Some(entry)) => Err(entry.content.into()),
        _ => Err("Worker completed without a reply".into()),
    }
}

pub struct WorkerSend {
    pub server: crate::instance::ServerSlot,
}

impl Tool for WorkerSend {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "worker_send".into(),
            description: "Continue a finished Worker from this Agent and parent session on the same executor. Keeps context, model and tool ceilings. Waits inline unless async; worker_wait observes the newest request in this invocation.".into(),
            parameters: json!({"type":"object","properties":{
                "session_db_id":{"type":"string","minLength":1},
                "message":{"type":"string","minLength":1},
                "async":{"type":"boolean"},
                "output_schema":{"type":"object","description":"Self-contained JSON Schema for this answer only."}
            },"required":["session_db_id","message"],"additionalProperties":false}),
        }
    }
    fn default_policy(&self) -> ToolPolicy {
        ToolPolicy {
            risk: RiskLevel::Medium,
            approval: ApprovalRequirement::UnlessAutoApproved,
            timeout: Some(300),
            ..ToolPolicy::default()
        }
    }
    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                session_db_id: String,
                message: String,
                #[serde(default)]
                r#async: bool,
                #[serde(rename = "output_schema")]
                _schema: Option<Value>,
            }
            let args: Args = serde_json::from_value(arguments.clone())
                .map_err(|_| "Invalid worker_send arguments")?;
            let id = args.session_db_id;
            let mut content = args.message;
            if id.is_empty() || content.trim().is_empty() {
                return Err("Expected session_db_id and message".into());
            }
            let output = prepare_output(&arguments, &mut content)?;
            let server = self.server.get().ok_or("Server not initialized")?;
            let send = server
                .send_worker(
                    ctx,
                    &id,
                    SessionEntry {
                        sender: ctx.agent_name.clone(),
                        content,
                        timestamp: chrono::Utc::now(),
                        entry_type: EntryType::Directive,
                        metadata: None,
                        routing: None,
                    },
                    output,
                )
                .await
                .map_err(|error| {
                    tracing::debug!(%error, "Worker follow-up unavailable");
                    "Worker unavailable: check ownership, executor and prior completion"
                })?;
            if args.r#async {
                return Ok(format!(
                    "Worker follow-up submitted asynchronously in session {id}"
                ));
            }
            let results = observe_workers(
                &server,
                ctx,
                &[&id],
                false,
                Duration::from_secs(295),
                Some(&send),
            )
            .await
            .map_err(|_| "Worker result unavailable")?;
            let reply = results[0]["result"]
                .as_str()
                .ok_or("Worker result unavailable")?;
            if results[0]["state"] == "completed" {
                Ok(reply.to_owned())
            } else {
                Err(reply.to_owned().into())
            }
        })
    }
}

pub struct WorkerWait {
    pub server: crate::instance::ServerSlot,
}

impl Tool for WorkerWait {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "worker_wait".into(),
            description: "Observe Workers spawned by this invocation. Pass one session_db_id or join session_db_ids in input order. Pending Workers are not cancelled. Not for spawn_agent jobs.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session_db_id": {"type": "string", "minLength": 1, "description": "Exact child session DB handle from spawn_worker."},
                    "session_db_ids": {"type":"array", "items":{"type":"string","minLength":1}, "minItems":1, "maxItems":32, "uniqueItems":true},
                    "mode": {"type":"string", "enum":["all","any"], "description":"For session_db_ids only. Wait for all outcomes (default) or any one, including failures."},
                    "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 240, "description": "Observation deadline (default 30 seconds)."}
                },
                "oneOf": [{"required":["session_db_id"]}, {"required":["session_db_ids"]}],
                "not": {"required":["session_db_id", "mode"]},
                "additionalProperties": false
            }),
        }
    }

    fn default_policy(&self) -> ToolPolicy {
        ToolPolicy {
            timeout: Some(300),
            ..ToolPolicy::default()
        }
    }

    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let args = arguments
                .as_object()
                .ok_or("Expected Worker wait arguments")?;
            let single = args.get("session_db_id");
            let multi = args.get("session_db_ids");
            let mode = args.get("mode");
            if args.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "session_db_id" | "session_db_ids" | "mode" | "timeout_seconds"
                )
            }) {
                return Err("Unknown Worker wait argument".into());
            }
            let ids = match (single, multi) {
                (Some(id), None) if mode.is_none() => vec![
                    id.as_str()
                        .filter(|id| !id.is_empty())
                        .ok_or("Missing 'session_db_id' Worker handle")?,
                ],
                (None, Some(ids)) => {
                    let ids = ids
                        .as_array()
                        .filter(|ids| (1..=32).contains(&ids.len()))
                        .ok_or("session_db_ids must contain 1..32 Worker handles")?;
                    let mut unique = std::collections::HashSet::new();
                    ids.iter()
                        .map(|id| {
                            id.as_str()
                                .filter(|id| !id.is_empty() && unique.insert(*id))
                                .ok_or("session_db_ids must contain unique, non-empty strings")
                        })
                        .collect::<Result<Vec<_>, _>>()?
                }
                _ => {
                    return Err(
                        "Specify session_db_id alone or session_db_ids with an optional mode"
                            .into(),
                    );
                }
            };
            let any = match mode.map(Value::as_str) {
                None | Some(Some("all")) => false,
                Some(Some("any")) => true,
                _ => return Err("mode must be 'all' or 'any'".into()),
            };
            let seconds = arguments
                .get("timeout_seconds")
                .map(Value::as_u64)
                .unwrap_or(Some(30))
                .filter(|secs| (1..=240).contains(secs))
                .ok_or("timeout_seconds must be 1..240")?;
            let server = self.server.get().ok_or("Server not initialized")?;
            let mut results =
                observe_workers(&server, ctx, &ids, any, Duration::from_secs(seconds), None)
                    .await
                    .map_err(|error| {
                        tracing::debug!(%error, "Exact Worker observation unavailable");
                        "Worker result unavailable for this invocation"
                    })?;
            if multi.is_some() {
                for (result, id) in results.iter_mut().zip(ids) {
                    result["session_db_id"] = json!(id);
                }
                Ok(json!({"results": results}).to_string())
            } else {
                Ok(results.remove(0).to_string())
            }
        })
    }
}

async fn observe_workers(
    server: &crate::server::Server,
    ctx: &ToolContext,
    ids: &[&str],
    any: bool,
    bound: Duration,
    exact: Option<&worker_links::WorkerSpawn>,
) -> anyhow::Result<Vec<Value>> {
    let caller = ctx
        .tool_call_site
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no recorded Worker invocation"))?;
    let (parent, signing_key) = {
        let session = ctx.session.lock().await;
        (session.database().clone(), session.signing_key())
    };
    let authorized_spawn = async |id: &str| {
        let parent = crate::session::current_session_writer(&parent, signing_key.as_ref()).await?;
        crate::session::jobs::require_observer_write(&parent).await?;
        crate::session::require_session_participant(
            &parent,
            &ctx.agent_name,
            ctx.agent_identity.as_ref(),
        )
        .await?;
        let spawn = match exact {
            Some(turn) => turn.clone(),
            None => worker_links::joinable_worker_turn(&parent, id, caller).await?,
        };
        Ok::<_, anyhow::Error>((parent, spawn))
    };
    let mut workers = Vec::with_capacity(ids.len());
    // Validate the whole request before yielding or observing any outcome.
    for &id in ids {
        let (parent, spawn) = authorized_spawn(id).await?;
        let (_, child) = server.registry().open_worker_session(id).await?;
        worker_links::verify_worker_spawn(&parent, &child, &spawn).await?;
        workers.push((spawn, child));
    }

    ctx.yield_for_observation();
    let mut observed = vec![None; ids.len()];
    let mut waits: FuturesUnordered<_> = workers
        .iter()
        .enumerate()
        .map(|(index, (spawn, child))| async move {
            Ok::<_, anyhow::Error>((
                index,
                wait_for_worker_outcome(child, &spawn.directive_id).await?,
            ))
        })
        .collect();
    let deadline = tokio::time::Instant::now() + bound;
    while let Ok(Some(result)) = tokio::time::timeout_at(deadline, waits.next()).await {
        let (index, outcome) = result?;
        observed[index] = Some(outcome);
        if any {
            break;
        }
    }
    // Dropping waits only unsubscribes the observers, not the Workers.
    drop(waits);
    let any_completed = any && observed.iter().any(Option::is_some);

    let mut results = Vec::with_capacity(ids.len());
    for ((spawn, child), outcome) in workers.into_iter().zip(observed) {
        // The wait didn't acquire a lease on membership or on any link.
        let (parent, current_spawn) = authorized_spawn(&spawn.child_session_id).await?;
        anyhow::ensure!(current_spawn == spawn, "Worker link changed while waiting");
        crate::session::jobs::require_observer_write(&child).await?;
        worker_links::verify_worker_spawn(&parent, &child, &current_spawn).await?;
        // An `any` winner can leave other already-finished children unpolled.
        if outcome.is_some() || any_completed {
            let current = worker_links::latest_worker_outcome(&child, &spawn.directive_id).await?;
            if let Some(outcome) = outcome {
                anyhow::ensure!(
                    current
                        .as_ref()
                        .is_some_and(|(current, _)| current == &outcome),
                    "Worker outcome changed while waiting"
                );
            }
            if let Some((outcome, entry)) = current {
                let state = match outcome.terminal {
                    WorkerTerminal::Reply => "completed",
                    WorkerTerminal::Failed => "failed",
                    WorkerTerminal::Cancelled => "cancelled",
                    WorkerTerminal::NoReply => "no_reply",
                };
                results.push(match entry {
                    Some(entry) => json!({"state": state, "result": entry.content}),
                    None => json!({"state": state}),
                });
                continue;
            }
        }
        results.push(json!({"state": "pending"}));
    }
    Ok(results)
}

async fn wait_for_worker_outcome(
    child: &eidetica::Database,
    directive_id: &crate::session::TurnRequestId,
) -> anyhow::Result<worker_links::WorkerOutcome> {
    let notify = std::sync::Arc::new(tokio::sync::Notify::new());
    let wake = notify.clone();
    let _subscription = child
        .on_write(move |_, _| {
            let wake = wake.clone();
            async move {
                wake.notify_one();
                Ok(())
            }
        })
        .await?;
    loop {
        if let Some((outcome, _)) = worker_links::latest_worker_outcome(child, directive_id).await?
        {
            return Ok(outcome);
        }
        notify.notified().await;
    }
}

/// Intersect a tool override list with an existing allowlist.
/// If base is None (all tools), the override becomes the allowlist.
/// If both are set, only tools in both lists are kept.
fn intersect_tools(base: &Option<Vec<String>>, override_tools: &[String]) -> Vec<String> {
    match base {
        None => override_tools.to_vec(),
        Some(base_tools) => override_tools
            .iter()
            .filter(|t| base_tools.contains(t))
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{empty_secrets, fresh_session, permissive_security, tool_context};
    use crate::tool::ToolRegistry;
    use std::sync::Arc;

    async fn worker_tool() -> SpawnWorker {
        let secrets = empty_secrets().await;
        SpawnWorker {
            server: crate::instance::ServerSlot::default(),
            backend: BackendManager::new(&None, secrets),
            security: permissive_security(),
        }
    }

    #[tokio::test]
    async fn descriptor_advertises_spawn_worker_with_required_args() {
        let tool = worker_tool().await;
        let d = tool.descriptor();
        assert_eq!(d.name, "spawn_worker");
        let required = d.parameters["required"].as_array().expect("required[]");
        assert!(required.iter().any(|v| v == "name"));
        assert!(required.iter().any(|v| v == "task"));
    }

    #[tokio::test]
    async fn default_policy_is_medium_with_extended_timeout() {
        let tool = worker_tool().await;
        let p = tool.default_policy();
        assert!(matches!(p.risk, RiskLevel::Medium));
        assert!(matches!(
            p.approval,
            ApprovalRequirement::UnlessAutoApproved
        ));
        assert_eq!(p.timeout, Some(300), "spawn_worker gets a 5-minute timeout");
    }

    #[tokio::test]
    async fn server_not_initialized_errors_before_any_work() {
        let tool = worker_tool().await;
        let (_instance, session) = fresh_session().await;
        let ctx = tool_context(session, Arc::new(ToolRegistry::new()));
        let err = tool
            .execute(
                serde_json::json!({ "name": "any", "task": "do a thing" }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(
            format!("{err}").contains("server not initialized"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn max_depth_reached_short_circuits_with_clear_error() {
        let tool = worker_tool().await;
        let (_instance, session) = fresh_session().await;
        let mut ctx = tool_context(session, Arc::new(ToolRegistry::new()));
        ctx.call_depth = ctx.max_call_depth;
        let err = tool
            .execute(serde_json::json!({ "name": "any", "task": "x" }), &ctx)
            .await
            .unwrap_err();
        let msg = format!("{err}").to_lowercase();
        assert!(
            msg.contains("server") || msg.contains("depth"),
            "got: {msg}"
        );
    }
}
