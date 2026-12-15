use super::*;
use crate::{
    backends::BackendManager,
    runtime::{self, ModelCallScope, RuntimeMessage, ToolCallRequest},
    session::{
        EntryType, SessionEntry, bind_conversational_transport, turn_recorder::TurnRecorderOptions,
        unbind_transport,
    },
    test_support::{MockBackend, empty_secrets, permissive_security, tool_context},
    tool::{ToolPolicyRegistry, ToolRegistry},
    types::ConversationId,
};
use eidetica::{
    Instance, NewAccount, PrivateKey,
    backend::database::{InMemory, Sqlite},
    sync::{Address, Sync, transports::http::HttpTransport},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Mutex;

const PASSWORD: &str = "fixture-only";

struct Fixture {
    admin: Database,
    requester: PrivateKey,
    fulfiller: PrivateKey,
    binding: Binding,
    journal: std::path::PathBuf,
}

impl Fixture {
    async fn new(dir: &Path, user: &mut AccountSession) -> Result<Self> {
        Self::with_operation(dir, user, "fixture", "read_marker").await
    }

    async fn with_operation(
        dir: &Path,
        user: &mut AccountSession,
        transport: &str,
        operation: &str,
    ) -> Result<Self> {
        let admin = allocate_root(user, &user.get_default_key()?).await?;
        let requester = PrivateKey::generate();
        let fulfiller = PrivateKey::generate();
        let journal = dir.join("provider-journal");
        let binding = Binding::provision(
            &journal,
            admin.root_id().clone(),
            Resource {
                transport: transport.into(),
                login: "provider-login".into(),
                channel: "one-resource".into(),
                operation: operation.into(),
            },
            requester.public_key(),
            fulfiller.public_key(),
        )?;
        if binding.permits_sequence() {
            bind_conversational_transport(
                &admin,
                transport,
                &binding.resource.login,
                &binding.resource.channel,
            )
            .await?;
        }
        Ok(Self {
            admin,
            requester,
            fulfiller,
            binding,
            journal,
        })
    }

    fn requester(&self) -> Database {
        self.admin.clone().with_key(self.requester.clone())
    }
    fn fulfiller(&self) -> Database {
        self.admin.clone().with_key(self.fulfiller.clone())
    }

    async fn pending(&self) -> Result<(WorkerCallSite, Snapshot)> {
        let db = self.requester();
        let mut session = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
        let request_id = session
            .add_entry(SessionEntry {
                sender: "operator".into(),
                content: "fixture input".into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await?;
        let attempt = session.start_turn_attempt(request_id.clone()).await?;
        let context = db.snapshot().await?;
        let site = WorkerCallSite {
            request_id,
            attempt_id: attempt.attempt_id,
            execution_id: (!self.binding.permits_sequence()).then(|| "exact-branch".into()),
            agent: "fixture".into(),
            model_sequence: 0,
            call_index: 0,
            call_id: "one-call".into(),
        };
        session
            .append_turn_transcript(
                TurnTranscriptRecord {
                    request_id: site.request_id.clone(),
                    attempt_id: site.attempt_id.clone(),
                    sequence: 0,
                    timestamp: Utc::now(),
                    identity: Some(TurnCallIdentity {
                        agent: site.agent.clone(),
                        requested_model: "no-model-transport".into(),
                        execution_id: site.execution_id.clone(),
                    }),
                    message: TurnTranscriptMessage::ModelResponse {
                        model_sequence: 0,
                        content: None,
                        terminal: false,
                        metadata: None,
                        provider_extra: Default::default(),
                        tool_calls: vec![ToolCallRequest {
                            id: site.call_id.clone(),
                            name: self.binding.resource.operation.clone(),
                            arguments: "{}".into(),
                        }],
                    },
                },
                Vec::new(),
            )
            .await?;
        Ok((site, context))
    }
}

async fn fulfill_fixture<F, Fut>(
    endpoint: &FixedCall,
    journal: &Path,
    effect: F,
) -> Result<Option<Answer>>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Answer>,
{
    if endpoint.binding.permits_sequence() {
        endpoint
            .fulfill_matrix_history(journal, |_, args| effect(args), |_| async { true }, || true)
            .await
    } else {
        endpoint.fulfill(journal, effect).await
    }
}

#[tokio::test]
async fn fixed_call_sequences_only_distinct_retired_matrix_history_calls() -> Result<()> {
    for (transport, operation) in [("matrix", MATRIX_HISTORY_TOOL), ("fixture", "read_marker")] {
        let dir = tempfile::tempdir()?;
        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("test", PASSWORD),
        )
        .await?;
        let fx = Fixture::with_operation(dir.path(), &mut user, transport, operation).await?;
        install(&fx.admin, &fx.binding).await?;
        let (first, context) = fx.pending().await?;
        let deadline = || Utc::now() + TimeDelta::seconds(30);
        let first_id = {
            let mut a = FixedCall::open_bound(fx.requester(), fx.binding.clone()).await?;
            let id = a
                .issue(first.clone(), "{}".into(), context.clone(), deadline())
                .await?;
            let b = FixedCall::open_bound(fx.fulfiller(), fx.binding.clone()).await?;
            assert_eq!(
                fulfill_fixture(&b, &fx.journal, |args| async move {
                    assert_eq!(args, "{}");
                    Answer::Reply("first-result".into())
                })
                .await?,
                Some(Answer::Reply("first-result".into()))
            );
            assert_eq!(
                a.resume(&first).await?,
                Wait::Paired(Answer::Reply("first-result".into()))
            );
            id
        };

        let session = Session::new(
            ConversationId(fx.admin.root_id().to_string()),
            fx.requester(),
        )
        .await;
        let second = WorkerCallSite {
            model_sequence: 1,
            call_id: "second-call".into(),
            ..first.clone()
        };
        session
            .append_turn_transcript(
                TurnTranscriptRecord {
                    request_id: second.request_id.clone(),
                    attempt_id: second.attempt_id.clone(),
                    sequence: 2,
                    timestamp: Utc::now(),
                    identity: Some(TurnCallIdentity {
                        agent: second.agent.clone(),
                        requested_model: "no-model-transport".into(),
                        execution_id: second.execution_id.clone(),
                    }),
                    message: TurnTranscriptMessage::ModelResponse {
                        model_sequence: 1,
                        content: None,
                        terminal: false,
                        metadata: None,
                        provider_extra: Default::default(),
                        tool_calls: vec![ToolCallRequest {
                            id: second.call_id.clone(),
                            name: operation.into(),
                            arguments: r#"{"cursor":"bridge-issued"}"#.into(),
                        }],
                    },
                },
                Vec::new(),
            )
            .await?;
        let mut a = FixedCall::open_bound(fx.requester(), fx.binding.clone()).await?;
        assert!(
            a.issue(first.clone(), "{}".into(), context.clone(), deadline())
                .await
                .is_err()
        );
        let issued = a
            .issue(
                second.clone(),
                r#"{"cursor":"bridge-issued"}"#.into(),
                context,
                deadline(),
            )
            .await;
        if transport != "matrix" {
            assert_eq!(
                issued.unwrap_err().to_string(),
                "binding already issued a call"
            );
            continue;
        }
        let second_id = issued?;
        assert_ne!(first_id, second_id);
        assert!(a.resume(&first).await.is_err());
        let provider = FixedCall::open_bound(fx.fulfiller(), fx.binding.clone()).await?;
        assert_eq!(
            fulfill_fixture(&provider, &fx.journal, |args| async move {
                assert_eq!(args, r#"{"cursor":"bridge-issued"}"#);
                Answer::Reply("second-result".into())
            })
            .await?,
            Some(Answer::Reply("second-result".into()))
        );
        assert!(
            journal::Journal::open(&fx.journal, &fx.binding)?
                .state(&first_id, &HashSet::new())
                .is_err()
        );
        assert_eq!(
            fulfill_fixture(&provider, &fx.journal, |_| async {
                panic!("duplicate fulfillment")
            })
            .await?,
            None
        );
        assert_eq!(
            a.resume(&second).await?,
            Wait::Paired(Answer::Reply("second-result".into()))
        );
        assert_eq!(a.resume(&second).await?, Wait::Settled);
        let records = session.turn_transcript(&second.attempt_id).await?;
        assert_eq!(records.len(), 4);
        assert!(
            matches!(&records[1].message, TurnTranscriptMessage::ToolResult { output, .. } if output == "first-result")
        );
        assert!(
            matches!(&records[3].message, TurnTranscriptMessage::ToolResult { output, .. } if output == "second-result")
        );
    }
    Ok(())
}

async fn grant(db: &Database, pk: &PublicKey, permission: Permission) -> Result<()> {
    let txn = db.new_transaction().await?;
    txn.get_settings()?
        .set_auth_key(pk, AuthKey::active(None, permission))
        .await?;
    txn.commit().await?;
    Ok(())
}

#[test]
fn admitted_matrix_history_is_paired_once_by_the_real_recorder() -> Result<()> {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(Box::pin(exercise_matrix_history_recorder()))
        })?
        .join()
        .expect("runtime fixture panicked")
}

struct ClearAfterAdmission {
    recorder: Arc<super::super::turn_recorder::TurnRecorder>,
    bridge: FixedCall,
}

impl runtime::RuntimeRecorder for ClearAfterAdmission {
    fn prepare_call<'a>(
        &'a self,
        call: runtime::CallPreparation<'a>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let sequence = call.observation.model_sequence;
            self.recorder.prepare_call(call).await?;
            if sequence == 1 {
                self.bridge
                    .invalidate_matrix_history_window()
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
    }

    fn record(
        &self,
        message: runtime::RuntimeRecord,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.recorder.record(message)
    }

    fn observe_matrix_history<'a>(
        &'a self,
        intent: runtime::MatrixHistoryIntent<'a>,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<runtime::MatrixObservation, String>> + Send + 'a>,
    > {
        self.recorder.observe_matrix_history(intent)
    }
}

async fn exercise_matrix_history_recorder() -> Result<()> {
    for stop in ["no", "cancel", "timeout", "clear", "empty", "429", "500"] {
        let dir = tempfile::tempdir()?;
        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("test", PASSWORD),
        )
        .await?;
        let fx =
            Fixture::with_operation(dir.path(), &mut user, "matrix", MATRIX_HISTORY_TOOL).await?;
        install(&fx.admin, &fx.binding).await?;
        let endpoint = FixedCall::open_bound(fx.requester(), fx.binding.clone()).await?;
        let provider = FixedCall::open_bound(fx.fulfiller(), fx.binding.clone()).await?;
        let mut session = Session::new(
            ConversationId(fx.admin.root_id().to_string()),
            fx.requester(),
        )
        .await;
        let request_id = session
            .add_entry(SessionEntry {
                sender: "user".into(),
                content: "fixture input".into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await?;
        let attempt = session.start_turn_attempt(request_id.clone()).await?;
        let context = session.database().snapshot().await?;
        let session = Arc::new(Mutex::new(session));
        let tools = Arc::new(ToolRegistry::new());
        let mut ctx = tool_context(session.clone(), tools);
        ctx.tools = ctx.tools.with_matrix_history(true);
        ctx.turn_request_id = Some(request_id);
        ctx.turn_attempt = Some(crate::tool::ToolAttemptIdentity {
            attempt_id: attempt.attempt_id.clone(),
            execution_id: None,
        });
        let mock = Arc::new(MockBackend::new());
        mock.push_tool_calls([(
            "history-1".into(),
            MATRIX_HISTORY_TOOL.into(),
            r#"{"query":"needle"}"#.into(),
        )]);
        if stop != "cancel" {
            mock.push_text(if stop == "empty" { "" } else { "final reply" });
        }
        let server = if let Ok(status) = stop.parse() {
            Some(matrix_history_provider_fixture(status).await)
        } else {
            None
        };
        let model = server.as_ref().map(|_| "fixture-model");
        let secrets = empty_secrets().await;
        let backend = if let Some(server) = &server {
            use crate::config::{Backend, BackendType};
            let mut config = Backend::new(BackendType::OpenAICompatible);
            config.api_base = Some(server.uri());
            config.api_key = Some("fixture-only".into());
            config.request_timeout = Some(4);
            // Ordinary SDK recovery still works even with zero outer retries.
            config.max_retries = Some(if stop == "500" { 0 } else { 2 });
            BackendManager::new(&Some(vec![config]), secrets)
        } else {
            BackendManager::with_mock(mock.clone(), secrets)
        };
        let recorder = Arc::new(Session::turn_recorder(
            session.clone(),
            &attempt,
            TurnCallIdentity {
                agent: ctx.agent_name.clone(),
                requested_model: backend.resolve_model_name(model),
                execution_id: None,
            },
            TurnRecorderOptions {
                context_snapshot: Some(context),
                matrix_history: Some(endpoint),
                ..Default::default()
            },
        ));
        let recorder: Arc<dyn runtime::RuntimeRecorder> = if stop == "clear" {
            Arc::new(ClearAfterAdmission {
                recorder,
                bridge: provider.clone(),
            })
        } else {
            recorder
        };
        let security = permissive_security();
        let policies = ToolPolicyRegistry::new(HashMap::from([(
            MATRIX_HISTORY_TOOL.into(),
            crate::tool::ToolPolicyOverride {
                timeout: Some(Some(if stop == "timeout" { 1 } else { 10 })),
                ..Default::default()
            },
        )]));
        let cancel = runtime::TurnCancel::new();
        let run = runtime::execute_cancellable_with_recorder(
            model,
            vec![RuntimeMessage::User("fixture input".into())],
            &backend,
            &security,
            &ctx,
            &policies,
            Some(recorder),
            None,
            Some(&cancel),
            None,
            ModelCallScope {
                attempt_id: Some(attempt.attempt_id.clone()),
                ..Default::default()
            },
        );
        let drive_provider = async {
            loop {
                if let Some((_, pending)) = provider.observe().await?.request {
                    assert_eq!(pending.call.call_id, "history-1");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            if stop == "cancel" {
                cancel.cancel();
            } else if stop != "timeout" {
                assert!(
                    fulfill_fixture(&provider, &fx.journal, |args| async move {
                        assert_eq!(args, r#"{"query":"needle"}"#);
                        Answer::Reply(
                            r#"{"status":"complete","messages":["fixture-match"]}"#.into(),
                        )
                    })
                    .await?
                    .is_some()
                );
            }
            Ok::<_, anyhow::Error>(())
        };
        let (result, effect) = tokio::time::timeout(std::time::Duration::from_secs(12), async {
            tokio::join!(run, drive_provider)
        })
        .await?;
        effect?;
        let calls = mock.recorded_calls();
        if let Some(server) = &server {
            assert!(
                matches!(result, Err(runtime::TurnError::Failed(ref reason))
                if reason.contains("synthetic history unavailable")),
                "{result:?}"
            );
            let requests = server.received_requests().await.unwrap();
            let [initial, recovered, admitted] = requests.as_slice() else {
                bail!(
                    "expected two ordinary POSTs and one admitted POST, got {}",
                    requests.len()
                );
            };
            assert_eq!(initial.body, recovered.body);
            let body: serde_json::Value = serde_json::from_slice(&admitted.body)?;
            assert!(body.get("max_tokens").is_none());
            assert!(body.get("max_completion_tokens").is_none());
            assert!(!body["tools"].as_array().unwrap().is_empty());
            assert_eq!(
                body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|message| {
                        message["role"] == "tool"
                            && message["tool_call_id"] == "history-1"
                            && message["content"]
                                .as_str()
                                .unwrap_or_default()
                                .contains("fixture-match")
                    })
                    .count(),
                1
            );
        } else if stop == "cancel" {
            assert!(matches!(result, Err(runtime::TurnError::Cancelled { .. })));
            assert_eq!(calls.len(), 1);
        } else if stop == "empty" {
            assert!(
                matches!(result, Err(runtime::TurnError::ContinuationHeld(reason))
                if reason.contains("raw tool output is not a room reply"))
            );
            assert_eq!(calls.len(), 2);
        } else if stop == "clear" {
            assert!(
                matches!(result, Err(runtime::TurnError::ContinuationHeld(reason))
                if reason.contains("outside the current signed Matrix window"))
            );
            assert_eq!(
                calls.len(),
                1,
                "accepted clear before dispatch must hold the next model round"
            );
        } else {
            assert_eq!(
                result.map_err(|e| anyhow::anyhow!("{e:?}"))?.body,
                "final reply"
            );
            assert_eq!(calls.len(), 2);
            let wanted = if stop == "timeout" {
                "unavailable"
            } else {
                "fixture-match"
            };
            assert_eq!(calls[1].messages.iter().filter(|message| matches!(message,
                RuntimeMessage::ToolResult { call_id, content } if call_id == "history-1" && content.contains(wanted)
            )).count(), 1);
        }
        let session = session.lock().await;
        let rows = session.turn_transcript(&attempt.attempt_id).await?;
        let expected: &[u64] = if stop == "clear" || server.is_some() {
            &[0, 1]
        } else {
            &[0, 1, 2]
        };
        assert_eq!(
            rows.iter().map(|r| r.sequence).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row.message, TurnTranscriptMessage::ToolResult { .. }))
                .count(),
            1
        );
        assert_eq!(
            session
                .entries()
                .iter()
                .filter(|entry| entry.entry_type == EntryType::Message)
                .count(),
            1
        );
        assert!(provider.observe().await?.settled.is_some());
    }
    Ok(())
}

async fn matrix_history_provider_fixture(status: u16) -> wiremock::MockServer {
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    let server = MockServer::start().await;
    let error = if status == 429 {
        "rate_limit_exceeded"
    } else {
        "server_error"
    };
    let failure = ResponseTemplate::new(status).set_body_json(json!({"error": {
        "message": "synthetic history unavailable", "type": error, "code": error
    }}));
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(failure.clone())
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST")).and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "fixture-model", "choices": [{"finish_reason": "tool_calls", "message": {
                "role": "assistant", "tool_calls": [{"id": "history-1", "type": "function",
                    "function": {"name": MATRIX_HISTORY_TOOL, "arguments": "{\"query\":\"needle\"}"}}]
            }}]
        }))).with_priority(2).up_to_n_times(1).mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(failure)
        .with_priority(3)
        .mount(&server)
        .await;
    server
}

async fn publish(db: &Database, record: Record) -> Result<ID> {
    let txn = db.new_transaction().await?;
    write_record(&txn, &record).await?;
    Ok(txn.commit().await?)
}

async fn listen(sync: &Sync) -> Result<Address> {
    sync.register_transport("http", HttpTransport::builder().bind("127.0.0.1:0"))
        .await?;
    sync.accept_connections().await?;
    Ok(Address::http(sync.get_server_address().await?))
}

async fn reopen(url: &str) -> Result<Instance> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match Instance::connect(url).await {
                Ok(reopened) => break reopened,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .context("SQLite backend did not release the fixture database")
}

#[test]
fn fixed_call_cross_peer_reopens_exact_wait_without_reissuing_effect() -> Result<()> {
    // Debug Eidetica's native HTTP bootstrap is deeper than libtest's stack
    // (it overflows while polling the reply's oneshot). Scope extra stack to
    // this fixture rather than changing the process-wide test configuration.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    tokio::time::timeout(std::time::Duration::from_secs(45), round_trip()).await?
                })
        })?
        .join()
        .expect("fixed call peer fixture panicked")
}

async fn round_trip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("executor.db").display()
    );
    let (left, mut owner) = Instance::create_backend(
        Box::new(Sqlite::connect(&url).await?),
        NewAccount::with_password("left", PASSWORD),
    )
    .await?;
    let fx = Fixture::with_operation(dir.path(), &mut owner, "matrix", MATRIX_HISTORY_TOOL).await?;
    let forger = PrivateKey::generate();
    let forger_pk = forger.public_key();
    grant(&fx.admin, &forger_pk, Permission::Write(4)).await?;
    let unrelated = PrivateKey::generate().public_key();
    grant(&fx.admin, &unrelated, Permission::Read).await?;
    install(&fx.admin, &fx.binding).await?;
    let requester_key = owner
        .import_private_key(fx.requester.clone(), Some("executor"))
        .await?;
    owner
        .map_key(
            &requester_key,
            fx.admin.root_id(),
            SigKey::from_pubkey(&requester_key),
        )
        .await?;
    assert_eq!(
        fx.admin
            .get_settings()
            .await?
            .get_auth_key(&unrelated)
            .await?
            .permissions(),
        &Permission::Read
    );
    fx.admin.share().await?;

    let txn = fx
        .admin
        .clone()
        .with_key(forger.clone())
        .new_transaction()
        .await?;
    let mut wrong = fx.binding.clone();
    wrong.resource.channel = "wrong-resource".into();
    txn.get_store::<DocStore>(SETTINGS)
        .await?
        .set_string(POLICY, serde_json::to_string(&wrong)?)
        .await?;
    let denied = txn.commit().await.unwrap_err();
    assert!(matches!(denied, eidetica::Error::Transaction(ref error)
        if matches!(error.as_ref(), eidetica::transaction::TransactionError::EntryValidationFailed)));
    assert!(
        FixedCall::open_bound(fx.requester(), wrong.clone())
            .await
            .is_err()
    );
    assert!(
        FixedCall::open_bound(
            fx.admin.clone().with_key(forger.clone()),
            fx.binding.clone()
        )
        .await
        .is_err()
    );

    let (call, context) = fx.pending().await?;
    let deadline = Utc::now() + TimeDelta::seconds(30);
    let mut a = FixedCall::open(&owner, fx.binding.clone(), &requester_key).await?;
    let original_records = pending_records(&a.observe().await?.txn, &call).await?;
    let wrong_target = Request {
        binding: wrong,
        after: None,
        model_origin: None,
        call: call.clone(),
        arguments: "{}".into(),
        context: context.clone(),
        transcript_digest: digest(&original_records)?,
        issued_at: Utc::now(),
        deadline,
    };
    let wrong_request = publish(&fx.requester(), Record::Request(Box::new(wrong_target))).await?;
    assert!(fx.admin.verify_entry_signature(&wrong_request).await?);
    assert_eq!(
        fulfill_fixture(
            &FixedCall::open_bound(fx.fulfiller(), fx.binding.clone()).await?,
            &fx.journal,
            |_| async { panic!("wrong target reached the provider") }
        )
        .await?,
        None
    );
    let model_origin = fx.binding.permits_sequence().then(|| "mock".to_owned());
    let id = a
        .issue_with_model_origin(
            call.clone(),
            "{}".into(),
            context.clone(),
            deadline,
            model_origin,
        )
        .await?;
    assert!(
        a.issue(call.clone(), "{}".into(), context.clone(), deadline)
            .await
            .is_err()
    );
    let (_, issued) = a.observe().await?.request.unwrap();
    let writer = fx.admin.clone().with_key(forger);
    let forged_request = publish(&writer, Record::Request(Box::new(issued))).await?;
    let forged_answer = publish(
        &writer,
        Record::Answer {
            request: id.clone(),
            answer: Answer::Reply("forged".into()),
        },
    )
    .await?;
    assert!(fx.admin.verify_entry_signature(forged_request).await?);
    assert!(fx.admin.verify_entry_signature(forged_answer).await?);
    assert_eq!(a.resume(&call).await?, Wait::Pending { deadline });
    let mut different = call.clone();
    different.execution_id = Some("another-branch".into());
    assert!(a.resume(&different).await.is_err());

    let (right, mut provider) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("right", PASSWORD),
    )
    .await?;
    let left_sync = Sync::new(left.clone()).await?;
    let address = listen(&left_sync).await?;
    let session_id = fx.admin.root_id().clone();
    let acquisition = Sync::new(right.clone()).await?;
    acquisition
        .register_transport("http", HttpTransport::builder())
        .await?;
    acquisition
        .sync_with_peer_for_bootstrap_with_key(
            &address,
            &session_id,
            &fx.fulfiller,
            "fixture-provider",
            Permission::Write(10),
        )
        .await
        .context("acquire exact request on provider peer")?;
    let provider_key = provider
        .import_private_key(fx.fulfiller.clone(), Some("provider"))
        .await?;
    provider
        .track_database(
            session_id.clone(),
            &provider_key,
            eidetica::account::SyncSettings::default(),
        )
        .await?;
    let right_db = provider
        .open_database_with_key(&session_id, &provider_key)
        .await?;
    right_db.share().await?;
    let right_sync = Sync::new(right.clone()).await?;
    let right_address = listen(&right_sync).await?;
    let b = FixedCall::open(&provider, fx.binding.clone(), &provider_key).await?;
    publish(
        &right_db,
        Record::Answer {
            request: wrong_request,
            answer: Answer::Reply("wrong request".into()),
        },
    )
    .await?;
    publish(
        &right_db,
        Record::Answer {
            request: id.clone(),
            answer: Answer::Reply("x".repeat(MAX_RESULT_BYTES + 1)),
        },
    )
    .await?;

    // A's actor and SQLite backend stop. The provider has one offline start;
    // neither a shared account/key nor a second context/transport is needed.
    left_sync.stop_server().await?;
    let Fixture {
        admin,
        requester,
        fulfiller,
        binding,
        journal,
    } = fx;
    drop((a, admin, fulfiller, writer, left_sync, owner, left));
    let invoked = AtomicUsize::new(0);
    let marker = "marker-only-the-provider-can-return";
    let marker_file = dir.path().join("provider-marker");
    std::fs::write(&marker_file, marker)?;
    let count = &invoked;
    assert_eq!(
        fulfill_fixture(&b, &journal, |args| async move {
            assert_eq!(args, "{}");
            count.fetch_add(1, Ordering::SeqCst);
            Answer::Reply(std::fs::read_to_string(marker_file).unwrap())
        })
        .await?,
        Some(Answer::Reply(marker.into()))
    );
    assert_eq!(
        fulfill_fixture(&b, &journal, |_| async {
            panic!("duplicate hint must not execute")
        })
        .await?,
        None
    );
    assert_eq!(invoked.load(Ordering::SeqCst), 1);

    let left = reopen(&url).await?;
    let owner = left.login_account("left", PASSWORD).await?;
    let mut a = FixedCall::open(&owner, binding.clone(), &requester_key).await?;
    let reopened = Session::new(ConversationId(session_id.to_string()), a.db.clone()).await;
    let interrupted = reopened.turn_requests(|_| false, &HashSet::new()).await?;
    let [original] = interrupted.as_slice() else {
        bail!("expected one interrupted turn")
    };
    let TurnRequestState::Interrupted { attempt_id } = &original.state else {
        bail!("expected the original interrupted attempt")
    };
    let restored = a
        .pending_call(&original.id, attempt_id)
        .await?
        .context("missing exact durable wait")?;
    assert_eq!(restored, call);
    assert_eq!(a.resume(&restored).await?, Wait::Pending { deadline });
    let left_sync = Sync::new(left.clone()).await?;
    left_sync
        .register_transport("http", HttpTransport::builder())
        .await?;
    left_sync
        .sync_with_peer_as(&right_address, Some(&session_id), Some(&requester))
        .await
        .context("reconcile missed provider result after SQLite reopen")?;
    assert_eq!(
        a.resume(&restored).await?,
        Wait::Paired(Answer::Reply(marker.into()))
    );
    assert_eq!(a.resume(&restored).await?, Wait::Settled);
    assert!(a.pending_call(&original.id, attempt_id).await?.is_none());
    assert_eq!(
        a.observe().await?.request.unwrap().0,
        id,
        "no reissued request"
    );
    drop(reopened);
    let reopened = Session::new(ConversationId(session_id.to_string()), a.db.clone()).await;
    assert_eq!(
        reopened.entries().len(),
        1,
        "no Message/Directive or outbox entry imported"
    );
    let transcript = reopened.turn_transcript(&call.attempt_id).await?;
    assert_eq!(transcript.len(), 2);
    assert!(matches!(&transcript[1].message,
        TurnTranscriptMessage::ToolResult { call_id, output, outcome: ToolResultOutcome::Success, .. }
        if *call_id == call.call_id && output == marker));
    assert_eq!(
        transcript[1].identity.as_ref().unwrap().execution_id,
        call.execution_id
    );

    // Crash after the requester committed, before admitting the next model round.
    drop((reopened, a, left_sync, owner, left));
    let left = reopen(&url).await?;
    let owner = left.login_account("left", PASSWORD).await?;
    let a = FixedCall::open(&owner, binding.clone(), &requester_key).await?;
    let proof = a
        .paired_matrix_wait(&call.request_id, &call.attempt_id)
        .await?
        .context("no paired history tail after restart")?;
    assert_eq!(proof.release.context, context);
    assert_eq!(proof.record, transcript[1]);
    let observation = a.observe().await?;
    let (_, tips, _) = a.transaction().await?;
    let mut retirements = Vec::new();
    for entry in
        a.db.get_store_entries(CONTROL, &tips, ReadScope::Verified)
            .await?
    {
        if matches!(decode_record(&entry), Ok(Record::Settled { request }) if request == id) {
            retirements.push(entry.id());
        }
    }
    assert_eq!(
        retirements,
        [observation.settled.context("missing retirement")?]
    );
    drop(observation.txn);

    let session = Session::new(ConversationId(session_id.to_string()), a.db.clone()).await;
    let attempt = session
        .read_turn_attempt(&call.attempt_id)
        .await?
        .context("missing attempt")?;
    let session = Arc::new(Mutex::new(session));
    let identity = proof.record.identity.clone().unwrap();
    let recorder = Arc::new(Session::turn_recorder(
        session.clone(),
        &attempt,
        identity.clone(),
        TurnRecorderOptions {
            next_sequence: proof.record.sequence + 1,
            context_snapshot: Some(proof.release.context.clone()),
            ..Default::default()
        },
    ));
    let tools = Arc::new(ToolRegistry::new());
    tools.register(crate::tools::GetTime);
    let mut ctx = tool_context(session.clone(), tools);
    ctx.agent_name = call.agent.clone();
    let mock = Arc::new(MockBackend::new());
    let gate = mock.block_next_call();
    let backend = BackendManager::with_mock(mock.clone(), empty_secrets().await);
    let security = permissive_security();
    let policies = ToolPolicyRegistry::empty();
    let mut run = Box::pin(runtime::resume_paired_matrix_with_recorder(
        Some(&identity.requested_model),
        vec![RuntimeMessage::User("fixture input".into())],
        &backend,
        &security,
        &ctx,
        &policies,
        recorder,
        None,
        None,
        None,
        proof,
        ModelCallScope {
            attempt_id: Some(call.attempt_id.clone()),
            ..Default::default()
        },
    ));
    tokio::select! {
        result = &mut run => panic!("continuation exited before the stub: {result:?}"),
        () = gate.wait_started() => {},
    }
    let calls = mock.recorded_calls();
    let [next] = calls.as_slice() else {
        bail!("expected exactly one resumed model request")
    };
    assert!(matches!(next.messages.as_slice(), [RuntimeMessage::User(_),
        RuntimeMessage::AssistantToolCalls { tool_calls, .. },
        RuntimeMessage::ToolResult { call_id, content }]
        if tool_calls.len() == 1 && tool_calls[0].id == call.call_id && call_id == &call.call_id
            && content == &runtime::wrap_tool_output(MATRIX_HISTORY_TOOL, marker)));

    // Converse cut: the awaited recorder admitted this round, but the stub
    // has not returned. There must still be no model-response row.
    drop(run);
    gate.wait_stopped().await;
    assert_eq!(
        session
            .lock()
            .await
            .turn_transcript(&call.attempt_id)
            .await?,
        transcript
    );
    drop((ctx, session, a, owner, left));
    let left = reopen(&url).await?;
    let owner = left.login_account("left", PASSWORD).await?;
    let a = FixedCall::open(&owner, binding.clone(), &requester_key).await?;
    let err = a
        .paired_matrix_wait(&call.request_id, &call.attempt_id)
        .await
        .err()
        .context("redispatch would be possible after accepted model admission")?;
    assert_eq!(err.to_string(), "next model round was already admitted");
    assert_eq!(mock.recorded_calls().len(), 1);
    assert_eq!(invoked.load(Ordering::SeqCst), 1);

    // Restoring the same attachment tuple does not make old history fresh.
    let admin = owner
        .open_database_with_key(&session_id, &owner.get_default_key()?)
        .await?;
    let resource = &binding.resource;
    assert!(
        unbind_transport(
            &admin,
            &resource.transport,
            &resource.login,
            &resource.channel
        )
        .await?
    );
    bind_conversational_transport(
        &admin,
        &resource.transport,
        &resource.login,
        &resource.channel,
    )
    .await?;
    let err = a
        .paired_matrix_wait(&call.request_id, &call.attempt_id)
        .await
        .err()
        .context("history release survived an attachment change")?;
    assert_eq!(
        err.to_string(),
        "fixed Matrix attachment changed since the original context"
    );
    // Historical signatures do not prove current membership of the key roster.
    grant(&admin, &binding.fulfiller, Permission::Read).await?;
    let err = a
        .paired_matrix_wait(&call.request_id, &call.attempt_id)
        .await
        .err()
        .context("history release survived a revoked fulfiller")?;
    assert_eq!(err.to_string(), "fixed operator lacks current direct Write");
    right_sync.stop_server().await?;
    Ok(())
}

#[tokio::test]
async fn fixed_matrix_detach_holds_pending_read_even_after_reattach() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_instance, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let fx = Fixture::with_operation(dir.path(), &mut user, "matrix", MATRIX_HISTORY_TOOL).await?;
    install(&fx.admin, &fx.binding).await?;
    let (call, context) = fx.pending().await?;
    let mut requester = FixedCall::open_bound(fx.requester(), fx.binding.clone()).await?;
    let bridge = FixedCall::open_bound(fx.fulfiller(), fx.binding.clone()).await?;
    let deadline = Utc::now() + TimeDelta::seconds(30);
    requester
        .issue(call.clone(), "{}".into(), context, deadline)
        .await?;
    assert_eq!(requester.resume(&call).await?, Wait::Pending { deadline });
    let resource = &fx.binding.resource;
    assert!(unbind_transport(&fx.admin, "matrix", &resource.login, &resource.channel).await?);
    bind_conversational_transport(&fx.admin, "matrix", &resource.login, &resource.channel).await?;
    assert!(
        requester
            .resume(&call)
            .await
            .unwrap_err()
            .to_string()
            .contains("attachment changed")
    );
    assert!(
        fulfill_fixture(&bridge, &fx.journal, |_| async {
            panic!("revoked read must not start")
        })
        .await
        .unwrap_err()
        .to_string()
        .contains("attachment changed")
    );
    assert!(requester.observe().await?.settled.is_none());
    Ok(())
}

#[tokio::test]
async fn fixed_matrix_saved_reply_requires_freshness_without_fetching_again() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_instance, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let fx = Fixture::with_operation(dir.path(), &mut user, "matrix", MATRIX_HISTORY_TOOL).await?;
    install(&fx.admin, &fx.binding).await?;
    let (call, context) = fx.pending().await?;
    let mut requester = FixedCall::open_bound(fx.requester(), fx.binding.clone()).await?;
    let bridge = FixedCall::open_bound(fx.fulfiller(), fx.binding.clone()).await?;
    let id = requester
        .issue(
            call.clone(),
            "{}".into(),
            context,
            Utc::now() + TimeDelta::seconds(30),
        )
        .await?;
    let saved = Answer::Reply("history from a no-longer-verifiable window".into());
    {
        let mut journal = journal::Journal::open(&fx.journal, &fx.binding)?;
        journal.start(&id)?;
        journal.save(&id, &saved)?;
    }
    assert!(
        bridge
            .fulfill(&fx.journal, |_| async { panic!("unguarded Matrix fetch") })
            .await
            .is_err()
    );
    assert_eq!(
        bridge
            .fulfill_matrix_history(
                &fx.journal,
                |_, _| async { panic!("a held publication must not refetch") },
                |_| async { true },
                || false,
            )
            .await?,
        None
    );
    assert!(requester.observe().await?.answer.is_none());
    assert_eq!(
        bridge
            .fulfill_matrix_history(
                &fx.journal,
                |_, _| async { panic!("saved reply must not refetch") },
                |request| async move {
                    assert_eq!(request, id);
                    false
                },
                || true,
            )
            .await?,
        Some(Answer::Unavailable)
    );
    assert_eq!(
        requester.resume(&call).await?,
        Wait::Paired(Answer::Unavailable)
    );
    let proof = requester
        .paired_matrix_wait(&call.request_id, &call.attempt_id)
        .await?
        .context("missing unavailable result")?;
    let TurnTranscriptMessage::ToolResult {
        output, outcome, ..
    } = proof.record.message
    else {
        bail!("missing native result");
    };
    assert_eq!(outcome, ToolResultOutcome::Unavailable);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?["status"],
        "unavailable"
    );
    assert!(!output.contains("no-longer-verifiable"));
    Ok(())
}

#[tokio::test]
async fn fixed_call_retains_unknown_after_durable_start_and_refuses_lost_journal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_instance, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let fx = Fixture::new(dir.path(), &mut user).await?;
    install(&fx.admin, &fx.binding).await?;
    let (call, context) = fx.pending().await?;
    let mut a = FixedCall::open_bound(fx.requester(), fx.binding.clone()).await?;
    let b = FixedCall::open_bound(fx.fulfiller(), fx.binding.clone()).await?;
    let id = a
        .issue(
            call.clone(),
            "{}".into(),
            context,
            Utc::now() + TimeDelta::seconds(30),
        )
        .await?;
    // Simulate interruption at the concrete durable start boundary, with no
    // completion in either the journal or the shared session.
    {
        let mut journal = journal::Journal::open(&fx.journal, &fx.binding)?;
        journal.start(&id)?;
    }
    assert!(
        b.fulfill(&dir.path().join("missing"), |_| async {
            panic!("lost journal must not authorize replay")
        })
        .await
        .is_err()
    );
    assert_eq!(
        b.fulfill(&fx.journal, |_| async {
            panic!("ambiguous start must never run again")
        })
        .await?,
        Some(Answer::Unknown)
    );
    assert_eq!(a.resume(&call).await?, Wait::Paired(Answer::Unknown));
    Ok(())
}

#[tokio::test]
async fn fixed_call_service_distinguishes_session_write_from_metadata_read_and_old_signatures()
-> Result<()> {
    use eidetica::service::ServiceServer;
    let dir = tempfile::tempdir()?;
    let (instance, mut admin) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("admin", PASSWORD),
    )
    .await?;
    let fx = Fixture::new(dir.path(), &mut admin).await?;
    install(&fx.admin, &fx.binding).await?;
    let reader = PrivateKey::generate();
    let metadata = admin
        .create_database(Doc::new(), &admin.get_default_key()?)
        .await?;
    grant(&metadata, &reader.public_key(), Permission::Read).await?;
    admin
        .admin()
        .await?
        .create_account(NewAccount::with_password("client", PASSWORD))
        .await?;
    let socket = dir.path().join("proof.sock");
    let service = ServiceServer::bind(instance.clone(), &socket).await?;
    let (shutdown, receiver) = tokio::sync::watch::channel(());
    let task = tokio::spawn(service.run(receiver));
    let client = Instance::connect(format!("unix://{}", socket.display())).await?;
    let mut user = client.login_account("client", PASSWORD).await?;
    let reader = user
        .import_private_key(reader, Some("metadata-reader"))
        .await?;
    for root in [metadata.root_id(), fx.admin.root_id()] {
        user.map_key(&reader, root, SigKey::from_pubkey(&reader))
            .await?;
    }
    let read = user
        .open_database_with_key(metadata.root_id(), &reader)
        .await?;
    assert_eq!(read.current_permission().await?, Permission::Read);
    let denied = user
        .open_database_with_key(fx.admin.root_id(), &reader)
        .await
        .unwrap_err();
    assert!(
        denied.to_string().contains("[auth::PermissionDenied]"),
        "{denied}"
    );
    assert!(
        denied.to_string().contains(&fx.admin.root_id().to_string()),
        "{denied}"
    );

    let requester = user
        .import_private_key(fx.requester.clone(), Some("executor"))
        .await?;
    user.map_key(
        &requester,
        fx.admin.root_id(),
        SigKey::from_pubkey(&requester),
    )
    .await?;
    let service_db = user
        .open_database_with_key(fx.admin.root_id(), &requester)
        .await?;
    assert!(service_db.current_permission().await?.can_write());
    let mut a = FixedCall::open(&user, fx.binding.clone(), &requester).await?;
    let (call, context) = fx.pending().await?;
    let deadline = Utc::now() + TimeDelta::seconds(30);
    let id = a
        .issue(call.clone(), "{}".into(), context, deadline)
        .await?;
    assert_eq!(a.resume(&call).await?, Wait::Pending { deadline });
    let b = FixedCall::open_bound(fx.fulfiller(), fx.binding.clone()).await?;
    // The provider stopped after persisting the screened result but before
    // publishing it. Reconciliation must use the saved bytes, not the adapter.
    {
        let mut journal = journal::Journal::open(&fx.journal, &fx.binding)?;
        journal.start(&id)?;
        journal.save(&id, &Answer::Reply("screened".into()))?;
    }
    assert_eq!(
        b.fulfill(&fx.journal, |_| async {
            panic!("saved result must not repeat the effect")
        })
        .await?,
        Some(Answer::Reply("screened".into()))
    );
    assert_eq!(
        a.observe().await?.answer,
        Some(Answer::Reply("screened".into()))
    );

    // The requester still has native Write and the historical request can
    // still verify over the service. Neither proves the other operator's Write.
    grant(&fx.admin, &fx.fulfiller.public_key(), Permission::Read).await?;
    assert!(service_db.verify_entry_signature(id).await?);
    assert!(service_db.current_permission().await?.can_write());
    let error = a.resume(&call).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("fixed operator lacks current direct Write"),
        "{error}"
    );
    assert!(
        b.fulfill(&fx.journal, |_| async {
            panic!("Read must not authorize an effect")
        })
        .await
        .is_err()
    );
    let session = Session::new(ConversationId(fx.binding.session.to_string()), service_db).await;
    assert_eq!(session.turn_transcript(&call.attempt_id).await?.len(), 1);
    assert!(
        install(&fx.admin, &fx.binding).await.is_err(),
        "recovery cannot restore lost Write"
    );
    drop(shutdown);
    task.await??;
    Ok(())
}

#[tokio::test]
async fn fixed_call_refuses_descendant_install_and_does_not_act_on_cancellation() -> Result<()> {
    use eidetica::auth::types::{DelegatedTreeRef, PermissionBounds, TreeReference};
    let dir = tempfile::tempdir()?;
    let (_instance, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let fx = Fixture::new(dir.path(), &mut user).await?;
    install(&fx.admin, &fx.binding).await?;
    let child = user
        .create_database(Doc::new(), &user.get_default_key()?)
        .await?;
    let txn = child.new_transaction().await?;
    txn.get_settings()?
        .add_delegated_tree(DelegatedTreeRef {
            tree: TreeReference {
                root: fx.admin.root_id().clone(),
                tips: fx.admin.snapshot().await?.into_tips(),
            },
            permission_bounds: PermissionBounds {
                max: Permission::Admin(0),
                min: None,
            },
        })
        .await?;
    // Even a mutable _settings copy of the marker is not a root issuance.
    txn.get_store::<DocStore>(SETTINGS)
        .await?
        .set(ROOT_MARKER, true)
        .await?;
    txn.commit().await?;
    let child_binding = Binding {
        session: child.root_id().clone(),
        ..fx.binding.clone()
    };
    let error = install(&child, &child_binding).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("not a provisioned fixed-call root"),
        "{error}"
    );

    let (call, context) = fx.pending().await?;
    let mut a = FixedCall::open_bound(fx.requester(), fx.binding.clone()).await?;
    let b = FixedCall::open_bound(fx.fulfiller(), fx.binding.clone()).await?;
    a.issue(
        call.clone(),
        "{}".into(),
        context,
        Utc::now() + TimeDelta::seconds(30),
    )
    .await?;
    a.cancel(&call).await?;
    assert_eq!(
        b.fulfill(&fx.journal, |_| async {
            panic!("cancelled call must not act")
        })
        .await?,
        None
    );
    assert_eq!(a.resume(&call).await?, Wait::Cancelled);
    assert_eq!(a.resume(&call).await?, Wait::Settled);
    Ok(())
}
