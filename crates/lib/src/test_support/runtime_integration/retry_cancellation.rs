use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use futures::poll;

use super::{EchoTool, empty_secrets, fresh_session, permissive_security, tool_context};
use crate::backends::BackendManager;
use crate::error::LlmError;
use crate::extension::handler::{HandlerFuture, HookHandlerAgentEnd};
use crate::extension::instance::InstantiateFuture;
use crate::extension::manifest::ExtensionManifest;
use crate::extension::{Extension, ExtensionInstance, HookKind, ScopeCtx};
use crate::runtime::{
    LLMResponse, ModelCallScope, ResponseMetadata, RuntimeMessage, RuntimeRecord, RuntimeRecorder,
    TokenUsage, TurnCancel, TurnError, execute_cancellable_with_recorder,
};
use crate::test_support::{MockBackend, context_hub};
use crate::tool::{ToolPolicyRegistry, ToolRegistry};

#[derive(Clone)]
struct StopProbe {
    events: Arc<Mutex<Vec<&'static str>>>,
    fail_record: bool,
}

struct StopProbeInstance(ExtensionManifest, StopProbe);

impl Extension for StopProbe {
    fn name(&self) -> &'static str {
        "retry_stop_probe"
    }

    fn supported_hooks(&self) -> &[HookKind] {
        &[HookKind::AgentEnd]
    }

    fn instantiate<'a>(&'a self, _: ScopeCtx<'a>) -> InstantiateFuture<'a> {
        Box::pin(async move {
            Ok(Arc::new(StopProbeInstance(self.manifest(), self.clone()))
                as Arc<dyn ExtensionInstance>)
        })
    }
}

impl ExtensionInstance for StopProbeInstance {
    fn manifest(&self) -> &ExtensionManifest {
        &self.0
    }

    fn agent_end_hook(&self) -> Option<Arc<dyn HookHandlerAgentEnd>> {
        Some(Arc::new(self.1.clone()))
    }
}

impl HookHandlerAgentEnd for StopProbe {
    fn on_agent_end(&self) -> HandlerFuture<'_, ()> {
        Box::pin(async move { self.events.lock().unwrap().push("agent_end") })
    }
}

impl RuntimeRecorder for StopProbe {
    fn record(&self, record: RuntimeRecord) -> HandlerFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if matches!(record, RuntimeRecord::Cancelled) {
                self.events.lock().unwrap().push("Cancelled");
                if self.fail_record {
                    return Err("cannot record stop".into());
                }
            }
            Ok(())
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum RetryCase {
    StopWhilePending,
    StopWhenReady,
    RecorderFails,
    RetrySucceeds,
}

async fn check_retry(supports_tools: bool, case: RetryCase) {
    let (_instance, session) = fresh_session().await;
    let registry = ToolRegistry::new();
    registry.register(EchoTool::new());
    let mut ctx = tool_context(session, Arc::new(registry));
    let probe = StopProbe {
        events: Arc::default(),
        fail_record: matches!(case, RetryCase::RecorderFails),
    };
    ctx.active_extensions.insert(probe.name().into());
    let mut hub = context_hub().await;
    hub.install_all(vec![Arc::new(probe.clone())])
        .await
        .unwrap();

    let mock = Arc::new(MockBackend::new().with_supports_tools(supports_tools));
    mock.push_err(LlmError::Timeout);
    mock.push_response(Ok(LLMResponse::Text {
        content: "reply after retry".into(),
        provider_extra: Default::default(),
        metadata: Some(ResponseMetadata {
            model: "mock-model".into(),
            usage: TokenUsage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                ..Default::default()
            },
            ..Default::default()
        }),
    }));
    let backend = BackendManager::with_mock(mock.clone(), empty_secrets().await);
    let cancel = TurnCancel::new();
    let security = permissive_security();
    let policies = ToolPolicyRegistry::empty();
    let mut turn = Box::pin(execute_cancellable_with_recorder(
        Some("mock-model"),
        vec![RuntimeMessage::User("go".into())],
        &backend,
        &security,
        &ctx,
        &policies,
        Some(Arc::new(probe.clone())),
        Some(&hub),
        Some(&cancel),
        None,
        ModelCallScope::default(),
    ));
    let label = format!("supports_tools={supports_tools}, {case:?}");
    tokio::task::yield_now().await;
    // The synchronous scripted failure leaves this poll parked in the retry sleep.
    assert!(poll!(&mut turn).is_pending(), "{label}: no backoff");
    let calls = mock.recorded_calls();
    assert_eq!(calls.len(), 1, "{label}: first dispatch");
    assert_eq!(calls[0].tools.is_empty(), !supports_tools, "{label}");

    if matches!(case, RetryCase::StopWhenReady | RetryCase::RetrySucceeds) {
        // Drive the paused clock past the one-second backoff without polling
        // the turn. When we do poll it, the retry and the stop can both run.
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let stopping = !matches!(case, RetryCase::RetrySucceeds);
    if stopping {
        assert!(cancel.cancel());
    }
    let Poll::Ready(result) = poll!(&mut turn) else {
        panic!("{label}: turn did not finish on the next poll");
    };
    assert_eq!(
        mock.recorded_calls().len(),
        if stopping { 1 } else { 2 },
        "{label}: dispatches after backoff"
    );
    let events = probe.events.lock().unwrap();
    match (case, result) {
        (RetryCase::RetrySucceeds, Ok(outcome)) => {
            assert_eq!(outcome.body, "reply after retry");
            let usage = outcome.metadata.unwrap().usage;
            assert_eq!(
                (
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.total_tokens
                ),
                (10, 5, 15)
            );
            assert_eq!(*events, ["agent_end"]);
        }
        (
            RetryCase::StopWhilePending | RetryCase::StopWhenReady,
            Err(TurnError::Cancelled { metadata }),
        ) => {
            assert!(metadata.is_none(), "{label}: the failed call has no usage");
            assert_eq!(*events, ["agent_end", "Cancelled"], "{label}");
        }
        (RetryCase::RecorderFails, Err(TurnError::Failed(error))) => {
            assert_eq!(error, "runtime persistence failed: cannot record stop");
            assert_eq!(*events, ["agent_end", "Cancelled"], "{label}");
        }
        (_, result) => panic!("{label}: unexpected result {:?}", result.map(|o| o.body)),
    }
}

#[tokio::test(start_paused = true)]
async fn retry_cancellation_wins_while_pending_and_when_ready() {
    for supports_tools in [true, false] {
        check_retry(supports_tools, RetryCase::StopWhilePending).await;
        check_retry(supports_tools, RetryCase::StopWhenReady).await;
    }
}

#[tokio::test(start_paused = true)]
async fn retry_cancellation_recording_error_fails_the_turn() {
    check_retry(true, RetryCase::RecorderFails).await;
}

#[tokio::test(start_paused = true)]
async fn retry_cancellation_control_retries_without_stop() {
    for supports_tools in [true, false] {
        check_retry(supports_tools, RetryCase::RetrySucceeds).await;
    }
}
