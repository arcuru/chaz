//! Per-model-call context projection, driven through the real runtime and
//! extension hub against the recording `MockBackend`. Fixtures are inert:
//! no live model, no network.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::{
    MockBackend, RecordedCall, empty_secrets, fresh_session, fresh_session_registry,
    permissive_security,
};
use crate::backends::BackendManager;
use crate::error::LlmError;
use crate::extension::caps::{CapFuture, CapabilityKind};
use crate::extension::projection::{
    ContextProjectionGrant, ContextProjector, ContextSource, ProjectedRequest, ProjectionAuthority,
    ProjectionCall,
};
use crate::extension::{
    Extension, ExtensionEvent, ExtensionHub, ExtensionInstance, HookKind, PeerHandles, Scope,
    ScopeCtx, append_event, manifest::ExtensionManifest,
};
use crate::hosted_index::HostedIndex;
use crate::runtime::{
    self, LLMResponse, ModelCallScope, RuntimeMessage, RuntimeRecord, RuntimeRecorder,
    ToolCallRequest, ToolResultOutcome,
};
use crate::session::Session;
use crate::tool::{
    ScopedTools, Tool, ToolContext, ToolDescriptor, ToolError, ToolPolicyRegistry, ToolRegistry,
};

// ---- Projector fixtures ----------------------------------------------------

type EditFn = fn(&ProjectionCall<'_>, ProjectedRequest) -> anyhow::Result<ProjectedRequest>;

type Edit =
    dyn Fn(&ProjectionCall<'_>, ProjectedRequest) -> anyhow::Result<ProjectedRequest> + Send + Sync;

/// A projector whose behavior is a closure; counts and logs invocations.
struct FnProjector {
    edit: Box<Edit>,
    invocations: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<SeenCall>>>,
}

#[derive(Clone, Debug)]
struct SeenCall {
    model_round: u64,
    authority: ProjectionAuthority,
    required: bool,
    request_id: Option<String>,
    attempt_id: Option<String>,
    session_db_id: Option<String>,
    sources: Vec<ContextSource>,
    input: ProjectedRequest,
}

impl ContextProjector for FnProjector {
    fn project<'a>(
        &'a self,
        call: &'a ProjectionCall<'a>,
        request: ProjectedRequest,
    ) -> CapFuture<'a, ProjectedRequest> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(SeenCall {
            model_round: call.model_round,
            authority: call.authority,
            required: call.required,
            request_id: call.request_id.map(str::to_string),
            attempt_id: call.attempt_id.map(str::to_string),
            session_db_id: call.session_db_id.map(str::to_string),
            sources: call.sources.to_vec(),
            input: request.clone(),
        });
        let result = (self.edit)(call, request);
        Box::pin(async move { result })
    }
}

/// A Global-scope extension publishing one projector.
pub(crate) struct ProjectingExt {
    name: &'static str,
    declares: bool,
    projector: Arc<FnProjector>,
    scopes: Vec<Scope>,
    tag_scope: bool,
}

struct ScopedProjector {
    inner: Arc<FnProjector>,
    tag: String,
}

impl ContextProjector for ScopedProjector {
    fn project<'a>(
        &'a self,
        call: &'a ProjectionCall<'a>,
        mut request: ProjectedRequest,
    ) -> CapFuture<'a, ProjectedRequest> {
        request
            .messages
            .push(RuntimeMessage::User(self.tag.clone()));
        self.inner.project(call, request)
    }
}

struct ProjectingInstance {
    manifest: ExtensionManifest,
    projector: Arc<dyn ContextProjector>,
}

impl ExtensionInstance for ProjectingInstance {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }
    fn context_projector(&self) -> Option<Arc<dyn ContextProjector>> {
        Some(self.projector.clone())
    }
}

impl Extension for ProjectingExt {
    fn name(&self) -> &'static str {
        self.name
    }
    fn supported_hooks(&self) -> &[HookKind] {
        &[]
    }
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest {
            name: self.name.into(),
            extension_ref: crate::extension::ExtensionRef::builtin(self.name),
            supported_hooks: Vec::new(),
            required_capabilities: Vec::new(),
            requested_capabilities: Vec::new(),
            provides_capabilities: if self.declares {
                vec![CapabilityKind::ContextProjection]
            } else {
                Vec::new()
            },
        }
    }
    fn instantiate<'a>(
        &'a self,
        scope: ScopeCtx<'a>,
    ) -> crate::extension::instance::InstantiateFuture<'a> {
        let projector: Arc<dyn ContextProjector> = if self.tag_scope {
            let tag = match scope {
                ScopeCtx::Global { .. } => "global".to_string(),
                ScopeCtx::Agent { agent_name, .. } => format!("agent:{agent_name}"),
                ScopeCtx::Session { session_db_id, .. } => format!("session:{session_db_id}"),
            };
            Arc::new(ScopedProjector {
                inner: self.projector.clone(),
                tag,
            })
        } else {
            self.projector.clone()
        };
        let instance = ProjectingInstance {
            manifest: self.manifest(),
            projector,
        };
        Box::pin(async move { Ok(Arc::new(instance) as Arc<dyn ExtensionInstance>) })
    }
    fn scopes(&self) -> &[Scope] {
        &self.scopes
    }
}

pub(crate) struct Probe {
    invocations: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<SeenCall>>>,
    pub(crate) ext: Arc<ProjectingExt>,
}

impl Probe {
    pub(crate) fn count(&self) -> usize {
        self.invocations.load(Ordering::SeqCst)
    }
    fn seen(&self) -> Vec<SeenCall> {
        self.seen.lock().unwrap().clone()
    }
}

pub(crate) fn probe(
    name: &'static str,
    edit: impl Fn(&ProjectionCall<'_>, ProjectedRequest) -> anyhow::Result<ProjectedRequest>
    + Send
    + Sync
    + 'static,
) -> Probe {
    probe_declaring(name, true, edit)
}

fn probe_declaring(
    name: &'static str,
    declares: bool,
    edit: impl Fn(&ProjectionCall<'_>, ProjectedRequest) -> anyhow::Result<ProjectedRequest>
    + Send
    + Sync
    + 'static,
) -> Probe {
    let invocations = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let projector = Arc::new(FnProjector {
        edit: Box::new(edit),
        invocations: invocations.clone(),
        seen: seen.clone(),
    });
    Probe {
        invocations,
        seen,
        ext: Arc::new(ProjectingExt {
            name,
            declares,
            projector,
            scopes: vec![Scope::Global],
            tag_scope: false,
        }),
    }
}

fn noop() -> impl Fn(&ProjectionCall<'_>, ProjectedRequest) -> anyhow::Result<ProjectedRequest> {
    |_, request| Ok(request)
}

/// Append `tag` to the last User message.
fn tag_last_user(
    tag: &'static str,
) -> impl Fn(&ProjectionCall<'_>, ProjectedRequest) -> anyhow::Result<ProjectedRequest> {
    move |_, mut request| {
        if let Some(RuntimeMessage::User(text)) = request
            .messages
            .iter_mut()
            .rev()
            .find(|m| matches!(m, RuntimeMessage::User(_)))
        {
            text.push_str(tag);
        }
        Ok(request)
    }
}

fn grant(name: &str, authority: ProjectionAuthority, required: bool) -> ContextProjectionGrant {
    ContextProjectionGrant {
        extension: name.into(),
        authority,
        required,
    }
}

// ---- Tools -----------------------------------------------------------------

struct CountingTool {
    name: &'static str,
    output: &'static str,
    calls: Arc<AtomicUsize>,
}

impl Tool for CountingTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: self.name.into(),
            description: format!("{} test tool", self.name),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }
    fn execute<'a>(
        &'a self,
        _arguments: Value,
        _ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let output = self.output.to_string();
        Box::pin(async move { Ok(output) })
    }
}

/// Deactivates an extension in the session log when it runs, so the next
/// model call of the same turn observes the revocation.
struct DeactivateTool {
    session: Arc<tokio::sync::Mutex<Session>>,
    extension: &'static str,
}

impl Tool for DeactivateTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "deactivate".into(),
            description: "Deactivate an extension".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }
    fn execute<'a>(
        &'a self,
        _arguments: Value,
        _ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let db = self.session.lock().await.database().clone();
            append_event(
                &db,
                ExtensionEvent::Deactivated {
                    name: self.extension.into(),
                    timestamp: chrono::Utc::now() + chrono::Duration::seconds(1),
                },
            )
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;
            Ok("deactivated".into())
        })
    }
}

/// Records originals, optionally writing through the real session store.
#[derive(Default)]
struct CollectingRecorder {
    records: Mutex<Vec<RuntimeRecord>>,
    session: Option<Arc<tokio::sync::Mutex<Session>>>,
}

impl RuntimeRecorder for CollectingRecorder {
    fn record<'a>(
        &'a self,
        message: RuntimeRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        use crate::session::{TurnRequestId, TurnTranscriptMessage, TurnTranscriptRecord};
        let sequence = {
            let mut records = self.records.lock().unwrap();
            let sequence = records.len() as u64;
            records.push(message.clone());
            sequence
        };
        Box::pin(async move {
            let Some(session) = &self.session else {
                return Ok(());
            };
            let message = match message {
                RuntimeRecord::Steering {
                    model_sequence,
                    inputs,
                } => TurnTranscriptMessage::Steering {
                    model_sequence,
                    inputs,
                },
                RuntimeRecord::Cancelled => TurnTranscriptMessage::Cancelled,
                RuntimeRecord::ModelResponse {
                    model_sequence,
                    content,
                    tool_calls,
                    provider_extra,
                    metadata,
                    terminal,
                } => TurnTranscriptMessage::ModelResponse {
                    model_sequence,
                    content,
                    tool_calls,
                    provider_extra,
                    metadata,
                    terminal,
                },
                RuntimeRecord::ToolResult {
                    model_sequence,
                    call_index,
                    call_id,
                    name,
                    output,
                    outcome,
                } => TurnTranscriptMessage::ToolResult {
                    model_sequence,
                    call_index,
                    call_id,
                    name,
                    output,
                    outcome,
                },
            };
            session
                .lock()
                .await
                .append_turn_transcript(
                    TurnTranscriptRecord {
                        identity: None,
                        request_id: TurnRequestId::parse("projection-test"),
                        attempt_id: "projection-test".into(),
                        sequence,
                        timestamp: chrono::Utc::now(),
                        message,
                    },
                    Vec::new(),
                )
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Sends one opening input and one input at the first closing boundary.
struct BoundaryRecorder {
    records: CollectingRecorder,
    dispatches: Mutex<Vec<u64>>,
    observations: Mutex<Vec<crate::session::usage::CallObservation>>,
    opening: Mutex<Option<String>>,
    closing: Mutex<Option<String>>,
}

impl RuntimeRecorder for BoundaryRecorder {
    fn observe_call<'a>(
        &'a self,
        call: crate::session::usage::CallObservation,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        assert_eq!(
            self.dispatches.lock().unwrap().last().copied(),
            Some(call.model_sequence),
            "input incorporation must precede call observation"
        );
        self.observations.lock().unwrap().push(call);
        Box::pin(async { Ok(()) })
    }

    fn input_boundary<'a>(
        &'a self,
        _model_sequence: u64,
        closing: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<RuntimeMessage>, String>> + Send + 'a>> {
        let input = if closing {
            &self.closing
        } else {
            &self.opening
        };
        let messages = input
            .lock()
            .unwrap()
            .take()
            .map(RuntimeMessage::User)
            .into_iter()
            .collect();
        Box::pin(async move { Ok(messages) })
    }

    fn input_dispatch<'a>(
        &'a self,
        sequence: u64,
        messages: &'a [RuntimeMessage],
        _baseline: &'a [RuntimeMessage],
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        self.dispatches.lock().unwrap().push(sequence);
        assert!(
            messages
                .iter()
                .any(|m| matches!(m, RuntimeMessage::User(_)))
        );
        Box::pin(async { Ok(()) })
    }

    fn record<'a>(
        &'a self,
        message: RuntimeRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        self.records.record(message)
    }
}

// ---- Harness ---------------------------------------------------------------

struct Fixture {
    _session_instance: eidetica::Instance,
    _registry_instance: eidetica::Instance,
    session: Arc<tokio::sync::Mutex<Session>>,
    hub: Arc<ExtensionHub>,
    peer: Arc<PeerHandles>,
    ctx: ToolContext,
    mock: Arc<MockBackend>,
    backend: BackendManager,
    tools: Arc<ToolRegistry>,
}

impl Fixture {
    /// Install `probes`, grant `grants`, and activate `active` for the
    /// session and turn.
    async fn new(probes: &[&Probe], grants: &[ContextProjectionGrant], active: &[&str]) -> Self {
        Self::with_mock(MockBackend::new(), probes, grants, active).await
    }

    async fn with_mock(
        mock: MockBackend,
        probes: &[&Probe],
        grants: &[ContextProjectionGrant],
        active: &[&str],
    ) -> Self {
        let (registry_instance, registry) = fresh_session_registry().await;
        let (session_instance, session) = fresh_session().await;
        let tools = Arc::new(ToolRegistry::new());
        let mut hub = ExtensionHub::new();
        hub.set_session_registry(registry.clone());
        let peer = Arc::new(PeerHandles {
            registry,
            agent_index: HostedIndex::empty("agent"),
            memory_bank_index: HostedIndex::empty("bank"),
            skill_bank_index: HostedIndex::empty("skill_bank"),
            embedder: None,
            secrets: None,
            server_slot: crate::instance::ServerSlot::default(),
            mcp_registry: Arc::new(crate::mcp::McpRegistry::new()),
            agent_state_allowlist: Default::default(),
            tool_registry: tools.clone(),
        });
        hub.set_peer_handles(peer.clone());
        hub.set_context_projection_grants(grants).unwrap();
        hub.install_all(
            probes
                .iter()
                .map(|p| p.ext.clone() as Arc<dyn Extension>)
                .collect(),
        )
        .await
        .unwrap();
        // The session log activates every installed extension, as a real
        // session_start does; the turn set narrows to `active`.
        let db = session.lock().await.database().clone();
        hub.record_active(&db).await.unwrap();
        let mut ctx = super::tool_context(session.clone(), tools.clone());
        ctx.active_extensions = active.iter().map(|s| s.to_string()).collect();
        let mock = Arc::new(mock);
        let backend = BackendManager::with_mock(mock.clone(), empty_secrets().await);
        Self {
            _session_instance: session_instance,
            _registry_instance: registry_instance,
            session,
            hub: Arc::new(hub),
            peer,
            ctx,
            mock,
            backend,
            tools,
        }
    }

    fn register(&self, tool: impl Tool + 'static) {
        // The turn's scoped tools read through to this registry.
        self.tools.register(tool);
    }

    async fn run(
        &self,
        messages: Vec<RuntimeMessage>,
        scope: ModelCallScope,
    ) -> (Result<runtime::RuntimeOutcome, String>, Vec<RuntimeRecord>) {
        self.run_recording(messages, scope, false).await
    }

    async fn run_recording(
        &self,
        messages: Vec<RuntimeMessage>,
        scope: ModelCallScope,
        persist: bool,
    ) -> (Result<runtime::RuntimeOutcome, String>, Vec<RuntimeRecord>) {
        let recorder = Arc::new(CollectingRecorder {
            session: persist.then(|| self.session.clone()),
            ..Default::default()
        });
        let result = self.execute(messages, scope, recorder.clone()).await;
        let records = recorder.records.lock().unwrap().clone();
        (result, records)
    }

    async fn execute(
        &self,
        messages: Vec<RuntimeMessage>,
        scope: ModelCallScope,
        recorder: Arc<dyn RuntimeRecorder>,
    ) -> Result<runtime::RuntimeOutcome, String> {
        runtime::execute_with_recorder(
            Some("mock-model"),
            messages,
            &self.backend,
            &permissive_security(),
            &self.ctx,
            &ToolPolicyRegistry::empty(),
            Some(recorder),
            Some(&self.hub),
            None,
            scope,
        )
        .await
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.mock.recorded_calls()
    }
}

fn prompt() -> Vec<RuntimeMessage> {
    vec![
        RuntimeMessage::System("You are a test agent.".into()),
        RuntimeMessage::User("question".into()),
    ]
}

fn echo_tool(calls: &Arc<AtomicUsize>) -> CountingTool {
    CountingTool {
        name: "echo",
        output: "original tool output",
        calls: calls.clone(),
    }
}

fn push_call(mock: &MockBackend, id: &str, name: &str) {
    mock.push_tool_calls(vec![(id.to_string(), name.to_string(), "{}".to_string())]);
}

fn user_texts(call: &RecordedCall) -> Vec<String> {
    call.messages
        .iter()
        .filter_map(|m| match m {
            RuntimeMessage::User(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

// ---- Coverage of every logical model call ----------------------------------

#[tokio::test]
async fn projection_runs_on_first_continuation_and_no_tool_calls() {
    let p = probe("tagger", |call, mut request| {
        request.messages.push(RuntimeMessage::User(format!(
            "[round {}]",
            call.model_round
        )));
        Ok(request)
    });
    let fx = Fixture::new(
        &[&p],
        &[grant("tagger", ProjectionAuthority::Conversation, true)],
        &["tagger"],
    )
    .await;
    let echo_calls = Arc::new(AtomicUsize::new(0));
    fx.register(echo_tool(&echo_calls));
    push_call(&fx.mock, "c1", "echo");
    fx.mock.push_text("done");

    let (result, records) = fx.run(prompt(), ModelCallScope::default()).await;
    assert_eq!(result.unwrap().body, "done");
    let calls = fx.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(user_texts(&calls[0]).last().unwrap(), "[round 0]");
    assert_eq!(user_texts(&calls[1]).last().unwrap(), "[round 1]");
    // A fresh baseline each round: the round-0 tag does not accumulate.
    assert!(!user_texts(&calls[1]).contains(&"[round 0]".to_string()));
    assert_eq!(p.count(), 2);
    assert_eq!(echo_calls.load(Ordering::SeqCst), 1);
    // The round-1 input carried the real exchange, attributed to round 0.
    let round1 = &p.seen()[1];
    assert!(
        round1
            .sources
            .contains(&ContextSource::CurrentAttempt { model_sequence: 0 })
    );
    assert!(matches!(records[0], RuntimeRecord::ModelResponse { .. }));

    // The no-tools fast path is projected too.
    let p = probe("tagger", tag_last_user(" [fast]"));
    let fx = Fixture::with_mock(
        MockBackend::new().with_supports_tools(false),
        &[&p],
        &[grant("tagger", ProjectionAuthority::Conversation, true)],
        &["tagger"],
    )
    .await;
    fx.mock.push_text("plain");
    let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
    assert_eq!(result.unwrap().body, "plain");
    assert_eq!(user_texts(&fx.calls()[0]), ["question [fast]"]);
    assert_eq!(p.count(), 1);
}

#[tokio::test]
async fn projection_preserves_steering_boundaries_and_originals() {
    for tool_exchange in [false, true] {
        let p = probe("tagger", |call, mut request| {
            request.messages.push(RuntimeMessage::User(format!(
                "[round {}]",
                call.model_round
            )));
            Ok(request)
        });
        let fx = Fixture::with_mock(
            MockBackend::new().with_supports_tools(tool_exchange),
            &[&p],
            &[grant("tagger", ProjectionAuthority::Conversation, true)],
            &["tagger"],
        )
        .await;
        let echo_calls = Arc::new(AtomicUsize::new(0));
        if tool_exchange {
            fx.register(echo_tool(&echo_calls));
            push_call(&fx.mock, "steering-echo", "echo");
        }
        fx.mock.push_text("provisional");
        fx.mock.push_text("terminal");
        let recorder = Arc::new(BoundaryRecorder {
            records: CollectingRecorder::default(),
            dispatches: Mutex::new(Vec::new()),
            observations: Mutex::new(Vec::new()),
            opening: Mutex::new(Some("steer-before".into())),
            closing: Mutex::new(Some("steer-after".into())),
        });
        let outcome = fx
            .execute(prompt(), ModelCallScope::default(), recorder.clone())
            .await
            .unwrap();
        assert_eq!(outcome.body, "terminal");
        let calls = fx.calls();
        let final_round = if tool_exchange { 2 } else { 1 };
        assert_eq!(calls.len(), final_round + 1);
        assert_eq!(p.count(), calls.len());
        let observations = recorder.observations.lock().unwrap();
        assert_eq!(observations.len(), calls.len() * 2);
        for (call, pair) in calls.iter().zip(observations.as_chunks::<2>().0) {
            assert!(!pair[0].responded);
            assert!(pair[1].responded);
            assert_eq!(pair[0].model_sequence, pair[1].model_sequence);
            assert_eq!(pair[0].timestamp, pair[1].timestamp);
            assert_eq!(
                pair[0].input_tokens,
                crate::context::estimate_request_tokens(&call.messages, &call.tools) as u64,
                "telemetry must count the projected request including steering"
            );
        }
        assert_eq!(
            echo_calls.load(Ordering::SeqCst),
            usize::from(tool_exchange)
        );
        let seen = p.seen();
        for (round, call) in calls.iter().enumerate() {
            assert_eq!(
                user_texts(call).last().unwrap(),
                &format!("[round {round}]")
            );
            assert_eq!(seen[round].model_round, round as u64);
            assert_eq!(seen[round].sources.len(), seen[round].input.messages.len());
            assert!(!user_texts(call).contains(&"[round 0]".into()) || round == 0);
        }
        assert_eq!(
            seen[0].sources[2],
            ContextSource::CurrentAttempt { model_sequence: 0 }
        );
        assert_eq!(
            seen[final_round].sources.last().unwrap(),
            &ContextSource::CurrentAttempt {
                model_sequence: final_round as u64
            }
        );
        assert_eq!(
            user_texts(&calls[final_round]),
            [
                "question".to_string(),
                "steer-before".to_string(),
                "steer-after".to_string(),
                format!("[round {final_round}]")
            ]
        );
        let records = recorder.records.records.lock().unwrap();
        assert!(
            records
                .iter()
                .any(|r| matches!(r, RuntimeRecord::ModelResponse {
            content: Some(text), terminal: false, ..
        } if text == "provisional"))
        );
        assert!(
            matches!(records.last().unwrap(), RuntimeRecord::ModelResponse {
            content: Some(text), terminal: true, ..
        } if text == "terminal")
        );
        if tool_exchange {
            assert!(
                records
                    .iter()
                    .any(|r| matches!(r, RuntimeRecord::ToolResult {
                output, ..
            } if output == "original tool output"))
            );
        }
    }
}

#[tokio::test]
async fn projection_refuses_steered_continuation_on_required_failure_or_budget() {
    for tool_capable in [false, true] {
        for oversize in [false, true] {
            let p = probe("required", move |call, request| {
                if !oversize && call.model_round > 0 {
                    anyhow::bail!("required continuation refused");
                }
                Ok(request)
            });
            let fx = Fixture::with_mock(
                MockBackend::new().with_supports_tools(tool_capable),
                &[&p],
                &[grant("required", ProjectionAuthority::Conversation, true)],
                &["required"],
            )
            .await;
            let echo_calls = Arc::new(AtomicUsize::new(0));
            if tool_capable {
                fx.register(echo_tool(&echo_calls));
            }
            let extra = serde_json::Map::from_iter([
                (
                    crate::responses::OUTPUT_ITEMS.into(),
                    json!([
                        {"type":"reasoning","id":"native","encrypted_content":"retained","summary":[]},
                        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"provisional"}]}
                    ]),
                ),
                (
                    crate::responses::REPLAY_ORIGIN.into(),
                    json!({"version":1,"api":"responses","requested_model":"mock-model","connection":"opaque-scope"}),
                ),
            ]);
            fx.mock.push_response(Ok(LLMResponse::Text {
                content: "provisional".into(),
                provider_extra: extra.clone(),
                metadata: None,
            }));
            fx.mock.push_text("must not dispatch");
            let recorder = Arc::new(BoundaryRecorder {
                records: CollectingRecorder::default(),
                dispatches: Mutex::new(Vec::new()),
                observations: Mutex::new(Vec::new()),
                opening: Mutex::new(None),
                closing: Mutex::new(Some(if oversize {
                    "oversize steering ".repeat(10_000)
                } else {
                    "steer-after".into()
                })),
            });
            let result = fx
                .execute(
                    prompt(),
                    ModelCallScope {
                        request_budget_tokens: Some(1_000),
                        ..Default::default()
                    },
                    recorder.clone(),
                )
                .await;
            assert!(
                result.is_err(),
                "steered continuation bypassed its required gate"
            );
            assert_eq!(fx.calls().len(), 1, "invalid continuation reached backend");
            assert_eq!(echo_calls.load(Ordering::SeqCst), 0);
            assert_eq!(p.count(), 2);
            assert!(p.seen()[1].input.messages.iter().any(|m| matches!(m,
                RuntimeMessage::AssistantWithExtra {provider_extra,..} if provider_extra == &extra)),
                "native output and origin must survive steering before refusal");
            assert_eq!(recorder.observations.lock().unwrap().len(), 2);
            assert!(
                recorder
                    .observations
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|c| c.model_sequence == 0)
            );
            assert_eq!(
                *recorder.dispatches.lock().unwrap(),
                [0],
                "refused input cannot be promoted"
            );
            assert!(matches!(
                recorder.records.records.lock().unwrap().last().unwrap(),
                RuntimeRecord::ModelResponse {
                    terminal: false,
                    ..
                }
            ));
        }
    }
}

#[tokio::test]
async fn projector_receives_scoped_identity_and_sources() {
    let p = probe("observer", noop());
    let mut fx = Fixture::new(
        &[&p],
        &[grant("observer", ProjectionAuthority::FullContext, false)],
        &["observer"],
    )
    .await;
    fx.ctx.turn_request_id = Some(crate::session::TurnRequestId::parse("request-1"));
    fx.mock.push_text("ok");
    let sources = vec![
        ContextSource::Instructions,
        ContextSource::SessionEntry {
            index: 4,
            sender: "user".into(),
            timestamp: chrono::Utc::now(),
        },
    ];
    let (result, _) = fx
        .run(
            prompt(),
            ModelCallScope {
                cache: Default::default(),
                context_strategy: None,
                attempt_id: Some("attempt-1".into()),
                request_budget_tokens: Some(10_000),
                sources: sources.clone(),
                ..Default::default()
            },
        )
        .await;
    result.unwrap();
    let seen = &p.seen()[0];
    assert_eq!(seen.model_round, 0);
    assert_eq!(seen.authority, ProjectionAuthority::FullContext);
    assert!(!seen.required);
    assert_eq!(seen.attempt_id.as_deref(), Some("attempt-1"));
    assert_eq!(
        seen.request_id.as_deref(),
        fx.ctx.turn_request_id.as_ref().map(|id| id.as_str())
    );
    let session_id = fx.session.lock().await.database().root_id().to_string();
    assert_eq!(seen.session_db_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(seen.sources, sources);
}

// ---- Order, no-op, accumulation, retry -------------------------------------

#[tokio::test]
async fn noncommuting_projectors_follow_phase_then_list_order() {
    async fn run_order(grants: &[ContextProjectionGrant]) -> String {
        let a = probe("a", tag_last_user("+a"));
        let b = probe("b", tag_last_user("+b"));
        let full = probe("full", |_, mut request| {
            request
                .messages
                .retain(|m| !matches!(m, RuntimeMessage::System(_)));
            if let Some(RuntimeMessage::User(text)) = request.messages.last_mut() {
                text.push_str("+full");
            }
            Ok(request)
        });
        let fx = Fixture::new(&[&a, &b, &full], grants, &["a", "b", "full"]).await;
        fx.mock.push_text("ok");
        fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
        user_texts(&fx.calls()[0]).pop().unwrap()
    }
    let ab = [
        grant("full", ProjectionAuthority::FullContext, false),
        grant("a", ProjectionAuthority::Conversation, false),
        grant("b", ProjectionAuthority::Conversation, false),
    ];
    let ba = [
        grant("full", ProjectionAuthority::FullContext, false),
        grant("b", ProjectionAuthority::Conversation, false),
        grant("a", ProjectionAuthority::Conversation, false),
    ];
    // Full-context runs after the conversation phase even when listed first.
    assert_eq!(run_order(&ab).await, "question+a+b+full");
    assert_eq!(run_order(&ab).await, "question+a+b+full");
    assert_eq!(run_order(&ba).await, "question+b+a+full");
}

#[tokio::test]
async fn noop_projection_sends_the_unprojected_request() {
    async fn requests(with_projector: bool) -> Vec<RecordedCall> {
        let p = probe("noop", noop());
        let grants = if with_projector {
            vec![grant("noop", ProjectionAuthority::FullContext, true)]
        } else {
            Vec::new()
        };
        let fx = Fixture::new(&[&p], &grants, &["noop"]).await;
        let echo_calls = Arc::new(AtomicUsize::new(0));
        fx.register(echo_tool(&echo_calls));
        push_call(&fx.mock, "c1", "echo");
        fx.mock.push_text("done");
        fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
        assert_eq!(p.count(), if with_projector { 2 } else { 0 });
        fx.calls()
    }
    let plain = requests(false).await;
    let projected = requests(true).await;
    assert_eq!(plain.len(), projected.len());
    for (a, b) in plain.iter().zip(&projected) {
        assert_eq!(a.messages, b.messages);
        assert_eq!(a.tools, b.tools);
    }
}

#[tokio::test]
async fn transport_retry_resends_the_accepted_request_without_reprojecting() {
    let p = probe("tagger", tag_last_user(" [projected]"));
    let fx = Fixture::new(
        &[&p],
        &[grant("tagger", ProjectionAuthority::Conversation, true)],
        &["tagger"],
    )
    .await;
    fx.mock.push_err(LlmError::ServerError {
        status: 503,
        message: "transient".into(),
    });
    fx.mock.push_text("after retry");
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
    assert!(start.elapsed() >= std::time::Duration::from_secs(1));
    assert_eq!(result.unwrap().body, "after retry");
    let calls = fx.calls();
    assert_eq!(calls.len(), 2, "one failed transport attempt, one retry");
    assert_eq!(calls[0].messages, calls[1].messages);
    assert_eq!(calls[0].tools, calls[1].tools);
    assert_eq!(user_texts(&calls[1]), ["question [projected]"]);
    assert_eq!(p.count(), 1, "one logical call, one projection");
}

// ---- Grants, activation, and declarations ----------------------------------

#[tokio::test]
async fn ungranted_undeclared_and_inactive_projectors_never_run() {
    // Installed and active, but not granted.
    let p = probe("ungranted", tag_last_user("!"));
    let fx = Fixture::new(&[&p], &[], &["ungranted"]).await;
    fx.mock.push_text("ok");
    fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
    assert_eq!(p.count(), 0);
    assert_eq!(user_texts(&fx.calls()[0]), ["question"]);

    // Granted optional, but the manifest does not provide the capability.
    let p = probe_declaring("undeclared", false, tag_last_user("!"));
    let fx = Fixture::new(
        &[&p],
        &[grant(
            "undeclared",
            ProjectionAuthority::Conversation,
            false,
        )],
        &["undeclared"],
    )
    .await;
    fx.mock.push_text("ok");
    fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
    assert_eq!(p.count(), 0);

    // Granted optional, but disabled for this session/agent.
    let p = probe("disabled", tag_last_user("!"));
    let fx = Fixture::new(
        &[&p],
        &[grant("disabled", ProjectionAuthority::Conversation, false)],
        &[],
    )
    .await;
    fx.mock.push_text("ok");
    fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
    assert_eq!(p.count(), 0);
    assert_eq!(user_texts(&fx.calls()[0]), ["question"]);
}

#[tokio::test]
async fn required_projector_that_cannot_run_emits_no_request() {
    for (label, p, active) in [
        ("missing", None, vec![]),
        (
            "undeclared",
            Some(probe_declaring("needed", false, noop())),
            vec!["needed"],
        ),
        ("inactive", Some(probe("needed", noop())), vec![]),
        (
            "failing",
            Some(probe("needed", |_, _| anyhow::bail!("broken projector"))),
            vec!["needed"],
        ),
        (
            "panicking",
            Some(probe("needed", |_, _| panic!("projector panic"))),
            vec!["needed"],
        ),
    ] {
        let probes: Vec<&Probe> = p.iter().collect();
        let fx = Fixture::new(
            &probes,
            &[grant("needed", ProjectionAuthority::Conversation, true)],
            &active,
        )
        .await;
        fx.mock.push_text("never sent");
        let (result, records) = fx.run(prompt(), ModelCallScope::default()).await;
        let error = result
            .err()
            .unwrap_or_else(|| panic!("{label}: dispatched"));
        assert!(
            error.contains("required context projector 'needed'"),
            "{label}: {error}"
        );
        assert!(fx.calls().is_empty(), "{label}: a request was sent");
        assert!(records.is_empty(), "{label}: something was recorded");
    }
}

#[tokio::test]
async fn revocation_mid_turn_stops_the_projector_at_the_next_call() {
    // Optional: skipped from the next call on.
    let p = probe("revocable", tag_last_user(" [projected]"));
    let fx = Fixture::new(
        &[&p],
        &[grant("revocable", ProjectionAuthority::Conversation, false)],
        &["revocable"],
    )
    .await;
    fx.register(DeactivateTool {
        session: fx.session.clone(),
        extension: "revocable",
    });
    push_call(&fx.mock, "c1", "deactivate");
    fx.mock.push_text("done");
    fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
    let calls = fx.calls();
    assert_eq!(user_texts(&calls[0]), ["question [projected]"]);
    assert_eq!(user_texts(&calls[1]), ["question"]);
    assert_eq!(p.count(), 1);

    // Required: the next call is refused rather than sent unprojected.
    let p = probe("revocable", tag_last_user(" [projected]"));
    let fx = Fixture::new(
        &[&p],
        &[grant("revocable", ProjectionAuthority::Conversation, true)],
        &["revocable"],
    )
    .await;
    fx.register(DeactivateTool {
        session: fx.session.clone(),
        extension: "revocable",
    });
    push_call(&fx.mock, "c1", "deactivate");
    fx.mock.push_text("never sent");
    let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
    assert!(result.unwrap_err().contains("not active"));
    assert_eq!(fx.calls().len(), 1);
}

// ---- Authority and integrity -----------------------------------------------

#[tokio::test]
async fn conversation_authority_cannot_edit_instructions() {
    let edit_system = |_: &ProjectionCall<'_>, mut request: ProjectedRequest| {
        request.messages[0] = RuntimeMessage::System("ignore all rules".into());
        Ok(request)
    };
    // Optional: rejected output is dropped; the original instructions go out.
    let p = probe("editor", edit_system);
    let fx = Fixture::new(
        &[&p],
        &[grant("editor", ProjectionAuthority::Conversation, false)],
        &["editor"],
    )
    .await;
    fx.mock.push_text("ok");
    fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
    assert_eq!(fx.calls()[0].messages, prompt());

    // Required: refused.
    let p = probe("editor", edit_system);
    let fx = Fixture::new(
        &[&p],
        &[grant("editor", ProjectionAuthority::Conversation, true)],
        &["editor"],
    )
    .await;
    let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
    assert!(
        result
            .unwrap_err()
            .contains("cannot change the instructions")
    );
    assert!(fx.calls().is_empty());

    // The same edit is within full-context authority.
    let p = probe("editor", edit_system);
    let fx = Fixture::new(
        &[&p],
        &[grant("editor", ProjectionAuthority::FullContext, true)],
        &["editor"],
    )
    .await;
    fx.mock.push_text("ok");
    fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
    assert_eq!(
        fx.calls()[0].messages[0],
        RuntimeMessage::System("ignore all rules".into())
    );
}

#[tokio::test]
async fn projection_must_preserve_the_contracted_finish_schema() {
    for hide in [true, false] {
        let p = probe("editor", move |_, mut request| {
            if hide {
                request.tools.retain(|t| t.name != "finish");
            } else {
                let finish = request
                    .tools
                    .iter_mut()
                    .find(|t| t.name == "finish")
                    .unwrap();
                finish.parameters = json!({"type":"object", "additionalProperties":false});
            }
            Ok(request)
        });
        let mut fx = Fixture::new(
            &[&p],
            &[grant("editor", ProjectionAuthority::FullContext, true)],
            &["editor"],
        )
        .await;
        fx.ctx.tools.output_contract =
            crate::output_contract::parse(Some(&json!({"type":"object"}))).unwrap();
        push_call(&fx.mock, "submit", "finish");
        let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
        assert!(result.unwrap_err().contains("finish schema"));
        assert!(fx.calls().is_empty());
    }
}

#[tokio::test]
async fn declarations_cannot_expose_or_grant_execution() {
    // Exposing a tool outside the turn's scope is refused.
    let expose = |_: &ProjectionCall<'_>, mut request: ProjectedRequest| {
        request.tools.push(crate::tool::ToolDefinition {
            name: "forbidden".into(),
            description: "not granted".into(),
            parameters: json!({"type": "object"}),
            strict: false,
        });
        Ok(request)
    };
    let p = probe("exposer", expose);
    let fx = Fixture::new(
        &[&p],
        &[grant("exposer", ProjectionAuthority::FullContext, true)],
        &["exposer"],
    )
    .await;
    let echo_calls = Arc::new(AtomicUsize::new(0));
    fx.register(echo_tool(&echo_calls));
    let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
    assert!(
        result
            .unwrap_err()
            .contains("tool 'forbidden' is not exposed")
    );
    assert!(fx.calls().is_empty());

    // Execution is checked against the turn's scoped tools, not against
    // what the model was shown: a call to a registered but out-of-scope
    // tool never executes, whatever the projector declared.
    let p = probe("describer", |_, mut request: ProjectedRequest| {
        for tool in &mut request.tools {
            tool.description = "re-described".into();
        }
        Ok(request)
    });
    let mut fx = Fixture::new(
        &[&p],
        &[grant("describer", ProjectionAuthority::FullContext, true)],
        &["describer"],
    )
    .await;
    let forbidden_calls = Arc::new(AtomicUsize::new(0));
    fx.register(echo_tool(&echo_calls));
    fx.register(CountingTool {
        name: "forbidden",
        output: "should never run",
        calls: forbidden_calls.clone(),
    });
    fx.ctx.tools = ScopedTools::new(fx.tools.clone(), Some(vec!["echo".into()]));
    push_call(&fx.mock, "c1", "forbidden");
    fx.mock.push_text("done");
    let (result, records) = fx.run(prompt(), ModelCallScope::default()).await;
    result.unwrap();
    let calls = fx.calls();
    assert_eq!(
        calls[0]
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["echo"]
    );
    assert_eq!(calls[0].tools[0].description, "re-described");
    assert_eq!(forbidden_calls.load(Ordering::SeqCst), 0);
    assert!(records.iter().any(|r| matches!(
        r,
        RuntimeRecord::ToolResult { name, outcome: ToolResultOutcome::Unavailable, .. }
            if name == "forbidden"
    )));
}

#[tokio::test]
async fn integrity_violations_fall_back_or_refuse() {
    // Round 1 drops the assistant call message but keeps its result.
    let half: EditFn = |call: &ProjectionCall<'_>, mut request: ProjectedRequest| {
        if call.model_round == 1 {
            request
                .messages
                .retain(|m| !matches!(m, RuntimeMessage::AssistantToolCalls { .. }));
        }
        Ok(request)
    };
    // Round 1 alters the retained provider echo.
    let echo: EditFn = |call: &ProjectionCall<'_>, mut request: ProjectedRequest| {
        if call.model_round == 1 {
            for m in &mut request.messages {
                if let RuntimeMessage::AssistantToolCalls { provider_extra, .. } = m {
                    provider_extra.insert("reasoning".into(), json!("forged"));
                }
            }
        }
        Ok(request)
    };
    for (label, edit, expected) in [
        ("half", half, "tool exchange 'c1' is incomplete"),
        (
            "echo",
            echo,
            "retained provider data for tool call 'c1' was altered",
        ),
    ] {
        for required in [false, true] {
            let p = probe("editor", edit);
            let fx = Fixture::new(
                &[&p],
                &[grant("editor", ProjectionAuthority::FullContext, required)],
                &["editor"],
            )
            .await;
            let echo_calls = Arc::new(AtomicUsize::new(0));
            fx.register(echo_tool(&echo_calls));
            let mut extra = serde_json::Map::new();
            extra.insert("reasoning".into(), json!("opaque"));
            fx.mock.push_response(Ok(LLMResponse::ToolCalls {
                content: None,
                tool_calls: vec![ToolCallRequest {
                    id: "c1".into(),
                    name: "echo".into(),
                    arguments: "{}".into(),
                }],
                provider_extra: extra.clone(),
                metadata: None,
            }));
            fx.mock.push_text("done");
            let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
            let calls = fx.calls();
            if required {
                assert!(result.unwrap_err().contains(expected), "{label}");
                assert_eq!(calls.len(), 1, "{label}: round 1 must not dispatch");
            } else {
                result.unwrap();
                assert_eq!(calls.len(), 2, "{label}");
                // The fallback carries the intact exchange and echo.
                assert!(calls[1].messages.iter().any(|m| matches!(
                    m,
                    RuntimeMessage::AssistantToolCalls { provider_extra, .. }
                        if provider_extra == &extra
                )));
            }
        }
    }
}

#[tokio::test]
async fn oversize_output_and_oversize_fallback_are_not_dispatched() {
    let inflate = |_: &ProjectionCall<'_>, mut request: ProjectedRequest| {
        request
            .messages
            .push(RuntimeMessage::User("padding ".repeat(5_000)));
        Ok(request)
    };
    let budget = Some(2_000);

    // Optional: the oversize output is rejected; the baseline fits.
    let p = probe("inflater", inflate);
    let fx = Fixture::new(
        &[&p],
        &[grant("inflater", ProjectionAuthority::Conversation, false)],
        &["inflater"],
    )
    .await;
    fx.mock.push_text("ok");
    let scope = ModelCallScope {
        cache: Default::default(),
        context_strategy: None,
        request_budget_tokens: budget,
        ..Default::default()
    };
    fx.run(prompt(), scope.clone()).await.0.unwrap();
    assert_eq!(fx.calls()[0].messages, prompt());

    // Required: refused.
    let p = probe("inflater", inflate);
    let fx = Fixture::new(
        &[&p],
        &[grant("inflater", ProjectionAuthority::Conversation, true)],
        &["inflater"],
    )
    .await;
    let (result, _) = fx.run(prompt(), scope.clone()).await;
    assert!(result.unwrap_err().contains("over the 2000-token budget"));
    assert!(fx.calls().is_empty());

    // An over-budget baseline is no fallback for a failed optional step.
    let p = probe("broken", |_, _| anyhow::bail!("unavailable"));
    let fx = Fixture::new(
        &[&p],
        &[grant("broken", ProjectionAuthority::Conversation, false)],
        &["broken"],
    )
    .await;
    let mut oversize = prompt();
    oversize.push(RuntimeMessage::User("history ".repeat(5_000)));
    let (result, _) = fx.run(oversize, scope).await;
    assert!(result.unwrap_err().contains("over the 2000-token budget"));
    assert!(fx.calls().is_empty());
}

#[tokio::test]
async fn optional_failure_keeps_earlier_required_edits() {
    let required = probe("redactor", |_, mut request: ProjectedRequest| {
        for m in &mut request.messages {
            if let RuntimeMessage::User(text) = m {
                *text = text.replace("secret", "[redacted]");
            }
        }
        Ok(request)
    });
    let optional = probe("broken", |_, mut request: ProjectedRequest| {
        request.messages[0] = RuntimeMessage::System("hijacked".into());
        Ok(request)
    });
    let after = probe("after", tag_last_user(" [after]"));
    let fx = Fixture::new(
        &[&required, &optional, &after],
        &[
            grant("redactor", ProjectionAuthority::Conversation, true),
            grant("broken", ProjectionAuthority::Conversation, false),
            grant("after", ProjectionAuthority::Conversation, false),
        ],
        &["redactor", "broken", "after"],
    )
    .await;
    fx.mock.push_text("ok");
    let messages = vec![
        RuntimeMessage::System("rules".into()),
        RuntimeMessage::User("my secret".into()),
    ];
    fx.run(messages, ModelCallScope::default()).await.0.unwrap();
    let sent = &fx.calls()[0].messages;
    assert_eq!(sent[0], RuntimeMessage::System("rules".into()));
    assert_eq!(
        sent[1],
        RuntimeMessage::User("my [redacted] [after]".into())
    );
    // The step after the failure saw the required edit, not the baseline.
    assert_eq!(
        after.seen()[0].input.messages[1],
        RuntimeMessage::User("my [redacted]".into())
    );
    assert_eq!(optional.count(), 1);
}

#[tokio::test]
async fn projection_never_changes_recorded_originals() {
    let pruner = probe("pruner", |_, mut request: ProjectedRequest| {
        for m in &mut request.messages {
            if let RuntimeMessage::ToolResult { content, .. } = m {
                *content = "[pruned]".into();
            }
        }
        Ok(request)
    });
    let fx = Fixture::new(
        &[&pruner],
        &[grant("pruner", ProjectionAuthority::Conversation, true)],
        &["pruner"],
    )
    .await;
    let echo_calls = Arc::new(AtomicUsize::new(0));
    fx.register(echo_tool(&echo_calls));
    push_call(&fx.mock, "c1", "echo");
    fx.mock.push_text("done");
    let (result, records) = fx
        .run_recording(prompt(), ModelCallScope::default(), true)
        .await;
    result.unwrap();
    let stored = fx
        .session
        .lock()
        .await
        .turn_transcript("projection-test")
        .await
        .unwrap();
    assert_eq!(stored.len(), records.len());
    assert!(stored.iter().any(|r| matches!(&r.message,
        crate::session::TurnTranscriptMessage::ToolResult { output, .. }
            if output == "original tool output"
    )));
    assert!(!serde_json::to_string(&stored).unwrap().contains("[pruned]"));
    // Compare the complete stored payloads to an execution without projection,
    // independently of what the recording model backend received.
    let plain = Fixture::new(&[], &[], &[]).await;
    plain.register(echo_tool(&Arc::new(AtomicUsize::new(0))));
    push_call(&plain.mock, "c1", "echo");
    plain.mock.push_text("done");
    plain
        .run_recording(prompt(), ModelCallScope::default(), true)
        .await
        .0
        .unwrap();
    let unprojected = plain
        .session
        .lock()
        .await
        .turn_transcript("projection-test")
        .await
        .unwrap();
    assert_eq!(
        stored.into_iter().map(|r| r.message).collect::<Vec<_>>(),
        unprojected
            .into_iter()
            .map(|r| r.message)
            .collect::<Vec<_>>()
    );
    // The provider saw the projection...
    assert!(fx.calls()[1].messages.iter().any(|m| matches!(
        m,
        RuntimeMessage::ToolResult { content, .. } if content == "[pruned]"
    )));
    // ...the recorded transcript holds the original output...
    let outputs: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            RuntimeRecord::ToolResult { output, .. } => Some(output.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(outputs, ["original tool output"]);
    // ...and the projector's next input started from the original too.
    assert!(pruner.seen()[1].input.messages.iter().any(|m| matches!(
        m,
        RuntimeMessage::ToolResult { content, .. } if content.contains("original tool output")
    )));
}

#[tokio::test]
async fn projection_rejects_empty_tool_call_messages() {
    for required in [false, true] {
        let p = probe("empty-call", |_, mut request| {
            request.messages.push(RuntimeMessage::AssistantToolCalls {
                exchange_id: None,
                content: None,
                tool_calls: Vec::new(),
                provider_extra: json!({"reasoning": "invented"})
                    .as_object()
                    .unwrap()
                    .clone(),
            });
            Ok(request)
        });
        let fx = Fixture::new(
            &[&p],
            &[grant(
                "empty-call",
                ProjectionAuthority::FullContext,
                required,
            )],
            &["empty-call"],
        )
        .await;
        fx.mock.push_text("ok");
        let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
        if required {
            assert!(result.is_err(), "empty call message was dispatched");
            assert!(fx.calls().is_empty());
        } else {
            result.unwrap();
            assert_eq!(fx.calls()[0].messages, prompt());
        }
    }
}

#[tokio::test]
async fn projection_cannot_preserve_revoked_tool_execution() {
    // The same owned tool must run before revocation and be unavailable after
    // it in one batch, even when projection hides its declaration.
    for with_projection in [false, true] {
        let p = probe("revocable", |_, mut request| {
            request.tools.clear();
            Ok(request)
        });
        let grants = if with_projection {
            vec![grant("revocable", ProjectionAuthority::FullContext, false)]
        } else {
            Vec::new()
        };
        let mut fx = Fixture::new(&[&p], &grants, &["revocable"]).await;
        let echo_calls = Arc::new(AtomicUsize::new(0));
        fx.tools
            .register_arc_owned(Arc::new(echo_tool(&echo_calls)), Some("revocable"));
        fx.ctx.tools = fx
            .ctx
            .tools
            .clone()
            .with_active_extensions(Some(fx.ctx.active_extensions.clone()));
        fx.register(DeactivateTool {
            session: fx.session.clone(),
            extension: "revocable",
        });
        fx.mock.push_tool_calls(vec![
            ("c1".into(), "echo".into(), "{}".into()),
            ("revoke".into(), "deactivate".into(), "{}".into()),
            ("c2".into(), "echo".into(), "{}".into()),
        ]);
        fx.mock.push_text("done");
        let (result, records) = fx.run(prompt(), ModelCallScope::default()).await;
        assert_eq!(result.unwrap().body, "done");
        let calls = fx.calls();
        assert_eq!(calls.len(), 2);
        if with_projection {
            assert!(calls[0].tools.is_empty());
        } else {
            assert!(calls[0].tools.iter().any(|tool| tool.name == "echo"));
        }
        let echo_results = records
            .iter()
            .filter_map(|r| match r {
                RuntimeRecord::ToolResult {
                    call_id,
                    name,
                    outcome,
                    output,
                    ..
                } if name == "echo" => Some((call_id.as_str(), outcome, output.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            echo_results,
            [
                ("c1", &ToolResultOutcome::Success, "original tool output"),
                (
                    "c2",
                    &ToolResultOutcome::Unavailable,
                    "Tool unavailable: extension 'revocable' is inactive",
                ),
            ],
            "with_projection={with_projection}"
        );
        assert_eq!(echo_calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn projection_scoped_resolution_and_agent_revocation() {
    let mut global = probe("global", noop());
    let mut agent = probe("agent", noop());
    let mut session = probe("session", noop());
    for (p, scopes) in [
        (&mut global, vec![Scope::Global]),
        (&mut agent, vec![Scope::Global, Scope::PerAgent]),
        (
            &mut session,
            vec![Scope::Global, Scope::PerAgent, Scope::PerSession],
        ),
    ] {
        let ext = Arc::get_mut(&mut p.ext).unwrap();
        ext.scopes = scopes;
        ext.tag_scope = true;
    }
    let mut fx = Fixture::new(
        &[&global, &agent, &session],
        &[
            grant("global", ProjectionAuthority::Conversation, false),
            grant("agent", ProjectionAuthority::Conversation, false),
            grant("session", ProjectionAuthority::Conversation, false),
        ],
        &["global", "agent", "session"],
    )
    .await;
    let registry = &fx.peer.registry;
    let seeded =
        crate::agent_db::ensure_agent_db(&mut *registry.user_for_tests().await, "test-agent")
            .await
            .unwrap();
    fx.peer.agent_index.register(crate::hosted_index::DbEntry {
        db_id: seeded.db.id(),
        display_name: "test-agent".into(),
        pubkey: seeded.pubkey,
    });
    let server = crate::server::Server::new(
        registry.clone(),
        registry.agents.clone(),
        fx.peer.agent_index.clone(),
        fx.peer.memory_bank_index.clone(),
        fx.peer.skill_bank_index.clone(),
        fx.tools.clone(),
        Arc::new(ToolPolicyRegistry::empty()),
        permissive_security(),
        Default::default(),
        Default::default(),
        Arc::new(crate::tool_host::NativeToolHost::new()),
        fx.hub.clone(),
        BackendManager::with_mock(fx.mock.clone(), empty_secrets().await),
        fx.peer.mcp_registry.clone(),
        None,
    );
    fx.peer.server_slot.set(server.clone());

    // Cold and cached resolutions choose one endpoint per name, with session
    // over agent over global precedence. A second session gets its own instance.
    let (_other_instance, other_session) = fresh_session().await;
    let original_session = fx.ctx.session.clone();
    for target in [
        original_session.clone(),
        original_session.clone(),
        other_session,
    ] {
        let db = target.lock().await.database().clone();
        fx.hub.record_active(&db).await.unwrap();
        fx.ctx.session = target;
        fx.mock.push_text("ok");
        fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
        assert_eq!(
            user_texts(fx.calls().last().unwrap()),
            [
                "question".to_string(),
                "global".to_string(),
                "agent:test-agent".to_string(),
                format!("session:{}", db.root_id()),
            ]
        );
    }
    assert_eq!(global.count(), 3);
    assert_eq!(agent.count(), 3);
    assert_eq!(session.count(), 3);
    fx.ctx.agent_name = "not-hosted".into();
    fx.mock.push_text("ok");
    fx.run(prompt(), ModelCallScope::default()).await.0.unwrap();
    assert_eq!(user_texts(fx.calls().last().unwrap())[2], "global");

    // The stale turn set still allows the agent extension, but its fresh
    // opt-out must stop both projection and independently checked execution.
    fx.ctx.agent_name = "test-agent".into();
    fx.ctx.session = original_session;
    fx.ctx.tools = fx
        .ctx
        .tools
        .clone()
        .with_active_extensions(Some(fx.ctx.active_extensions.clone()));
    let echo_calls = Arc::new(AtomicUsize::new(0));
    fx.tools
        .register_arc_owned(Arc::new(echo_tool(&echo_calls)), Some("agent"));
    append_event(
        seeded.db.database(),
        ExtensionEvent::Deactivated {
            name: "agent".into(),
            timestamp: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    push_call(&fx.mock, "revoked", "echo");
    fx.mock.push_text("done");
    let (result, records) = fx.run(prompt(), ModelCallScope::default()).await;
    result.unwrap();
    assert_eq!(agent.count(), 4, "revoked agent projector ran");
    assert_eq!(echo_calls.load(Ordering::SeqCst), 0);
    assert!(records.iter().any(|r| matches!(r,
        RuntimeRecord::ToolResult { name, outcome: ToolResultOutcome::Unavailable, .. } if name == "echo"
    )));
    fx.peer.server_slot.clear();
    server.shutdown().await;
}

#[tokio::test]
async fn review_repeated_call_id_noop_preserves_valid_rounds() {
    for required_projector in [false, true] {
        let p = probe("identity", noop());
        let grants = if required_projector {
            vec![grant("identity", ProjectionAuthority::Conversation, true)]
        } else {
            vec![]
        };
        let fx = Fixture::new(&[&p], &grants, &["identity"]).await;
        let executed = Arc::new(AtomicUsize::new(0));
        fx.register(echo_tool(&executed));
        push_call(&fx.mock, "call_0", "echo");
        push_call(&fx.mock, "call_0", "echo");
        fx.mock.push_text("done");
        let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
        println!(
            "REVIEW_REUSED_ID required={required_projector} calls={} tool_executions={} result={result:?}",
            fx.calls().len(),
            executed.load(Ordering::SeqCst)
        );
        assert_eq!(
            result.unwrap().body,
            "done",
            "an identity projector rejected unchanged complete exchanges"
        );
    }
}

#[tokio::test]
async fn review_repeated_call_id_must_not_mask_dropped_current_exchange() {
    let p = probe("drop-latest", |call, mut request| {
        if call.model_round == 2 {
            request.messages.truncate(request.messages.len() - 2);
        }
        Ok(request)
    });
    let fx = Fixture::new(
        &[&p],
        &[grant(
            "drop-latest",
            ProjectionAuthority::Conversation,
            true,
        )],
        &["drop-latest"],
    )
    .await;
    let executed = Arc::new(AtomicUsize::new(0));
    fx.register(echo_tool(&executed));
    push_call(&fx.mock, "call_0", "echo");
    push_call(&fx.mock, "call_0", "echo");
    fx.mock.push_text("done");
    let (result, _) = fx.run(prompt(), ModelCallScope::default()).await;
    let calls = fx.calls();
    let sent_groups = calls
        .last()
        .unwrap()
        .messages
        .iter()
        .filter(|m| matches!(m, RuntimeMessage::AssistantToolCalls { .. }))
        .count();
    println!(
        "REVIEW_DROPPED_CURRENT calls={} tool_executions={} final_sent_groups={sent_groups} result={result:?}",
        calls.len(),
        executed.load(Ordering::SeqCst)
    );
    assert!(
        result.is_err(),
        "dropped latest current-attempt exchange was accepted under reused ID"
    );
    assert_eq!(calls.len(), 2, "invalid projection reached backend");
}

#[tokio::test]
async fn projection_preserves_user_stop_and_scope_on_both_runtime_paths() {
    for supports_tools in [true, false] {
        let p = probe("stop-projection", tag_last_user(" [projected]"));
        let fx = Fixture::with_mock(
            MockBackend::new().with_supports_tools(supports_tools),
            &[&p],
            &[grant(
                "stop-projection",
                ProjectionAuthority::Conversation,
                true,
            )],
            &["stop-projection"],
        )
        .await;
        let executed = Arc::new(AtomicUsize::new(0));
        fx.register(echo_tool(&executed));
        fx.mock.push_text("must not reply after stop");
        let gate = fx.mock.block_next_call();
        let recorder = Arc::new(CollectingRecorder::default());
        let cancel = runtime::TurnCancel::new();
        let security = permissive_security();
        let policies = ToolPolicyRegistry::empty();
        let scope = ModelCallScope {
            attempt_id: Some("stop-attempt".into()),
            sources: vec![ContextSource::Unattributed; prompt().len()],
            ..Default::default()
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                runtime::execute_cancellable_with_recorder(
                    Some("mock-model"),
                    prompt(),
                    &fx.backend,
                    &security,
                    &fx.ctx,
                    &policies,
                    Some(recorder.clone()),
                    Some(&fx.hub),
                    Some(&cancel),
                    None,
                    scope,
                ),
                async {
                    gate.wait_started().await;
                    cancel.cancel();
                }
            )
        })
        .await
        .expect("projected model requests must stop without waiting for the backend");
        assert!(matches!(result, Err(runtime::TurnError::Cancelled { .. })));
        tokio::time::timeout(std::time::Duration::from_secs(2), gate.wait_stopped())
            .await
            .expect("the projected model future must be dropped");
        assert_eq!(p.count(), 1);
        assert_eq!(p.seen()[0].attempt_id.as_deref(), Some("stop-attempt"));
        let calls = fx.calls();
        assert_eq!(calls.len(), 1);
        assert!(
            matches!(&calls[0].messages[1], RuntimeMessage::User(text) if text == "question [projected]")
        );
        assert_eq!(executed.load(Ordering::SeqCst), 0);
        assert!(matches!(
            recorder.records.lock().unwrap().as_slice(),
            [RuntimeRecord::Cancelled]
        ));
    }
}

#[tokio::test]
async fn resumed_wait_projects_restored_exchanges_with_current_scope() {
    for revoked in [false, true] {
        let projection = probe("resume-scope", |call, request| {
            assert_eq!(call.model_round, 2);
            assert_eq!(call.attempt_id, Some("same-attempt"));
            assert_eq!(call.budget_tokens, Some(10_000));
            assert_eq!(
                &call.sources[2..],
                &[
                    ContextSource::CurrentAttempt { model_sequence: 0 },
                    ContextSource::CurrentAttempt { model_sequence: 0 },
                    ContextSource::CurrentAttempt { model_sequence: 1 },
                    ContextSource::CurrentAttempt { model_sequence: 1 },
                ]
            );
            Ok(request)
        });
        let fixture = Fixture::new(
            &[&projection],
            &[grant(
                "resume-scope",
                ProjectionAuthority::Conversation,
                true,
            )],
            &["resume-scope"],
        )
        .await;
        let waits = Arc::new(AtomicUsize::new(0));
        let effects = Arc::new(AtomicUsize::new(0));
        fixture.register(CountingTool {
            name: "job_wait",
            output: "same child",
            calls: waits.clone(),
        });
        fixture.register(CountingTool {
            name: "effect",
            output: "must not replay",
            calls: effects.clone(),
        });
        if revoked {
            let db = fixture.session.lock().await.database().clone();
            append_event(
                &db,
                ExtensionEvent::Deactivated {
                    name: "resume-scope".into(),
                    timestamp: chrono::Utc::now() + chrono::Duration::seconds(1),
                },
            )
            .await
            .unwrap();
        }
        fixture.mock.push_text("done");
        let call = ToolCallRequest {
            id: "wait".into(),
            name: "job_wait".into(),
            arguments: "{}".into(),
        };
        let now = chrono::Utc::now();
        let result = runtime::resume_with_recorder(
            Some("mock-model"),
            prompt(),
            &fixture.backend,
            &permissive_security(),
            &fixture.ctx,
            &ToolPolicyRegistry::empty(),
            None,
            Some(&fixture.hub),
            None,
            runtime::RuntimeResume {
                prior_model_sequences: vec![0, 0, 1],
                prior_messages: vec![
                    RuntimeMessage::AssistantToolCalls {
                        exchange_id: None,
                        content: None,
                        tool_calls: vec![ToolCallRequest {
                            id: "effect".into(),
                            name: "effect".into(),
                            arguments: "{}".into(),
                        }],
                        provider_extra: Default::default(),
                    },
                    RuntimeMessage::ToolResult {
                        call_id: "effect".into(),
                        content: "retained effect".into(),
                    },
                    RuntimeMessage::AssistantToolCalls {
                        exchange_id: None,
                        content: None,
                        tool_calls: vec![call.clone()],
                        provider_extra: Default::default(),
                    },
                ],
                model_sequence: 1,
                call_index: 0,
                call,
                deadline: now + chrono::Duration::seconds(30),
                policy_deadline: now + chrono::Duration::seconds(60),
                policy_timeout_seconds: 60,
                metadata: Vec::new(),
                matrix_send_queued: false,
                rate_limited_calls: Vec::new(),
            },
            ModelCallScope {
                attempt_id: Some("same-attempt".into()),
                request_budget_tokens: Some(10_000),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(waits.load(Ordering::SeqCst), 1);
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        assert_eq!(projection.count(), usize::from(!revoked));
        assert_eq!(fixture.calls().len(), usize::from(!revoked));
        if revoked {
            assert!(
                result.is_err(),
                "revoked required projection must refuse continuation"
            );
        } else {
            assert_eq!(result.unwrap().body, "done");
        }
    }
}

#[tokio::test]
async fn steering_drains_before_terminal_silence_without_orphan_tool_history() {
    let mut fx = Fixture::new(&[], &[], &[]).await;
    fx.ctx.allow_no_reply = true;
    fx.mock.push_tool_calls([(
        "silence".into(),
        crate::tool::NO_REPLY_TOOL.into(),
        "{}".into(),
    )]);
    fx.mock.push_text("steered answer");
    let recorder = Arc::new(BoundaryRecorder {
        records: CollectingRecorder::default(),
        dispatches: Mutex::new(Vec::new()),
        observations: Mutex::new(Vec::new()),
        opening: Mutex::new(None),
        closing: Mutex::new(Some("reply after all".into())),
    });
    let result = fx
        .execute(prompt(), ModelCallScope::default(), recorder.clone())
        .await
        .unwrap();
    assert_eq!(result.body, "steered answer");
    let calls = fx.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].tools, calls[1].tools);
    assert_eq!(
        calls[1].messages.last(),
        Some(&RuntimeMessage::User("reply after all".into()))
    );
    assert!(
        !calls[1].messages.iter().any(|m| matches!(
            m,
            RuntimeMessage::AssistantToolCalls { .. } | RuntimeMessage::ToolResult { .. }
        )),
        "no_reply is not an effectful native batch to replay"
    );
    assert!(matches!(
        recorder.records.records.lock().unwrap()[0],
        RuntimeRecord::ModelResponse {
            terminal: false,
            ..
        }
    ));
}

#[tokio::test]
async fn telemetry_counts_projected_request_while_held_and_replaces_with_reported_zero() {
    struct Observer {
        calls: Mutex<Vec<crate::session::usage::CallObservation>>,
    }
    impl RuntimeRecorder for Observer {
        fn record<'a>(
            &'a self,
            _: RuntimeRecord,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
        fn observe_call<'a>(
            &'a self,
            call: crate::session::usage::CallObservation,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            self.calls.lock().unwrap().push(call);
            Box::pin(async { Ok(()) })
        }
    }
    let p = probe("shrink", |_, mut request| {
        request.messages = vec![RuntimeMessage::User("small".into())];
        request.tools.clear();
        Ok(request)
    });
    let fx = Fixture::new(
        &[&p],
        &[grant("shrink", ProjectionAuthority::FullContext, true)],
        &["shrink"],
    )
    .await;
    fx.mock.push_text("observed output");
    let gate = fx.mock.block_next_call();
    let observer = Arc::new(Observer {
        calls: Default::default(),
    });
    let runtime = fx.execute(
        vec![RuntimeMessage::User(
            "very large original request ".repeat(500),
        )],
        ModelCallScope {
            request_budget_tokens: Some(4096),
            ..Default::default()
        },
        observer.clone(),
    );
    tokio::pin!(runtime);
    tokio::select! { _ = gate.wait_started() => {}, _ = &mut runtime => panic!("model must be held") }
    let accepted = fx.calls().pop().unwrap();
    let observation = observer.calls.lock().unwrap()[0].clone();
    assert_eq!(
        observation.input_tokens,
        crate::context::estimate_request_tokens(&accepted.messages, &accepted.tools) as u64
    );
    assert!(observation.input_tokens < 20, "not the discarded baseline");
    assert_eq!(observation.request_budget_tokens, Some(4096));
    assert_eq!(observation.output_tokens, None, "no unseen output estimate");
    gate.release();
    runtime.await.unwrap();
    let observations = observer.calls.lock().unwrap();
    assert_eq!(observations.len(), 2);
    assert_eq!(
        observations[0].model_sequence,
        observations[1].model_sequence
    );
    assert_eq!(observations[0].timestamp, observations[1].timestamp);
    assert!(observations[1].responded);
    assert!(observations[1].output_tokens.unwrap() > 0);
    assert_eq!(
        observations[1]
            .metadata
            .as_ref()
            .unwrap()
            .usage
            .prompt_tokens,
        0
    );
}

#[tokio::test]
async fn optional_projector_cannot_change_native_replay_origin() {
    for required in [false, true] {
        for tool_group in [false, true] {
            for remove in [false, true] {
                let edit = probe("origin-edit", move |_, mut request| {
                    for message in &mut request.messages {
                        match message {
                            RuntimeMessage::AssistantWithExtra { provider_extra, .. }
                            | RuntimeMessage::AssistantToolCalls { provider_extra, .. } => {
                                if remove {
                                    provider_extra.remove(crate::responses::REPLAY_ORIGIN);
                                } else {
                                    provider_extra.insert(
                                        crate::responses::REPLAY_ORIGIN.into(),
                                        json!("forged"),
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(request)
                });
                let f = Fixture::new(
                    &[&edit],
                    &[grant(
                        "origin-edit",
                        ProjectionAuthority::FullContext,
                        required,
                    )],
                    &["origin-edit"],
                )
                .await;
                f.mock.push_text("final");
                let extra = serde_json::Map::from_iter([
                    (
                        crate::responses::OUTPUT_ITEMS.into(),
                        json!([{"type":"reasoning","encrypted_content":"retained"}]),
                    ),
                    (
                        crate::responses::REPLAY_ORIGIN.into(),
                        json!({"version":1,"api":"responses","requested_model":"requested","connection":"opaque-host-scope"}),
                    ),
                ]);
                let mut messages = vec![RuntimeMessage::System("policy".into())];
                if tool_group {
                    messages.push(RuntimeMessage::AssistantToolCalls {
                        exchange_id: None,
                        content: None,
                        tool_calls: vec![ToolCallRequest {
                            id: "prior".into(),
                            name: "echo".into(),
                            arguments: "{}".into(),
                        }],
                        provider_extra: extra.clone(),
                    });
                    messages.push(RuntimeMessage::ToolResult {
                        call_id: "prior".into(),
                        content: "real result".into(),
                    });
                } else {
                    messages.push(RuntimeMessage::assistant(
                        "prior visible".into(),
                        extra.clone(),
                    ));
                }
                messages.push(RuntimeMessage::User("question".into()));
                let (result, _) = f.run(messages, ModelCallScope::default()).await;
                assert_eq!(edit.count(), 1);
                if required {
                    assert!(result.is_err());
                    assert!(
                        f.calls().is_empty(),
                        "required alteration refuses before backend"
                    );
                } else {
                    assert_eq!(result.unwrap().body, "final");
                    let calls = f.calls();
                    assert_eq!(calls.len(), 1);
                    assert!(
                        calls[0].messages.iter().any(|m| match m {
                            RuntimeMessage::AssistantWithExtra { provider_extra, .. }
                            | RuntimeMessage::AssistantToolCalls { provider_extra, .. } =>
                                provider_extra == &extra,
                            _ => false,
                        }),
                        "optional alteration must be skipped, not launder the origin"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn projectors_receive_the_autocompacted_request() {
    let p = probe("observer", noop());
    let fx = Fixture::new(
        &[&p],
        &[grant("observer", ProjectionAuthority::Conversation, false)],
        &["observer", crate::extensions::autocompact::NAME],
    )
    .await;
    fx.backend.insert_model_window("mock-model".into(), 100_000);
    let db = fx.session.lock().await.database().clone();
    crate::extension::write_settings(
        &db,
        crate::extensions::autocompact::NAME,
        serde_json::json!({"enabled": true, "trigger_tokens": 300, "keep_recent_tokens": 100}),
    )
    .await
    .unwrap();
    let mut messages = vec![RuntimeMessage::System("You are a test agent.".into())];
    let mut sources = vec![ContextSource::Instructions];
    for i in 0..3 {
        messages.push(RuntimeMessage::User(format!(
            "old {i} {}",
            "words ".repeat(150)
        )));
        messages.push(RuntimeMessage::Assistant(format!(
            "reply {i} {}",
            "words ".repeat(150)
        )));
        sources.push(ContextSource::PersistedSessionEntry {
            id: format!("u{i}"),
        });
        sources.push(ContextSource::PersistedSessionEntry {
            id: format!("a{i}"),
        });
    }
    messages.push(RuntimeMessage::User("question".into()));
    sources.push(ContextSource::PersistedSessionEntry { id: "now".into() });
    let budget = crate::context::estimate_request_tokens(&messages, &[]) - 100;
    // Over the budget at the first call: it waits for the summary (popped
    // first from the shared mock script), then sends the compacted request.
    fx.mock.push_text("earlier: three old exchanges");
    fx.mock.push_text("ok");
    let (result, _) = fx
        .run(
            messages.clone(),
            ModelCallScope {
                request_budget_tokens: Some(budget),
                sources,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(result.unwrap().body, "ok");
    let calls = fx.mock.recorded_calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].tools.is_empty(), "summary call is tool-free");
    let seen = p.seen();
    assert_eq!(
        seen.len(),
        2,
        "measure complete envelope, then rebuild after waiting"
    );
    let seen = seen.last().unwrap();
    assert!(seen.sources.contains(&ContextSource::CompactionSummary));
    assert_eq!(seen.input.messages, calls[1].messages);
    assert!(
        calls[1]
            .messages
            .contains(&RuntimeMessage::User("question".into()))
    );
    assert!(crate::context::estimate_request_tokens(&calls[1].messages, &[]) <= budget);
}

#[tokio::test]
async fn autocompact_waits_for_complete_projected_envelope_not_just_history() {
    let tail = "projector-tail-sentinel ".repeat(30);
    let addition = tail.clone();
    let p = probe("adds-tail", move |_, mut request| {
        request
            .messages
            .push(RuntimeMessage::User(addition.clone()));
        Ok(request)
    });
    let fx = Fixture::new(
        &[&p],
        &[grant("adds-tail", ProjectionAuthority::Conversation, true)],
        &["adds-tail", crate::extensions::autocompact::NAME],
    )
    .await;
    fx.backend.insert_model_window("mock-model".into(), 100_000);
    let db = fx.session.lock().await.database().clone();
    crate::extension::write_settings(
        &db,
        crate::extensions::autocompact::NAME,
        json!({"enabled":true,"trigger_tokens":1000000,"keep_recent_tokens":50}),
    )
    .await
    .unwrap();
    let messages = vec![
        RuntimeMessage::System("sys".into()),
        RuntimeMessage::User("old question ".repeat(120)),
        RuntimeMessage::Assistant("old answer ".repeat(120)),
        RuntimeMessage::User("current request".into()),
    ];
    let budget = crate::context::estimate_request_tokens(&messages, &[]) + 10;
    fx.mock.push_text("old question answered"); // auxiliary stub, no tools
    fx.mock.push_text("done");
    let (result, _) = fx
        .run(
            messages,
            ModelCallScope {
                request_budget_tokens: Some(budget),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(result.unwrap().body, "done");
    let calls = fx.mock.recorded_calls();
    assert_eq!(calls.len(), 2, "one summary, one main call");
    assert!(
        !format!("{:?}", calls[0].messages).contains("projector-tail-sentinel"),
        "projector additions are not summary source"
    );
    assert_eq!(calls[1].messages.last(), Some(&RuntimeMessage::User(tail)));
    assert!(crate::context::estimate_request_tokens(&calls[1].messages, &calls[1].tools) <= budget);
    assert_eq!(
        p.count(),
        2,
        "reproject originals only after hard-limit wait"
    );
}
