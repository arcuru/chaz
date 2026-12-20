use crate::backends::BackendManager;
use crate::output_contract;
use crate::security::SecurityContext;
use crate::session::worker_links::{self, WorkerTerminal};
use crate::session::{EntryType, Session, SessionEntry};
use crate::tool::{
    ApprovalRequirement, RiskLevel, Tool, ToolContext, ToolDescriptor, ToolError, ToolOutput,
    ToolPolicy,
};
use futures::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use std::collections::HashSet;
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
            description: "Invoke a Worker template declared under the calling Agent. Use async for a handle to wait or follow up if worker_wait or worker_send is available. Workers are child sessions — no identity, no keys; entries are signed by the parent Agent. The child session DB persists for audit and inspection. Use this for delegated work that doesn't need persistent identity. For delegating to a named peer Agent (e.g. Chaz) with its own keys, use spawn_agent.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "output_schema": output_contract::parameter(),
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
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            self.execute_with_output(arguments, ctx, None)
                .await
                .map(|r| r.text)
        })
    }

    fn execute_with_output<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
        _compact: Option<&'a dyn crate::session::CompactToolScope>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + 'a>> {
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
            let contract = output_contract::parse(arguments.get("output_schema"))?;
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
            if let Some(contract) = &contract {
                if !linked {
                    return Err("Structured output requires a recorded Worker invocation".into());
                }
                contract.instruct(&mut directive);
            }

            info!(
                worker = %name,
                caller = %ctx.agent_name,
                depth = ctx.call_depth,
                parent_session = %parent_session_db_id,
                "Spawning Worker via server"
            );

            // Register child session with parent→child delegation wired in.
            // No ephemeral keypair: entries on the child are signed by the
            // parent Agent's key via the delegation chain. The resolved
            // `max_spawn_depth` value is the child's spawn-depth ceiling;
            // it does not bound the child's tool-calling loop. The resolved
            // model (template → preset → inline) overrides the agent default
            // in the child's LLM request; the preset `role_suffix` is appended
            // to the worker system prompt by `spawn_agent_task`.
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
                    contract.as_ref(),
                    &ctx.agent_name,
                    self.backend.clone(),
                    self.security.approval_callback.clone(),
                    ctx.call_depth + 1,
                    resolved_max_spawn_depth as usize,
                    child_tools,
                    worker.system_prompt.clone(),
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
                )
                .into());
            }

            // Submission is complete. Only observation remains, so let the
            // child use the shared executor slot until the runtime reacquires.
            ctx.yield_for_observation();
            let completion = completion_rx.recv().await;
            completion.ok_or_else(|| "Worker dropped without completing".to_string())?;

            // Recorded native calls resolve the exact atomic outcome, never a
            // newer transcript row or the parent tool call's own success.
            if linked {
                let Some(result) = worker_links::latest_worker_result(&session_db, &directive_id)
                    .await
                    .map_err(|e| {
                        format!("Worker result unavailable in {child_session_db_id}: {e}")
                    })?
                else {
                    return Err(format!(
                        "Worker result unavailable in {child_session_db_id}: no committed outcome"
                    )
                    .into());
                };
                return inline_result(result);
            }
            // Direct helpers outside a persisted runtime retain unknown origin.
            let session = Session::new(conversation_id, session_db).await;
            match session.latest_entry() {
                Some(e) if e.entry_type == EntryType::Message => Ok(e.content.clone().into()),
                Some(e) if e.entry_type == EntryType::Error => Err(e.content.clone().into()),
                _ => Err("No response from worker".into()),
            }
        })
    }
}

fn inline_result(result: worker_links::WorkerResult) -> Result<ToolOutput, ToolError> {
    if let Some(structured) = result.structured {
        return Ok(structured_response(structured));
    }
    match (result.outcome.terminal, result.entry) {
        (WorkerTerminal::Reply, Some(entry)) => Ok(entry.content.into()),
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
            description: "Continue a finished Worker from this Agent and parent session on the same executor. Keeps context, model and tool ceilings. Waits inline unless async; if available, worker_wait observes the newest request in this invocation.".into(),
            parameters: json!({"type":"object","properties":{
                "session_db_id":{"type":"string","minLength":1},
                "message":{"type":"string","minLength":1},
                "async":{"type":"boolean"},
                "output_schema":output_contract::parameter()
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
            self.execute_with_output(arguments, ctx, None)
                .await
                .map(|r| r.text)
        })
    }

    fn execute_with_output<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
        _compact: Option<&'a dyn crate::session::CompactToolScope>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + 'a>> {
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
            let contract = output_contract::parse(arguments.get("output_schema"))?;
            let args: Args =
                serde_json::from_value(arguments).map_err(|_| "Invalid worker_send arguments")?;
            let id = args.session_db_id;
            let mut content = args.message;
            if id.is_empty() || content.trim().is_empty() {
                return Err("Expected session_db_id and message".into());
            }
            if let Some(contract) = &contract {
                contract.instruct(&mut content);
            }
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
                    contract.as_ref(),
                )
                .await
                .map_err(|error| {
                    tracing::debug!(%error, "Worker follow-up unavailable");
                    error
                        .downcast_ref::<crate::server::worker_send::SendFailure>()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| {
                            "Worker unavailable: check ownership, executor and prior completion"
                                .into()
                        })
                })?;
            if args.r#async {
                return Ok(
                    format!("Worker follow-up submitted asynchronously in session {id}").into(),
                );
            }
            // Only the runtime policy limits an inline call, just as for spawn.
            let mut results =
                observe_workers(&server, ctx, &[&id], false, Observation::Inline(&send))
                    .await
                    .map_err(|_| "Worker result unavailable")?;
            inline_result(results.pop().flatten().ok_or("Worker result unavailable")?)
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
            description: "Observe the latest request for each Worker spawned or continued by this invocation. Pass one session_db_id or join session_db_ids in input order. Pending Workers are not cancelled. Not for spawn_agent jobs.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "session_db_id": {"type": "string", "minLength": 1, "description": "Exact child session DB handle from spawn_worker."},
                    "session_db_ids": {"type": "array", "items": {"type": "string", "minLength": 1}, "minItems": 1, "maxItems": 32, "uniqueItems": true, "description": "Use instead of session_db_id; exactly one of these fields is required."},
                    "mode": {"type": "string", "enum": ["all", "any"], "description": "For session_db_ids only. Wait for all outcomes (default) or any one, including failures."},
                    "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 240, "description": "Shared observation deadline (default 30 seconds)."}
                },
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
            self.execute_with_output(arguments, ctx, None)
                .await
                .map(|r| r.text)
        })
    }

    fn execute_with_output<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
        _compact: Option<&'a dyn crate::session::CompactToolScope>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + 'a>> {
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
                    let mut unique = HashSet::new();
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
            let results = observe_workers(
                &server,
                ctx,
                &ids,
                any,
                Observation::Wait(Duration::from_secs(seconds)),
            )
            .await
            .map_err(|error| {
                tracing::debug!(%error, "Exact Worker observation unavailable");
                "Worker result unavailable for this invocation"
            })?;
            let mut results = results.into_iter();
            if multi.is_none() {
                let mut result = results.next().expect("one single-handle result");
                if let Some(structured) = result.as_mut().and_then(|r| r.structured.take()) {
                    return Ok(structured_response(structured));
                }
                return Ok(worker_response(result).to_string().into());
            }
            let results: Vec<_> = results
                .zip(ids)
                .map(|(result, id)| {
                    let mut result = worker_response(result);
                    result["session_db_id"] = json!(id);
                    result
                })
                .collect();
            let text = json!({"results": results}).to_string();
            if text.len() > crate::runtime::TOOL_OUTPUT_LIMIT {
                return Err(
                    "Worker join output exceeds 100 KiB; split the handles into smaller waits"
                        .into(),
                );
            }
            // Deliver the whole envelope intact (or fail), even when none of
            // its entries contains an artifact from a contracted Worker.
            Ok(ToolOutput::artifact(text))
        })
    }
}

fn structured_response(result: Result<Value, &'static str>) -> ToolOutput {
    let structured = result.is_ok();
    let text = structured_response_value(result).to_string();
    if structured {
        ToolOutput::artifact(text)
    } else {
        text.into()
    }
}

fn worker_response(result: Option<worker_links::WorkerResult>) -> Value {
    let Some(result) = result else {
        return json!({"state": "pending"});
    };
    if let Some(structured) = result.structured {
        return structured_response_value(structured);
    }
    let state = match result.outcome.terminal {
        WorkerTerminal::Reply => "completed",
        WorkerTerminal::Failed => "failed",
        WorkerTerminal::Cancelled => "cancelled",
        WorkerTerminal::NoReply => "no_reply",
    };
    match result.entry {
        Some(entry) => json!({"state": state, "result": entry.content}),
        None => json!({"state": state}),
    }
}

fn structured_response_value(result: Result<Value, &'static str>) -> Value {
    match result {
        Ok(artifact) => json!({"state": "completed", "artifact": artifact}),
        Err(code) => json!({"state": "failed", "contract_error": code}),
    }
}

enum Observation<'a> {
    Wait(Duration),
    Inline(&'a worker_links::WorkerSpawn),
}

async fn observe_workers(
    server: &crate::server::Server,
    ctx: &ToolContext,
    ids: &[&str],
    any: bool,
    observation: Observation<'_>,
) -> anyhow::Result<Vec<Option<worker_links::WorkerResult>>> {
    let caller = ctx
        .tool_call_site
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no recorded Worker invocation"))?;
    let (parent, signing_key) = {
        let session = ctx.session.lock().await;
        (session.database().clone(), session.signing_key())
    };
    let authorize = || async {
        let parent = crate::session::current_session_writer(&parent, signing_key.as_ref()).await?;
        crate::session::jobs::require_observer_write(&parent).await?;
        crate::session::require_session_participant(
            &parent,
            &ctx.agent_name,
            ctx.agent_identity.as_ref(),
        )
        .await?;
        let spawns = worker_links::joinable_worker_spawns(&parent, ids, caller).await?;
        if let Observation::Inline(expected) = observation {
            anyhow::ensure!(
                spawns.as_slice() == std::slice::from_ref(expected),
                "Worker submission changed"
            );
        }
        Ok::<_, anyhow::Error>((parent, spawns))
    };
    // Validate the whole request before yielding or observing any outcome.
    let (parent, spawns) = authorize().await?;
    let children = server.registry().open_worker_sessions(ids).await?;
    futures::future::try_join_all(
        spawns
            .iter()
            .zip(&children)
            .map(|(spawn, child)| worker_links::verify_worker_child(&parent, child, spawn)),
    )
    .await?;

    ctx.yield_for_observation();
    let mut observed = vec![None; ids.len()];
    let mut waits: FuturesUnordered<_> = spawns
        .iter()
        .zip(&children)
        .enumerate()
        .map(|(index, (spawn, child))| async move {
            Ok::<_, anyhow::Error>((
                index,
                wait_for_worker_outcome(child, &spawn.directive_id).await?,
            ))
        })
        .collect();
    let deadline = match observation {
        Observation::Wait(bound) => Some(tokio::time::Instant::now() + bound),
        Observation::Inline(_) => None,
    };
    while let Some(result) = match deadline {
        Some(at) => tokio::time::timeout_at(at, waits.next())
            .await
            .ok()
            .flatten(),
        None => waits.next().await,
    } {
        let (index, outcome) = result?;
        observed[index] = Some(outcome);
        if any {
            break;
        }
    }
    // Drop only subscriptions, never the Workers themselves.
    drop(waits);
    let any_completed = any && observed.iter().any(Option::is_some);
    if ids.len() == 1 && observed[0].is_none() {
        return Ok(vec![None]);
    }
    // The wait didn't acquire a lease on membership or on the links.
    let (parent, current_spawns) = authorize().await?;
    anyhow::ensure!(
        current_spawns == spawns,
        "Worker link changed while waiting"
    );
    futures::future::try_join_all(spawns.iter().zip(&children).zip(observed).map(
        |((spawn, child), outcome)| {
            let parent = &parent;
            async move {
                crate::session::jobs::require_observer_write(child).await?;
                worker_links::verify_worker_child(parent, child, spawn).await?;
                // An `any` winner can leave other already-finished children unpolled.
                let current = if outcome.is_some() || any_completed {
                    worker_links::latest_worker_result(child, &spawn.directive_id).await?
                } else {
                    None
                };
                if let Some(outcome) = outcome {
                    anyhow::ensure!(
                        current
                            .as_ref()
                            .is_some_and(|current| current.outcome == outcome),
                        "Worker outcome changed while waiting"
                    );
                }
                Ok(current)
            }
        },
    ))
    .await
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
        if let Some(result) = worker_links::latest_worker_result(child, directive_id).await? {
            return Ok(result.outcome);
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

    #[tokio::test]
    async fn worker_wait_descriptor_is_portable_on_native_provider_wires() {
        use crate::config::{Backend, BackendType, ModelApi};
        use crate::runtime::RuntimeMessage;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let registry = Arc::new(ToolRegistry::new());
        registry.register(WorkerWait {
            server: Default::default(),
        });
        let (_instance, session) = fresh_session().await;
        let definitions = tool_context(session, registry).definitions();
        for (kind, api, endpoint, schema, response) in [
            (
                BackendType::Anthropic,
                None,
                "/messages",
                "/tools/0/input_schema",
                json!({"stop_reason":"end_turn","content":[{"type":"text","text":"ok"}]}),
            ),
            (
                BackendType::OpenAICompatible,
                Some(ModelApi::ChatCompletions),
                "/chat/completions",
                "/tools/0/function/parameters",
                json!({"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}),
            ),
            (
                BackendType::OpenAICompatible,
                Some(ModelApi::Responses),
                "/responses",
                "/tools/0/parameters",
                json!({"status":"completed","output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"ok"}]}]}),
            ),
        ] {
            let wire = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(endpoint))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .expect(1)
                .mount(&wire)
                .await;
            let mut backend = Backend::new(kind);
            backend.api = api;
            backend.api_base = Some(wire.uri());
            backend.api_key = Some("test-only-token".into());
            let manager = BackendManager::new(&Some(vec![backend]), empty_secrets().await);
            manager
                .chat_with_tools_for_model(
                    None,
                    &[RuntimeMessage::User("observe help".into())],
                    &definitions,
                    "mock-model",
                )
                .await
                .unwrap();
            let requests = wire.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            let body: Value = requests[0].body_json().unwrap();
            let schema = body.pointer(schema).unwrap();
            assert_eq!(schema, &definitions[0].parameters);
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["properties"]["session_db_ids"]["maxItems"], 32);
            assert!(schema.get("oneOf").is_none() && schema.get("not").is_none());
        }
    }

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
