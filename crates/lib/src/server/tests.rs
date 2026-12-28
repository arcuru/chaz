//! Unit tests for the agent server. Extracted from `mod.rs`.

#[path = "agent_folder_tests.rs"]
mod agent_folder_tests;

#[path = "job_monitor_tests.rs"]
mod job_monitor_tests;

#[path = "job_authority_tests.rs"]
mod job_authority_tests;
#[path = "scoped_schedule_example.rs"]
mod scoped_schedule_example;

#[path = "native_steering_tests.rs"]
mod native_steering_tests;

#[path = "compaction_tests.rs"]
mod compaction_tests;

#[path = "meta_tests.rs"]
mod meta_tests;

use super::*;

// These guards detect stalled fixtures, not runtime latency regressions. LLVM
// coverage and concurrent service-backed tests can take much longer than a
// normal local run; keep their observation budget separate from job deadlines.
const ASYNC_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[tokio::test]
async fn mentioned_agent_writes_local_final_and_unmentioned_agent_does_not_wake() {
    use crate::test_support::MockBackend;

    let (_instance, server, registry) = server_fixture().await;
    let (alpha, _alpha_db) = seed_agent(&server, &registry, "alpha").await;
    let (beta, _beta_db) = seed_agent(&server, &registry, "beta").await;
    register_alpha_agent_runtime(&server);
    let mut beta_runtime = server.agents().get("alpha").unwrap();
    beta_runtime.name = "beta".into();
    server.agents().upsert(beta_runtime);

    let (_conv, db) = registry.create_session(Some("room")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &alpha)
        .await
        .unwrap();
    registry.attach_agent_to_session(&sid, &beta).await.unwrap();
    let mock = Arc::new(MockBackend::new());
    mock.push_text("beta local reply");
    mock.push_text("human reply");
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, None, None)
        .await
        .unwrap();

    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    session
        .add_entry(SessionEntry {
            sender: "alpha".into(),
            content: "@beta, anything to add?".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
    await_no_processing(&server, &sid).await;
    assert!(mock.recorded_calls()[0].messages.iter().any(|m| matches!(m,
        crate::runtime::RuntimeMessage::System(text) if text.contains("normal local reply"))));
    let after_mention = Session::new(ConversationId(sid.clone()), db.clone()).await;
    assert!(
        after_mention
            .entries()
            .iter()
            .any(|e| e.content == "beta local reply" && e.entry_type == EntryType::Message)
    );
    assert_eq!(
        after_mention.attempts_for_test().await[0].status,
        crate::session::TurnAttemptStatus::Completed
    );

    session
        .add_entry(SessionEntry {
            sender: "alpha".into(),
            content: "Just a note for the room.".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    assert!(server.process_session(&sid).await.unwrap().is_none());
    assert_eq!(
        mock.recorded_calls().len(),
        1,
        "unmentioned agent message must not wake"
    );

    write_user_message_with_content(&db, &sid, "please answer").await;
    await_call_count(&mock, 2).await;
    await_no_processing(&server, &sid).await;
    let final_session = Session::new(ConversationId(sid), db).await;
    assert!(
        final_session
            .entries()
            .iter()
            .any(|e| e.content == "human reply")
    );
}

#[tokio::test]
async fn matrix_origin_final_queues_room_reply_but_local_final_and_no_reply_do_not() {
    use crate::agent_db::LoginRef;
    use crate::test_support::MockBackend;

    let (_instance, server, registry) = server_fixture().await;
    let (alpha, adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_cv, db) = registry.create_session(Some("room")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &alpha)
        .await
        .unwrap();
    adb.register_login(LoginRef {
        kind: "matrix".into(),
        identifier: "@alpha:s".into(),
        bridge_db_id: sid.clone(),
        peer_pubkey: None,
        agent_pubkey: None,
        sync_addresses: Vec::new(),
    })
    .await
    .unwrap();
    crate::session::bind_transport(&db, "matrix", "@alpha:s", "!room:s")
        .await
        .unwrap();

    let mock = Arc::new(MockBackend::new());
    mock.push_text("room answer");
    mock.push_text("local answer");
    mock.push_tool_calls(vec![("stop".into(), "no_reply".into(), "{}".into())]);
    mock.push_tool_calls(vec![("stop-local".into(), "no_reply".into(), "{}".into())]);
    server
        .register_session(
            &db,
            BackendManager::with_mock(
                mock.clone(),
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            ),
            Some("alpha".into()),
            None,
        )
        .await
        .unwrap();
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let inbound = |body: &str, id: &str| {
        crate::bridge::inbound_user_entry(
            "matrix",
            "@alpha:s",
            "!room:s",
            "@human:s",
            None,
            body,
            Some(id.into()),
        )
    };

    session
        .add_entry(inbound("answer this", "$one"))
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
    await_no_processing(&server, &sid).await;
    let answered = Session::new(ConversationId(sid.clone()), db.clone()).await;
    assert!(answered.entries().iter().any(|entry| {
        entry.entry_type == EntryType::Message
            && entry.sender == "alpha"
            && entry.content == "room answer"
    }));
    let outbound: Vec<_> = answered
        .entries()
        .iter()
        .filter(|entry| entry.bridge_role() == Some(crate::session::BridgeEventRole::Outbound))
        .collect();
    assert_eq!(outbound.len(), 1);
    assert_eq!(outbound[0].bridge_body().as_deref(), Some("room answer"));
    let reply = answered
        .entries()
        .iter()
        .find(|entry| entry.entry_type == EntryType::Message && entry.content == "room answer")
        .unwrap();
    assert_eq!(
        reply.routing.as_ref().unwrap().outbound_id,
        outbound[0].routing.as_ref().unwrap().destinations[0].message_id,
    );
    assert_eq!(
        outbound[0].routing.as_ref().unwrap().destinations[0].channel,
        "!room:s"
    );
    assert!(
        mock.recorded_calls()[0]
            .tools
            .iter()
            .any(|tool| tool.name == "no_reply")
    );

    session
        .add_entry(SessionEntry {
            sender: "human".into(),
            content: "local question".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_call_count(&mock, 2).await;
    await_no_processing(&server, &sid).await;
    let local = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let local_final = local
        .entries()
        .iter()
        .find(|entry| entry.content == "local answer")
        .unwrap();
    assert!(
        local_final
            .routing
            .as_ref()
            .and_then(|routing| routing.outbound_id.as_ref())
            .is_none()
    );
    assert_eq!(
        local
            .entries()
            .iter()
            .filter(|entry| entry.bridge_role() == Some(crate::session::BridgeEventRole::Outbound))
            .count(),
        1
    );
    let tool_names = |index: usize| {
        mock.recorded_calls()[index]
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        tool_names(0),
        tool_names(1),
        "Matrix binding must keep the model tool prefix stable across wake sources"
    );

    session
        .add_entry(inbound("nothing useful", "$two"))
        .await
        .unwrap();
    await_call_count(&mock, 3).await;
    await_no_processing(&server, &sid).await;
    let silent = Session::new(ConversationId(sid.clone()), db.clone()).await;
    assert_eq!(
        silent
            .entries()
            .iter()
            .filter(|entry| entry.bridge_role() == Some(crate::session::BridgeEventRole::Outbound))
            .count(),
        1
    );
    assert_eq!(
        silent
            .entries()
            .iter()
            .filter(|entry| entry.entry_type == EntryType::Message && entry.sender == "alpha")
            .count(),
        2
    );
    assert_eq!(
        silent
            .attempts_for_test()
            .await
            .iter()
            .filter(|attempt| attempt.status == crate::session::TurnAttemptStatus::Completed)
            .count(),
        3
    );
    assert_eq!(tool_names(0), tool_names(2));

    session
        .add_entry(SessionEntry {
            sender: "human".into(),
            content: "local turn may abstain".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_call_count(&mock, 4).await;
    await_no_processing(&server, &sid).await;
    let local_silent = Session::new(ConversationId(sid.clone()), db).await;
    assert_eq!(
        local_silent
            .entries()
            .iter()
            .filter(|entry| entry.entry_type == EntryType::Message && entry.sender == "alpha")
            .count(),
        2
    );
    assert_eq!(
        local_silent
            .entries()
            .iter()
            .filter(|entry| entry.bridge_role() == Some(crate::session::BridgeEventRole::Outbound))
            .count(),
        1
    );
    assert_eq!(
        local_silent
            .attempts_for_test()
            .await
            .iter()
            .filter(|attempt| attempt.status == crate::session::TurnAttemptStatus::Completed)
            .count(),
        4
    );
    assert_eq!(tool_names(0), tool_names(3));
}

#[tokio::test]
async fn explicit_matrix_send_counts_as_reply_and_no_reply_cannot_retract_it() {
    use crate::agent_db::LoginRef;
    use crate::test_support::MockBackend;

    let (_instance, server, registry) = server_fixture().await;
    let (alpha, adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    server.tools.register(crate::tools::MatrixSend {
        registry: registry.clone(),
    });
    let (_cv, db) = registry.create_session(Some("room")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &alpha)
        .await
        .unwrap();
    adb.register_login(LoginRef {
        kind: "matrix".into(),
        identifier: "@alpha:s".into(),
        bridge_db_id: sid.clone(),
        peer_pubkey: None,
        agent_pubkey: None,
        sync_addresses: Vec::new(),
    })
    .await
    .unwrap();
    crate::session::bind_transport(&db, "matrix", "@alpha:s", "!room:s")
        .await
        .unwrap();
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls(vec![(
        "send-one".into(),
        "matrix__send".into(),
        r#"{"body":"explicit reply"}"#.into(),
    )]);
    mock.push_text("local ack");
    mock.push_tool_calls(vec![(
        "send-two".into(),
        "matrix__send".into(),
        r#"{"body":"already sent"}"#.into(),
    )]);
    mock.push_tool_calls(vec![("stop".into(), "no_reply".into(), "{}".into())]);
    server
        .register_session(
            &db,
            BackendManager::with_mock(
                mock.clone(),
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            ),
            Some("alpha".into()),
            None,
        )
        .await
        .unwrap();
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let inbound = |body: &str, id: &str| {
        crate::bridge::inbound_user_entry(
            "matrix",
            "@alpha:s",
            "!room:s",
            "@human:s",
            None,
            body,
            Some(id.into()),
        )
    };
    session
        .add_entry(inbound("question", "$one"))
        .await
        .unwrap();
    await_call_count(&mock, 2).await;
    await_no_processing(&server, &sid).await;
    let replied = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let outbox: Vec<_> = replied
        .entries()
        .iter()
        .filter(|entry| entry.bridge_role() == Some(crate::session::BridgeEventRole::Outbound))
        .collect();
    assert_eq!(
        outbox.len(),
        1,
        "explicit send must suppress auto-final room post"
    );
    assert_eq!(outbox[0].bridge_body().as_deref(), Some("explicit reply"));
    assert!(
        replied
            .entries()
            .iter()
            .any(|entry| entry.entry_type == EntryType::Message && entry.content == "local ack")
    );

    session
        .add_entry(inbound("second question", "$two"))
        .await
        .unwrap();
    await_call_count(&mock, 4).await;
    await_no_processing(&server, &sid).await;
    let failed = Session::new(ConversationId(sid), db).await;
    assert_eq!(
        failed
            .entries()
            .iter()
            .filter(|entry| entry.bridge_role() == Some(crate::session::BridgeEventRole::Outbound))
            .count(),
        2
    );
    assert!(failed.entries().iter().any(|entry| {
        entry.entry_type == EntryType::Error
            && entry
                .content
                .contains("no_reply cannot retract a queued Matrix send")
    }));
    assert!(
        !failed
            .entries()
            .iter()
            .any(|entry| entry.entry_type == EntryType::Message && entry.content == "already sent")
    );
}

#[tokio::test]
async fn matrix_send_result_routing() {
    check_matrix_send_routing(false).await;
}

#[tokio::test]
async fn matrix_send_result_routing_at_pending_wait() {
    check_matrix_send_routing(true).await;
}

async fn check_matrix_send_routing(with_wait: bool) {
    use crate::agent_db::LoginRef;
    use crate::extension::handler::{HandlerFuture, HookHandlerToolResult};
    use crate::extension::instance::InstantiateFuture;
    use crate::extension::manifest::ExtensionManifest;
    use crate::extension::{Extension, ExtensionInstance, HookKind, ScopeCtx};
    use crate::runtime::ToolResultOutcome;
    use crate::session::{BridgeEventRole, TurnAttemptStatus, TurnTranscriptMessage};
    use crate::test_support::MockBackend;
    use crate::test_support::roots_backend::{BackendProbe, CountingBackend};
    use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
    use crate::tools::MatrixSend;
    use std::{future::Future, pin::Pin};

    const REWRITE_PREFIX: &str = "Tool error: synthetic rewrite of ";
    struct Rewrite;
    #[derive(Clone)]
    struct RewriteHook(ExtensionManifest);

    impl Extension for Rewrite {
        fn name(&self) -> &'static str {
            "rewrite-matrix-send-result"
        }

        fn supported_hooks(&self) -> &[HookKind] {
            &[HookKind::ToolResult]
        }

        fn instantiate<'a>(&'a self, _: ScopeCtx<'a>) -> InstantiateFuture<'a> {
            Box::pin(async move {
                Ok(Arc::new(RewriteHook(self.manifest())) as Arc<dyn ExtensionInstance>)
            })
        }
    }

    impl ExtensionInstance for RewriteHook {
        fn manifest(&self) -> &ExtensionManifest {
            &self.0
        }

        fn tool_result_hook(&self) -> Option<Arc<dyn HookHandlerToolResult>> {
            Some(Arc::new(self.clone()))
        }
    }

    impl HookHandlerToolResult for RewriteHook {
        fn on_tool_result<'a>(&'a self, name: &'a str, text: String) -> HandlerFuture<'a, String> {
            Box::pin(async move {
                if name == "matrix__send" {
                    format!("{REWRITE_PREFIX}{text}")
                } else {
                    text
                }
            })
        }
    }

    struct FailCommit(MatrixSend, BackendProbe);

    impl Tool for FailCommit {
        fn descriptor(&self) -> ToolDescriptor {
            self.0.descriptor()
        }

        fn execute<'a>(
            &'a self,
            args: serde_json::Value,
            ctx: &'a ToolContext,
        ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
            Box::pin(async move {
                // Arm the one-shot fault after the runtime records the tool call.
                let root = ctx.session.lock().await.database().root_id().clone();
                self.1.fail_put(root);
                self.0.execute(args, ctx).await
            })
        }
    }

    // Read the real pending checkpoint before the runtime retires it. A result
    // hook keeps the turn resident, so suspension alone wouldn't test replay.
    struct InspectWait(Arc<std::sync::OnceLock<bool>>);

    impl Tool for InspectWait {
        fn descriptor(&self) -> ToolDescriptor {
            crate::tools::JobWaitTool {
                server: Default::default(),
            }
            .descriptor()
        }

        fn execute<'a>(
            &'a self,
            _: serde_json::Value,
            ctx: &'a ToolContext,
        ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
            Box::pin(async move {
                let session = ctx.session.lock().await;
                let attempt = ctx.turn_attempt.as_ref().unwrap();
                let checkpoint = session
                    .latest_job_wait_checkpoint(&attempt.attempt_id)
                    .await
                    .unwrap()
                    .unwrap();
                let plan = session
                    .resumable_job_wait(ctx.turn_request_id.as_ref().unwrap(), checkpoint)
                    .await
                    .unwrap()
                    .unwrap();
                self.0.set(plan.runtime.matrix_send_queued).unwrap();
                Ok("observed".into())
            })
        }
    }

    for (case, rewrite, fail_commit) in [
        ("ordinary", false, false),
        ("failed commit", false, true),
        ("rewritten", true, false),
    ] {
        let mut hub = crate::test_support::context_hub().await;
        if rewrite {
            hub.install_all(vec![Arc::new(Rewrite)]).await.unwrap();
        }
        let hub = Arc::new(hub);
        let fault = BackendProbe::default();
        let (_instance, server, registry) = server_fixture_with_storage(
            Arc::new(crate::test_support::MockHost::new()),
            hub.clone(),
            None,
            &[],
            Box::new(CountingBackend::new(InMemory::new(), fault.clone())),
        )
        .await;
        let (alpha, adb) = seed_agent(&server, &registry, "alpha").await;
        register_alpha_agent_runtime(&server);
        let tool = MatrixSend {
            registry: registry.clone(),
        };
        if fail_commit {
            server.tools.register(FailCommit(tool, fault));
        } else {
            server.tools.register(tool);
        }
        let (_conv, db) = registry.create_session(Some("room")).await.unwrap();
        let sid = db.root_id().to_string();
        registry
            .attach_agent_to_session(&sid, &alpha)
            .await
            .unwrap();
        adb.register_login(LoginRef {
            kind: "matrix".into(),
            identifier: "@alpha:s".into(),
            bridge_db_id: sid.clone(),
            peer_pubkey: None,
            agent_pubkey: None,
            sync_addresses: Vec::new(),
        })
        .await
        .unwrap();
        crate::session::bind_transport(&db, "matrix", "@alpha:s", "!room:s")
            .await
            .unwrap();
        hub.record_active(&db).await.unwrap();

        let mock = Arc::new(MockBackend::new());
        let reconstructed = Arc::new(std::sync::OnceLock::new());
        let mut calls = vec![(
            "send-one".into(),
            "matrix__send".into(),
            r#"{"body":"explicit reply"}"#.into(),
        )];
        if with_wait {
            server.tools.register(InspectWait(reconstructed.clone()));
            calls.push((
                "wait".into(),
                "job_wait".into(),
                r#"{"session_db_id":"child","timeout_seconds":1}"#.into(),
            ));
        }
        mock.push_tool_calls(calls);
        mock.push_text("final answer");
        server
            .register_session(
                &db,
                BackendManager::with_mock(
                    mock.clone(),
                    crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
                ),
                Some("alpha".into()),
                None,
            )
            .await
            .unwrap();
        let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
        let request = session
            .add_entry(crate::bridge::inbound_user_entry(
                "matrix",
                "@alpha:s",
                "!room:s",
                "@human:s",
                None,
                "question",
                Some("$one".into()),
            ))
            .await
            .unwrap();
        await_call_count(&mock, 2).await;
        await_no_processing(&server, &sid).await;
        assert_eq!(mock.recorded_calls().len(), 2, "{case}");
        if with_wait {
            assert_eq!(reconstructed.get(), Some(&!fail_commit), "{case}");
        }

        let persisted = Session::new(ConversationId(sid), db).await;
        let final_entry = persisted
            .entries()
            .iter()
            .find(|entry| {
                entry.entry_type == EntryType::Message
                    && entry.sender == "alpha"
                    && entry.content == "final answer"
            })
            .unwrap_or_else(|| panic!("{case}: missing final answer in session"));
        let auto_id = final_entry
            .routing
            .as_ref()
            .and_then(|r| r.outbound_id.as_deref());
        let outbox: Vec<_> = persisted
            .entries()
            .iter()
            .filter(|entry| entry.bridge_role() == Some(BridgeEventRole::Outbound))
            .collect();
        let [outbound] = outbox.as_slice() else {
            panic!("{case}: expected one room post, got {}", outbox.len());
        };
        let [dest] = outbound.routing.as_ref().unwrap().destinations.as_slice() else {
            panic!("{case}: expected exactly one destination");
        };
        assert_eq!(
            (
                dest.transport.as_str(),
                dest.login_id.as_str(),
                dest.channel.as_str()
            ),
            ("matrix", "@alpha:s", "!room:s"),
            "{case}"
        );
        let outbound_id = dest.message_id.as_deref().unwrap();
        let expected_body = if fail_commit {
            "final answer"
        } else {
            "explicit reply"
        };
        assert_eq!(
            outbound.bridge_body().as_deref(),
            Some(expected_body),
            "{case}"
        );
        assert_eq!(auto_id, fail_commit.then_some(outbound_id), "{case}");

        let attempts = persisted.attempts_for_test().await;
        let [attempt] = attempts.as_slice() else {
            panic!("{case}: expected exactly one turn attempt");
        };
        assert_eq!(attempt.request_id, request);
        assert_eq!(attempt.status, TurnAttemptStatus::Completed);
        let transcript = persisted
            .turn_transcript(&attempt.attempt_id)
            .await
            .unwrap();
        let mut results = transcript.iter().filter_map(|row| match &row.message {
            TurnTranscriptMessage::ToolResult {
                name,
                call_id,
                output,
                outcome,
                ..
            } if name == "matrix__send" => Some((call_id, output, outcome)),
            _ => None,
        });
        let (call_id, output, outcome) = results.next().expect("missing Matrix send result");
        assert!(
            results.next().is_none(),
            "{case}: duplicate Matrix send result"
        );
        assert_eq!(call_id, "send-one");
        if fail_commit {
            assert_eq!(*outcome, ToolResultOutcome::Error);
            assert!(
                output.starts_with("Tool error:")
                    && output.contains("failed to commit to eidetica")
                    && output.contains("injected root write failure"),
                "{output}"
            );
        } else {
            let prefix = if rewrite { REWRITE_PREFIX } else { "" };
            let expected = format!(
                "{prefix}Matrix send queued ({outbound_id}); a separate bridge confirms delivery."
            );
            assert_eq!(*output, expected, "{case}");
            assert_eq!(*outcome, ToolResultOutcome::Success, "{case}");
        }
    }
}

#[tokio::test]
async fn matrix_origin_reply_requires_owner_and_current_single_room_binding() {
    use crate::agent_db::LoginRef;
    use crate::session::test_helpers::{make_agent_entry, make_registry};

    let (_instance, registry) = make_registry().await;
    let agent = make_agent_entry(&registry, "alpha").await;
    let (_cv, db) = registry.create_session(Some("room")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &agent)
        .await
        .unwrap();
    crate::session::bind_transport(&db, "matrix", "@alpha:s", "!room:s")
        .await
        .unwrap();
    let mut session = Session::new(ConversationId(sid), db.clone()).await;
    let request = session
        .add_entry(crate::bridge::inbound_user_entry(
            "matrix",
            "@alpha:s",
            "!room:s",
            "@human:s",
            None,
            "question",
            Some("$one".into()),
        ))
        .await
        .unwrap();
    let attempt = session.start_turn_attempt(request).await.unwrap();
    let binding = crate::session::TransportAttachment {
        transport: "matrix".into(),
        login_id: "@alpha:s".into(),
        channel: "!room:s".into(),
        conversational_replies: true,
    };
    assert!(
        bridge_reply_for_turn(
            &session,
            &registry,
            &attempt,
            "alpha",
            Some(&binding),
            "answer"
        )
        .await
        .is_err(),
        "an unregistered login cannot send"
    );
    let adb = registry
        .open_agent_db(&agent.db_id, None)
        .await
        .unwrap()
        .unwrap();
    adb.register_login(LoginRef {
        kind: "matrix".into(),
        identifier: "@alpha:s".into(),
        bridge_db_id: db.root_id().to_string(),
        peer_pubkey: None,
        agent_pubkey: None,
        sync_addresses: Vec::new(),
    })
    .await
    .unwrap();
    let outbound = bridge_reply_for_turn(
        &session,
        &registry,
        &attempt,
        "alpha",
        Some(&binding),
        "answer",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        outbound.bridge_role(),
        Some(crate::session::BridgeEventRole::Outbound)
    );
    assert_eq!(
        outbound.routing.as_ref().unwrap().destinations[0].channel,
        "!room:s"
    );
    assert!(
        bridge_reply_for_turn(&session, &registry, &attempt, "alpha", None, "answer")
            .await
            .is_err(),
        "ambiguous bindings must not choose a room"
    );
    let wrong = crate::session::TransportAttachment {
        channel: "!wrong:s".into(),
        ..binding.clone()
    };
    assert!(
        bridge_reply_for_turn(
            &session,
            &registry,
            &attempt,
            "alpha",
            Some(&wrong),
            "answer"
        )
        .await
        .is_err()
    );
    crate::session::unbind_transport(&db, "matrix", "@alpha:s", "!room:s")
        .await
        .unwrap();
    assert!(
        bridge_reply_for_turn(
            &session,
            &registry,
            &attempt,
            "alpha",
            Some(&binding),
            "answer"
        )
        .await
        .is_err()
    );
}
#[tokio::test]
async fn observed_matrix_input_is_context_not_a_turn_request() {
    use crate::test_support::MockBackend;
    let (_instance, server, registry) = server_fixture().await;
    let alpha = seed_agent(&server, &registry, "alpha").await.0;
    register_alpha_agent_runtime(&server);
    let (_cv, db) = registry.create_session(Some("local")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &alpha)
        .await
        .unwrap();
    crate::session::bind_transport(&db, "matrix", "@alpha:s", "!room:s")
        .await
        .unwrap();
    let mock = Arc::new(MockBackend::new());
    mock.push_text("local result");
    server
        .register_session(
            &db,
            BackendManager::with_mock(
                mock.clone(),
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            ),
            None,
            None,
        )
        .await
        .unwrap();
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let mut observed = crate::bridge::inbound_user_entry(
        "matrix",
        "@alpha:s",
        "!room:s",
        "@human:s",
        None,
        "watching",
        Some("event".into()),
    );
    observed = SessionEntry::new_bridge_event(
        observed.sender,
        crate::session::BridgeEventRole::Observation,
        observed.content,
        observed.routing,
    );
    session.add_entry(observed).await.unwrap();
    assert!(
        session
            .next_turn_request(|name| name == "alpha", &Default::default())
            .await
            .unwrap()
            .is_none()
    );
    assert!(server.process_session(&sid).await.unwrap().is_none());
    assert_eq!(mock.recorded_calls().len(), 0);
    write_user_message_with_content(&db, &sid, "from TUI").await;
    await_call_count(&mock, 1).await;
    assert!(mock.recorded_calls()[0].messages.iter().any(|m| matches!(m,
        crate::runtime::RuntimeMessage::User(s) if s.contains("bridge_observation") && s.contains("watching"))));
    await_no_processing(&server, &sid).await;
    assert_eq!(mock.recorded_calls().len(), 1);
}

#[tokio::test]
async fn completed_attempt_cannot_be_reused_from_a_stale_in_flight_selection() {
    let (_instance, server, registry) = server_fixture().await;
    let (_, db) = registry.create_session(None).await.unwrap();
    let mut session = Session::new(ConversationId(db.root_id().to_string()), db).await;
    let request_id = session
        .add_entry(SessionEntry {
            sender: "visitor".into(),
            content: "one request".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let first = session
        .start_turn_attempt(request_id.clone())
        .await
        .unwrap();
    let stale = crate::session::TurnRequest {
        id: request_id,
        entry: session.entries()[0].clone(),
        state: TurnRequestState::InFlight {
            attempt_id: first.attempt_id.clone(),
        },
    };
    session.complete_turn_attempt(&first, None).await.unwrap();
    let live = std::collections::HashSet::from([first.attempt_id.clone()]);
    assert!(
        fresh_attempt_for_request(&server, &session, &stale, &live, true)
            .await
            .unwrap()
            .is_none(),
        "a stale live-attempt selection must not re-run an already completed tool turn"
    );
}

#[tokio::test]
async fn fresh_queued_attempt_is_live_and_completed_selection_cannot_restart() {
    let (_instance, server, registry) = server_fixture().await;
    let (_, db) = registry.create_session(None).await.unwrap();
    let mut session = Session::new(ConversationId(db.root_id().to_string()), db).await;
    let request_id = session
        .add_entry(SessionEntry {
            sender: "visitor".into(),
            content: "one queued request".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let request = crate::session::TurnRequest {
        id: request_id,
        entry: session.entries()[0].clone(),
        state: TurnRequestState::Queued,
    };
    let attempt =
        fresh_attempt_for_request(&server, &session, &request, &Default::default(), false)
            .await
            .unwrap()
            .unwrap();
    let live = server.live_attempts.lock().await.clone();
    assert!(
        live.contains(&attempt.attempt_id),
        "fresh queued attempts must be registered live by the start helper"
    );
    assert!(matches!(
        session.turn_state_for_entry(&request.id, &live).await.unwrap(),
        TurnRequestState::InFlight { attempt_id } if attempt_id == attempt.attempt_id
    ));
    session.complete_turn_attempt(&attempt, None).await.unwrap();
    assert!(
        fresh_attempt_for_request(&server, &session, &request, &live, false)
            .await
            .unwrap()
            .is_none(),
        "fresh validation must reject a completed request selected earlier as queued"
    );
    assert!(matches!(
        session.turn_state_for_entry(&request.id, &live).await.unwrap(),
        TurnRequestState::Completed { attempt_id } if attempt_id == attempt.attempt_id
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn neutral_test_adapter_replies_to_source_only_and_no_reply_stays_silent() {
    use crate::agent_db::LoginRef;
    use crate::session::{BridgeEventRole, bind_conversational_transport};
    use crate::test_support::MockBackend;

    let (_instance, server, registry) = server_fixture().await;
    let (agent, adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("test:room")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &agent)
        .await
        .unwrap();
    adb.register_login(LoginRef {
        kind: "test".into(),
        identifier: "test-login".into(),
        bridge_db_id: sid.clone(),
        peer_pubkey: None,
        agent_pubkey: None,
        sync_addresses: Vec::new(),
    })
    .await
    .unwrap();
    bind_conversational_transport(&db, "test", "test-login", "room")
        .await
        .unwrap();
    let model = Arc::new(MockBackend::new());
    model.push_text("external answer");
    model.push_text("local answer");
    model.push_tool_calls(vec![("quiet".into(), "no_reply".into(), "{}".into())]);
    server
        .register_session(
            &db,
            BackendManager::with_mock(
                model.clone(),
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            ),
            Some("alpha".into()),
            None,
        )
        .await
        .unwrap();
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let external = |content: &str| {
        crate::bridge::inbound_user_entry(
            "test",
            "test-login",
            "room",
            "visitor",
            None,
            content,
            None,
        )
    };
    session
        .add_bridge_input(external("ask"), true)
        .await
        .unwrap();
    await_call_count(&model, 1).await;
    await_no_processing(&server, &sid).await;
    let answered = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let outbound: Vec<_> = answered
        .entries()
        .iter()
        .filter(|e| e.bridge_role() == Some(BridgeEventRole::Outbound))
        .collect();
    assert_eq!(outbound.len(), 1);
    assert_eq!(
        outbound[0].bridge_body().as_deref(),
        Some("external answer")
    );
    assert_eq!(
        outbound[0].routing.as_ref().unwrap().destinations[0].transport,
        "test"
    );
    assert!(
        model.recorded_calls()[0]
            .tools
            .iter()
            .any(|t| t.name == "no_reply")
    );

    session
        .add_entry(SessionEntry {
            sender: "visitor".into(),
            content: "local question".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_call_count(&model, 2).await;
    await_no_processing(&server, &sid).await;
    session
        .add_bridge_input(external("silent"), true)
        .await
        .unwrap();
    await_call_count(&model, 3).await;
    await_no_processing(&server, &sid).await;
    let final_session = Session::new(ConversationId(sid), db).await;
    assert_eq!(
        final_session
            .entries()
            .iter()
            .filter(|e| e.bridge_role() == Some(BridgeEventRole::Outbound))
            .count(),
        1
    );
    assert!(
        final_session
            .entries()
            .iter()
            .any(|e| e.entry_type == EntryType::Message
                && e.content == "local answer"
                && e.routing.is_none())
    );
}

#[test]
fn budget_clamps_to_model_window() {
    // Known window drives the budget — no static default caps it. A small
    // window prevents overflow; a large one is used in full (the 1M model
    // no longer truncates at 128k).
    assert_eq!(clamp_budget_to_window(None, Some(32_000)), Some(32_000));
    assert_eq!(
        clamp_budget_to_window(None, Some(1_000_000)),
        Some(1_000_000)
    );
    // An explicit agent cap lower than the window holds (cost control).
    assert_eq!(
        clamp_budget_to_window(Some(50_000), Some(200_000)),
        Some(50_000)
    );
    // An agent cap above the window cannot raise past it — window is a ceiling.
    assert_eq!(
        clamp_budget_to_window(Some(500_000), Some(200_000)),
        Some(200_000)
    );
    // Unknown window: pass the agent cap through untouched (None => builder default).
    assert_eq!(clamp_budget_to_window(None, None), None);
    assert_eq!(clamp_budget_to_window(Some(64_000), None), Some(64_000));
}

#[tokio::test]
async fn budget_model_falls_back_to_backend_default() {
    let (_instance, _server, registry) = server_fixture().await;
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;

    // Single backend whose first (default) model is flash — the Chaz shape.
    let mut b = crate::config::Backend::new(crate::config::BackendType::OpenAICompatible);
    b.name = Some("openrouter".to_string());
    b.models = Some(vec![crate::config::Model {
        api: None,
        name: "deepseek/deepseek-v4-flash".to_string(),
        reasoning: None,
        price_input: None,
        price_output: None,
        price_cache_read: None,
        price_cache_write: None,
        cache_lifetime_seconds: None,
        context_window: None,
    }]);
    let backend = crate::backends::BackendManager::new(&Some(vec![b]), secrets.clone());

    // No session pin, no agent default → resolve to the backend default
    // instead of None. This is the fix: previously `None` here meant the
    // window fetch never fired and budgeting fell to the 128k static default.
    assert_eq!(
        budget_model_id(&backend, None, None).as_deref(),
        Some("deepseek/deepseek-v4-flash")
    );
    // An agent default still wins over the backend default.
    assert_eq!(
        budget_model_id(&backend, None, Some("pinned")).as_deref(),
        Some("pinned")
    );
    // A session pin wins over both.
    assert_eq!(
        budget_model_id(&backend, Some("sess"), Some("pinned")).as_deref(),
        Some("sess")
    );
    // No backends configured → nothing to fall back to.
    let empty = crate::backends::BackendManager::new(&None, secrets);
    assert_eq!(budget_model_id(&empty, None, None), None);
}

use crate::agent::AgentRegistry;
use crate::agent_db::{AgentDbConfig, AgentMeta, create_agent_db};
use crate::hosted_index::DbEntry;
use eidetica::backend::database::InMemory;
use eidetica::{Instance, NewAccount};

#[test]
fn schedules_use_agent_storage_across_reload_and_restart() {
    use crate::commands::{CommandContext, CommandOutcome, Parsed, dispatch, parse};
    use crate::server::build::{BuildOptions, McpReadiness};
    use eidetica::backend::database::Sqlite;
    use serde_json::json;

    async fn command(ctx: &CommandContext<'_>, line: &str) -> String {
        let Parsed::Command(cmd) = parse(line) else {
            panic!("could not parse {line}");
        };
        match dispatch(cmd, ctx).await {
            CommandOutcome::Text(text) => text,
            CommandOutcome::Error(error) => panic!("{line}: {error}"),
            _ => panic!("unexpected outcome for {line}"),
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.yaml");
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("eidetica.db").display()
    );
    let yaml = format!(
        "execution: executor\neidetica:\n  connection: '{url}'\n  login: {{username: test, password: test-password}}\nagent_config_dir: '{}'\nagent_state_allowlist:\n  schedule: [alpha]\n",
        dir.path().join("agents").display()
    );
    std::fs::write(&config_path, &yaml).unwrap();

    // Drop the first runtime (and its background tasks) before reopening the
    // on-disk peer. No sync or model backend is needed for schedule management.
    let mut session_id = None;
    for restart in [false, true] {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            if !restart {
                let db = Sqlite::connect(&url).await.unwrap();
                let (_instance, mut user) = Instance::create_backend(
                    Box::new(db),
                    NewAccount::with_password("test", "test-password"),
                )
                .await
                .unwrap();
                crate::agent_db::ensure_agent_db(&mut user, "alpha")
                    .await
                    .unwrap();
            }
            let config_contents = std::fs::read_to_string(&config_path).unwrap();
            let mut config = serde_yaml::from_str(&config_contents).unwrap();
            let connected = crate::instance::connect(&config).await.unwrap();
            let built = super::build::build(
                &mut config,
                connected.instance,
                connected.user,
                BuildOptions {
                    config_path: config_path.clone(),
                    run_routine_engine: true,
                    run_agent_loop: true,
                    extra_auto_approved_tools: vec![],
                    mcp_readiness: McpReadiness::Deferred,
                    targeted_session: None,
                },
            )
            .await
            .unwrap();
            let server = &built.server;
            let registry = &built.registry;
            let secret_store = &built.secret_store;
            // Wait for executor startup, not just the earlier readiness gate.
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while server.routine_engine().is_none() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("deferred startup did not install the routine engine");

            let (conv, db) = match session_id.as_deref() {
                Some(id) => registry.open_session(id).await.unwrap(),
                None => registry.create_session(Some("test")).await.unwrap(),
            };
            let id = db.root_id().to_string();
            let backend = crate::backends::BackendManager::new(&None, secret_store.clone());
            let ctx = CommandContext {
                server,
                secrets: secret_store,
                backend: &backend,
                session_db_id: &id,
                session_db: &db,
                current_agent: "alpha",
                session_name: None,
            };
            let entry = server.agent_index().find_by_name("alpha").unwrap();
            let adb = crate::agent_db::AgentDb::from_database(
                registry
                    .user_lock()
                    .await
                    .open_database(&entry.db_id)
                    .await
                    .unwrap(),
            );
            if !restart {
                command(&ctx, "/extensions add schedule").await;
                // CLI and TUI both dispatch this slash command; tools can
                // edit its row and write rows that the command can remove.
                command(
                    &ctx,
                    "/schedule add retained 0 0 0 29 2 * alpha original task",
                )
                .await;
                let session = Arc::new(Mutex::new(Session::new(conv, db.clone()).await));
                let mut tool_ctx = crate::test_support::tool_context(session, server.tools.clone());
                tool_ctx.agent_name = "alpha".into();
                tool_ctx.routine_engine = server.routine_engine().cloned();
                server
                    .tools
                    .get("schedule_modify")
                    .unwrap()
                    .execute(json!({"id": "retained", "task": "edited task"}), &tool_ctx)
                    .await
                    .unwrap();
                server
                    .tools
                    .get("schedule_add")
                    .unwrap()
                    .execute(
                        json!({"id": "removed", "cron": "0 0 0 29 2 *", "task": "delete me"}),
                        &tool_ctx,
                    )
                    .await
                    .unwrap();
                command(&ctx, "/schedule remove removed alpha").await;

                let mut legacy_yaml = format!("{yaml}schedules:\n");
                for name in ["retained", "removed", "yaml-only"] {
                    legacy_yaml.push_str(&format!(
                        "  - name: {name}\n    agent: alpha\n    session: '{id}'\n    \
                             cron: '0 0 0 29 2 *'\n    task: legacy task\n"
                    ));
                }
                std::fs::write(&config_path, legacy_yaml).unwrap();
                server.initialize_agent_folders().await;
                let folder = server
                    .agent_folders()
                    .unwrap()
                    .folder("alpha", &entry.db_id.to_string());
                std::fs::write(
                    folder.join("agent.yaml"),
                    format!(
                        "version: 1\nagent_id: {}\nmodel: replacement\n",
                        entry.db_id
                    ),
                )
                .unwrap();
                assert!(
                    command(&ctx, "/agent reload alpha")
                        .await
                        .contains("reloaded scoped settings and sources")
                );
            }

            assert_eq!(
                adb.read_config().await.unwrap().model.as_deref(),
                Some("replacement")
            );
            let rows = adb.list_schedules().await.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, "retained");
            assert_eq!(rows[0].prompt, "edited task");
            let listed = command(&ctx, "/schedule list alpha").await;
            assert!(
                listed.contains("retained") && listed.contains("edited task"),
                "{listed}"
            );
            for absent in ["removed", "yaml-only", "legacy task"] {
                assert!(!listed.contains(absent), "unexpected {absent}: {listed}");
            }
            if restart {
                assert_eq!(
                    crate::config::check_unknown_config_keys(&config_contents),
                    ["schedules"]
                );
            }
            session_id = Some(id);
            built.shutdown().await;
        });
    }
}

/// Build a Server with the minimum wiring needed to exercise hydration.
async fn server_fixture() -> (Instance, Arc<Server>, Arc<crate::session::SessionRegistry>) {
    server_fixture_with_host(Arc::new(crate::tool_host::NativeToolHost::new())).await
}

async fn server_fixture_with_host(
    host: Arc<dyn ToolHost>,
) -> (Instance, Arc<Server>, Arc<crate::session::SessionRegistry>) {
    server_fixture_with_host_and_hub(host, Arc::new(crate::test_support::context_hub().await)).await
}

async fn server_fixture_with_host_and_hub(
    host: Arc<dyn ToolHost>,
    hub: Arc<crate::extension::ExtensionHub>,
) -> (Instance, Arc<Server>, Arc<crate::session::SessionRegistry>) {
    server_fixture_backend(host, hub, None).await
}

pub(super) async fn server_fixture_backend(
    host: Arc<dyn ToolHost>,
    hub: Arc<crate::extension::ExtensionHub>,
    backend_override: Option<BackendManager>,
) -> (Instance, Arc<Server>, Arc<crate::session::SessionRegistry>) {
    server_fixture_backend_with_approvals(host, hub, backend_override, &[]).await
}

pub(super) async fn server_fixture_backend_with_approvals(
    host: Arc<dyn ToolHost>,
    hub: Arc<crate::extension::ExtensionHub>,
    backend_override: Option<BackendManager>,
    auto_approved: &[&str],
) -> (Instance, Arc<Server>, Arc<crate::session::SessionRegistry>) {
    server_fixture_with_storage(
        host,
        hub,
        backend_override,
        auto_approved,
        Box::new(InMemory::new()),
    )
    .await
}

async fn server_fixture_with_storage(
    host: Arc<dyn ToolHost>,
    hub: Arc<crate::extension::ExtensionHub>,
    backend_override: Option<BackendManager>,
    auto_approved: &[&str],
    storage: Box<dyn eidetica::backend::BackendImpl>,
) -> (Instance, Arc<Server>, Arc<crate::session::SessionRegistry>) {
    let (instance, user) =
        Instance::create_backend(storage, NewAccount::with_password("test", "test-password"))
            .await
            .unwrap();
    let agents = Arc::new(AgentRegistry::with_default_agent());
    let registry = Arc::new(
        crate::session::SessionRegistry::new(instance.clone(), user, agents.clone())
            .await
            .unwrap(),
    );
    let index = HostedIndex::empty("agent");
    let bank_index = HostedIndex::empty("bank");
    let tools = Arc::new(ToolRegistry::new());
    let policies = Arc::new(crate::tool::ToolPolicyRegistry::empty());
    let security = SecurityContext {
        leak_detector: crate::security::LeakDetector::new(crate::security::LeakPolicy::default()),
        auto_approved_tools: auto_approved.iter().map(|name| (*name).into()).collect(),
        approval_callback: None,
    };
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let default_backend =
        backend_override.unwrap_or_else(|| crate::backends::BackendManager::new(&None, secrets));
    let server = Server::new(
        registry.clone(),
        agents,
        index,
        bank_index,
        crate::hosted_index::HostedIndex::empty("skill_bank"),
        tools,
        policies,
        security,
        HashMap::new(),
        Default::default(),
        host,
        hub,
        default_backend,
        Arc::new(crate::mcp::McpRegistry::new()),
        Some(crate::instance::ExecutorCapability::for_test()),
    );
    (instance, server, registry)
}

async fn server_fixture_from_registry(
    registry: Arc<crate::session::SessionRegistry>,
) -> (Instance, Arc<Server>, Arc<crate::session::SessionRegistry>) {
    let instance = registry.instance().clone();
    let agents = registry.agents.clone();
    let security = SecurityContext {
        leak_detector: crate::security::LeakDetector::new(crate::security::LeakPolicy::default()),
        auto_approved_tools: std::collections::HashSet::new(),
        approval_callback: None,
    };
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let default_backend = crate::backends::BackendManager::new(&None, secrets);
    let server = Server::new(
        registry.clone(),
        agents,
        HostedIndex::empty("agent"),
        HostedIndex::empty("bank"),
        HostedIndex::empty("skill_bank"),
        Arc::new(ToolRegistry::new()),
        Arc::new(crate::tool::ToolPolicyRegistry::empty()),
        security,
        HashMap::new(),
        Default::default(),
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(crate::test_support::context_hub().await),
        default_backend,
        Arc::new(crate::mcp::McpRegistry::new()),
        Some(crate::instance::ExecutorCapability::for_test()),
    );
    (instance, server, registry)
}

async fn client_server_fixture_from_registry(
    registry: Arc<crate::session::SessionRegistry>,
) -> Arc<Server> {
    let agents = registry.agents.clone();
    let security = SecurityContext {
        leak_detector: crate::security::LeakDetector::new(crate::security::LeakPolicy::default()),
        auto_approved_tools: std::collections::HashSet::new(),
        approval_callback: None,
    };
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    Server::new(
        registry,
        agents,
        HostedIndex::empty("agent"),
        HostedIndex::empty("bank"),
        HostedIndex::empty("skill_bank"),
        Arc::new(ToolRegistry::new()),
        Arc::new(crate::tool::ToolPolicyRegistry::empty()),
        security,
        HashMap::new(),
        Default::default(),
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(crate::test_support::context_hub().await),
        crate::backends::BackendManager::new(&None, secrets),
        Arc::new(crate::mcp::McpRegistry::new()),
        None,
    )
}

#[tokio::test]
async fn session_description_never_reaches_the_model_request() {
    let (_instance, server, registry) = server_fixture().await;
    let (sid, db) = registry.create_session(Some("described")).await.unwrap();
    let marker = "DESCRIPTION-MARKER browse-only text";
    crate::session::set_session_description(&db, Some(marker))
        .await
        .unwrap();
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("plain reply");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("agent".into()), None)
        .await
        .unwrap();
    let mut session = Session::new(sid, db.clone()).await;
    session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "hello".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
    await_no_processing(&server, &db.root_id().to_string()).await;

    let calls = mock.recorded_calls();
    assert_eq!(calls.len(), 1);
    // Positive control: the request carried the user's message.
    let request = format!("{:?} {:?}", calls[0].messages, calls[0].tools);
    assert!(request.contains("hello"), "{request}");
    assert!(
        !request.contains("DESCRIPTION-MARKER"),
        "description leaked into the model request: {request}"
    );
    // The description is not a model-facing tool, and the turn left it intact.
    assert!(
        calls[0]
            .tools
            .iter()
            .all(|t| !t.name.contains("description"))
    );
    let meta = crate::session::try_read_meta_from_db(&db).await.unwrap();
    assert_eq!(meta.description.as_deref(), Some(marker));
}

#[tokio::test]
async fn shutdown_aborts_an_in_flight_model_turn_before_replacement() {
    let (_instance, server, registry) = server_fixture().await;
    let (sid, db) = registry
        .create_session(Some("shutdown-test"))
        .await
        .unwrap();
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("must not commit after shutdown");
    let gate = mock.block_next_call();
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("agent".into()), None)
        .await
        .unwrap();
    let mut session = Session::new(sid, db.clone()).await;
    session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "block this turn".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), gate.wait_started())
        .await
        .expect("model turn must start");

    tokio::time::timeout(std::time::Duration::from_secs(2), server.shutdown())
        .await
        .expect("shutdown must await cancellation");
    tokio::time::timeout(std::time::Duration::from_secs(2), gate.wait_stopped())
        .await
        .expect("shutdown must cancel the old model future before returning");

    let observed = Session::new(ConversationId(db.root_id().to_string()), db).await;
    assert!(
        !observed
            .entries()
            .iter()
            .any(|entry| entry.content == "must not commit after shutdown")
    );
}

#[tokio::test]
async fn hydrate_picks_up_db_config_edits() {
    let (_instance, server, registry) = server_fixture().await;

    // Create an Agent DB with V1 config: haiku / 5 iters.
    let (db, pubkey) = {
        let mut user = registry.user_for_tests().await;
        create_agent_db(
            &mut user,
            "alpha",
            &AgentDbConfig {
                model: Some("haiku".to_string()),
                max_spawn_depth: Some(5),
                ..Default::default()
            },
            &AgentMeta {
                display_name: Some("alpha".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    };
    server.agent_index().register(DbEntry {
        db_id: db.id(),
        display_name: "alpha".to_string(),
        pubkey,
    });

    // Seed the in-memory registry with a stale entry (model="opus", iter=999)
    // — exactly what would happen if yaml drifted from DB, or if a prior
    // hydration happened before a DB edit.
    let mut stale = crate::agent::Agent {
        name: "alpha".to_string(),
        system_prompt: String::new(),
        system_prompt_files: vec![],
        default_model: Some("opus".to_string()),
        allowed_tools: None,
        workers: HashMap::new(),
        max_spawn_depth: 999,
        autonomous: false,
        presets: HashMap::new(),
        tool_profile: None,
        max_context_tokens: None,
        capabilities: crate::grants::Grants::default(),
        grants: HashMap::new(),
    };
    server.agents().upsert(stale.clone());

    // First hydrate: should pick up V1 from DB (haiku / 5).
    let input = stale.clone();
    let hydrated = server.hydrate_agent_from_db(input).await;
    assert_eq!(hydrated.default_model.as_deref(), Some("haiku"));
    assert_eq!(hydrated.max_spawn_depth, 5);
    // And the registry reflects the live state too.
    assert_eq!(
        server
            .agents()
            .get("alpha")
            .unwrap()
            .default_model
            .as_deref(),
        Some("haiku")
    );

    // Write V2 to the DB.
    db.write_config(&AgentDbConfig {
        model: Some("sonnet".to_string()),
        max_spawn_depth: Some(42),
        ..Default::default()
    })
    .await
    .unwrap();

    // Opening a session refreshes its selected agent before commands or the
    // TUI read the registry, without waiting for an executor turn.
    let (session_id, session_db) = registry.create_session(Some("tui")).await.unwrap();
    let entry = server.agent_index().find_by_name("alpha").unwrap();
    registry
        .attach_agent_to_session(&session_id.0, &entry)
        .await
        .unwrap();
    server.load_session_entities(&session_db).await.unwrap();
    assert_eq!(
        server
            .agents()
            .get("alpha")
            .unwrap()
            .default_model
            .as_deref(),
        Some("sonnet")
    );

    stale.default_model = Some("opus".to_string()); // re-enter with stale snapshot
    let hydrated_v2 = server.hydrate_agent_from_db(stale).await;
    assert_eq!(hydrated_v2.default_model.as_deref(), Some("sonnet"));
    assert_eq!(hydrated_v2.max_spawn_depth, 42);
    assert_eq!(
        server
            .agents()
            .get("alpha")
            .unwrap()
            .default_model
            .as_deref(),
        Some("sonnet")
    );
}

#[tokio::test]
async fn hydrate_returns_input_when_agent_not_in_index() {
    let (_instance, server, _registry) = server_fixture().await;

    // No DB for "phantom"; hydration should return the input unchanged.
    let input = crate::agent::Agent {
        name: "phantom".to_string(),
        system_prompt: String::new(),
        system_prompt_files: vec![],
        default_model: Some("ghost".to_string()),
        allowed_tools: None,
        workers: HashMap::new(),
        max_spawn_depth: 7,
        autonomous: false,
        presets: HashMap::new(),
        tool_profile: None,
        max_context_tokens: None,
        capabilities: crate::grants::Grants::default(),
        grants: HashMap::new(),
    };
    let result = server.hydrate_agent_from_db(input.clone()).await;
    assert_eq!(result.name, "phantom");
    assert_eq!(result.default_model.as_deref(), Some("ghost"));
    assert_eq!(result.max_spawn_depth, 7);
}

/// The runtime registry startup builds from Agent DBs created with `config`'s
/// agent fixtures.
fn seed_registry(config: &crate::config::Config) -> AgentRegistry {
    AgentRegistry::from_db_configs(
        config
            .agents
            .as_ref()
            .unwrap()
            .iter()
            .map(|cfg| (cfg.name.as_str(), AgentDbConfig::from_agent_config(cfg))),
    )
}

async fn seed_like_bootstrap(
    server: &Server,
    registry: &crate::session::SessionRegistry,
    ac: &crate::config::AgentConfig,
) -> crate::agent_db::AgentDb {
    let (_, db) = seed_agent(server, registry, &ac.name).await;
    db.write_config(&AgentDbConfig::from_agent_config(ac))
        .await
        .unwrap();
    db
}

#[tokio::test]
async fn reload_config_for_imports_hosted_folders_and_reports_partial_batches() {
    let (_instance, server, registry) = server_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    server.set_agent_config_root(dir.path().join("agents"));
    for name in ["alpha", "same"] {
        let ac: crate::config::AgentConfig =
            serde_yaml::from_str(&format!("name: {name}\nmodel: m1\n")).unwrap();
        seed_like_bootstrap(&server, &registry, &ac).await;
    }
    server.initialize_agent_folders().await;
    let entry = server.agent_index().find_by_name("alpha").unwrap();
    let folder = server
        .agent_folders()
        .unwrap()
        .folder("alpha", &entry.db_id.to_string());
    std::fs::write(
        folder.join("agent.yaml"),
        format!(
            "version: 1\nagent_id: {}\nmodel: replacement\n",
            entry.db_id
        ),
    )
    .unwrap();
    let same = server.agent_index().find_by_name("same").unwrap();
    let other = server
        .agent_folders()
        .unwrap()
        .folder("same", &same.db_id.to_string());
    std::fs::write(other.join("agent.yaml"), "invalid: [").unwrap();
    let report = server.reload_config_for(None).await.unwrap();
    assert_eq!(report.considered, 2);
    assert_eq!(report.applied, vec![(entry, true)]);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, same);
    assert_eq!(
        server
            .agents()
            .get("alpha")
            .unwrap()
            .default_model
            .as_deref(),
        Some("replacement")
    );
    assert_eq!(
        server
            .agents()
            .get("same")
            .unwrap()
            .default_model
            .as_deref(),
        Some("m1")
    );
    assert_eq!(
        server
            .reload_config_for(Some(&eidetica::entry::ID::from_bytes("ghost")))
            .await
            .unwrap()
            .considered,
        0
    );
    server.shutdown().await;
}

#[tokio::test]
async fn reload_config_for_requires_explicit_library_folder_root() {
    let (_instance, server, _registry) = server_fixture().await;
    assert!(server.reload_config_for(None).await.is_err());
}

// -----------------------------------------------------------------
// Agent-Owned Schedule integration tests
// -----------------------------------------------------------------
//
// These tests exercise `fire_agent_schedule` through the full plumbing
// (session creation, agent attachment, schedule-fire audit, one-shot
// cleanup, processing lock). The LLM call fails deterministically
// (empty backend), which is fine — the plumbing around the call is
// what we're testing.

use crate::agent_db::Schedule;
use crate::routine::{AgentSchedulePayload, Trigger};

/// Create an agent DB, register it in the HostedIndex, seed its
/// config, and return the DbEntry and AgentDb handle.
pub(super) async fn seed_agent(
    server: &Server,
    registry: &crate::session::SessionRegistry,
    name: &str,
) -> (DbEntry, crate::agent_db::AgentDb) {
    let (adb, pubkey) = {
        let mut user = registry.user_for_tests().await;
        create_agent_db(
            &mut user,
            name,
            &AgentDbConfig {
                model: Some("test-model".to_string()),
                ..Default::default()
            },
            &AgentMeta {
                display_name: Some(name.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    };
    let entry = DbEntry {
        db_id: adb.id(),
        display_name: name.to_string(),
        pubkey,
    };
    server.agent_index().register(entry.clone());
    (entry, adb)
}

/// Build an `AgentSchedulePayload` for a Fresh (non-recurring) schedule.
fn fresh_schedule_payload(
    owner_agent_db_id: &str,
    schedule_id: &str,
    prompt: &str,
) -> AgentSchedulePayload {
    AgentSchedulePayload {
        owner_agent_db_id: owner_agent_db_id.to_string(),
        schedule_id: schedule_id.to_string(),
        generation: None,
        prompt: prompt.to_string(),
        target: serde_json::to_value(crate::agent_db::ScheduleTarget::Fresh).unwrap(),
        one_shot: true,
    }
}

/// Build an `AgentSchedulePayload` for a Pinned schedule.
fn pinned_schedule_payload(
    owner_agent_db_id: &str,
    schedule_id: &str,
    prompt: &str,
    session_db_id: &str,
) -> AgentSchedulePayload {
    AgentSchedulePayload {
        owner_agent_db_id: owner_agent_db_id.to_string(),
        schedule_id: schedule_id.to_string(),
        generation: None,
        prompt: prompt.to_string(),
        target: serde_json::to_value(crate::agent_db::ScheduleTarget::Pinned {
            session_db_id: session_db_id.to_string(),
        })
        .unwrap(),
        one_shot: true,
    }
}

/// Register the target and persist the exact one-shot row before testing a Pinned guard.
async fn register_pinned_one_shot(
    server: &Server,
    session_db: &eidetica::Database,
    entry: &DbEntry,
    adb: &crate::agent_db::AgentDb,
    schedule_id: &str,
) -> (AgentSchedulePayload, Schedule) {
    let sid = session_db.root_id().to_string();
    server
        .register_session(
            session_db,
            server.default_backend.clone(),
            Some(entry.display_name.clone()),
            None,
        )
        .await
        .unwrap();
    let payload = pinned_schedule_payload(&entry.db_id.to_string(), schedule_id, "wake", &sid);
    let schedule = Schedule::new(
        schedule_id,
        Trigger::OneShot {
            fire_at: Utc::now(),
        },
        &payload.prompt,
        serde_json::from_value(payload.target.clone()).unwrap(),
    );
    adb.upsert_schedule(schedule.clone()).await.unwrap();

    assert!(
        server.is_session_open(&sid).await,
        "Pinned target must be open"
    );
    assert!(schedule.enabled);
    assert_eq!(
        adb.find_schedule(schedule_id).await.unwrap().as_ref(),
        Some(&schedule),
        "the enabled one-shot row must match the Pinned payload"
    );
    (payload, schedule)
}

#[tokio::test]
async fn agent_schedule_host_check_skips_non_hosted() {
    let (_instance, server, registry) = server_fixture().await;

    // Create an agent DB but DON'T register it in the hosted index —
    // its ID is valid but find_by_id will return None.
    let (adb, _pubkey) = {
        let mut user = registry.user_for_tests().await;
        create_agent_db(
            &mut user,
            "ghost",
            &AgentDbConfig::default(),
            &AgentMeta {
                display_name: Some("ghost".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    };
    let unhosted_id = adb.id().to_string();

    let payload = fresh_schedule_payload(&unhosted_id, "t1", "wake up");
    let result = server.fire_agent_schedule(payload).await;
    assert!(
        result.is_ok(),
        "host check should return Ok(()) — just skip: {result:?}"
    );
    // No sessions should have been created.
    let sessions = registry.list_sessions().await.unwrap_or_default();
    assert!(
        !sessions.iter().any(|s| {
            s.source
                .as_deref()
                .is_some_and(|src| src.contains("ghost") || src.contains("schedule:"))
        }),
        "no schedule session should exist for a non-hosted agent"
    );
}

#[tokio::test]
async fn agent_schedule_fresh_creates_session_and_attaches_agent() {
    let (_instance, server, registry) = server_fixture().await;

    // Seed an agent.
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;

    // Add a schedule to the agent DB.
    adb.upsert_schedule(Schedule::new(
        "morning".to_string(),
        Trigger::OneShot {
            fire_at: chrono::Utc::now(),
        },
        "good morning".to_string(),
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();

    let payload = fresh_schedule_payload(&entry.db_id.to_string(), "morning", "good morning");
    let result = server.fire_agent_schedule(payload).await;
    // LLM call fails (no backends), but the plumbing should succeed.
    // Errors from the LLM are propagated through the outcome.
    match result {
        Ok(()) => {} // if somehow it succeeded, that's fine too
        Err(e) => assert!(
            e.to_string().contains("No backends configured"),
            "expected backend error, got: {e}"
        ),
    }

    // Verify a Fresh session was created with the correct source tag.
    let sessions = registry.list_sessions().await.unwrap_or_default();
    let schedule_session = sessions
        .iter()
        .find(|s| {
            s.source
                .as_deref()
                .is_some_and(|src| src.starts_with("schedule:"))
        })
        .expect("a schedule session should exist");
    assert!(
        schedule_session
            .source
            .as_deref()
            .is_some_and(|s| s.contains("morning")),
        "session source should contain schedule id"
    );

    // Verify the agent is attached to the session.
    let (_conv, session_db) = registry
        .open_session(&schedule_session.session_db_id)
        .await
        .unwrap();
    let session = Session::new(
        ConversationId(schedule_session.session_db_id.clone()),
        session_db,
    )
    .await;
    let meta = session.read_meta().await;
    assert!(
        meta.agents.iter().any(|a| a.display_name == "alpha"),
        "agent should be attached to the fresh session: {:?}",
        meta.agents
    );

    // Verify ScheduleFire was recorded in the agent DB.
    let fires = adb.list_schedule_fires().await.unwrap();
    assert_eq!(fires.len(), 1, "one ScheduleFire should be recorded");
    let fire = &fires[0];
    assert_eq!(fire.schedule_id, "morning");
    assert!(fire.fresh, "should be marked as fresh");
    assert_eq!(
        fire.session_db_id, schedule_session.session_db_id,
        "fire should reference the created session"
    );

    // One-shot: schedule should be deleted.
    let remaining = adb.list_schedules().await.unwrap();
    assert!(
        remaining.is_empty(),
        "one-shot schedule should be deleted after fire, got {} schedules",
        remaining.len()
    );
}

#[tokio::test]
async fn agent_schedule_pinned_reuses_existing_session() {
    let (_instance, server, registry) = server_fixture().await;

    // Seed an agent.
    let (entry, adb) = seed_agent(&server, &registry, "beta").await;

    // Create a session, register it with the server, attach the agent.
    // register_session is what real callers (bridges) do; without it
    // the closed-session retirement check at fire time would self-skip.
    let (_conv, session_db) = registry.create_session(Some("chat")).await.unwrap();
    let session_db_id = session_db.root_id().to_string();
    registry
        .attach_agent_to_session(&session_db_id, &entry)
        .await
        .unwrap();
    let backend = crate::backends::BackendManager::new(
        &None,
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&session_db, backend, Some("beta".to_string()), None)
        .await
        .unwrap();

    // Add a Pinned schedule targeting this session.
    adb.upsert_schedule(Schedule::new(
        "checkin".to_string(),
        Trigger::OneShot {
            fire_at: chrono::Utc::now(),
        },
        "checking in".to_string(),
        crate::agent_db::ScheduleTarget::Pinned {
            session_db_id: session_db_id.clone(),
        },
    ))
    .await
    .unwrap();

    let session_count_before = registry.list_sessions().await.unwrap_or_default().len();

    let payload = pinned_schedule_payload(
        &entry.db_id.to_string(),
        "checkin",
        "checking in",
        &session_db_id,
    );
    // CI runs optimized tests. Bound the inline future state that also
    // contributes construction temporaries to unoptimized poll frames.
    let fire = server.fire_agent_schedule(payload);
    let bytes = std::mem::size_of_val(&fire);
    assert!(
        bytes <= 20 * 1024,
        "scheduled fire future grew to {bytes} bytes"
    );
    let result = fire.await;
    match result {
        Ok(()) => {}
        Err(e) => assert!(e.to_string().contains("No backends configured"), "{e}"),
    }

    // No new session should have been created.
    let session_count_after = registry.list_sessions().await.unwrap_or_default().len();
    assert_eq!(
        session_count_before, session_count_after,
        "Pinned fire should not create a new session"
    );

    // ScheduleFire should still be recorded.
    let fires = adb.list_schedule_fires().await.unwrap();
    assert_eq!(fires.len(), 1);
    assert!(!fires[0].fresh, "should NOT be marked as fresh");
    assert_eq!(fires[0].session_db_id, session_db_id);
}

#[tokio::test]
async fn agent_schedule_pinned_closed_session_self_disables() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "epsilon").await;

    // Create + register the session, attach the agent.
    let (_conv, session_db) = registry.create_session(Some("chat")).await.unwrap();
    let session_db_id = session_db.root_id().to_string();
    registry
        .attach_agent_to_session(&session_db_id, &entry)
        .await
        .unwrap();
    let backend = crate::backends::BackendManager::new(
        &None,
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&session_db, backend, Some("epsilon".to_string()), None)
        .await
        .unwrap();

    // Add a Pinned schedule targeting this session.
    adb.upsert_schedule(Schedule::new(
        "checkin".to_string(),
        Trigger::OneShot {
            fire_at: chrono::Utc::now(),
        },
        "checking in".to_string(),
        crate::agent_db::ScheduleTarget::Pinned {
            session_db_id: session_db_id.clone(),
        },
    ))
    .await
    .unwrap();

    // Close the session.
    server.deregister_session(&session_db_id).await;
    assert!(!server.is_session_open(&session_db_id).await);

    // Fire the schedule — should self-skip cleanly (no LLM call, no
    // ScheduleFire), and the schedule row should be persistently disabled.
    let payload = pinned_schedule_payload(
        &entry.db_id.to_string(),
        "checkin",
        "checking in",
        &session_db_id,
    );
    server.fire_agent_schedule(payload).await.unwrap();

    let fires = adb.list_schedule_fires().await.unwrap();
    assert!(
        fires.is_empty(),
        "closed-session fire should be skipped, got {} fires",
        fires.len()
    );

    let schedule = adb
        .find_schedule("checkin")
        .await
        .unwrap()
        .expect("schedule row should still exist (soft-disabled, not deleted)");
    assert!(
        !schedule.enabled,
        "Pinned schedule targeting closed session should self-disable"
    );
}

#[tokio::test]
async fn agent_schedule_processing_lock_skips_busy_session() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "gamma").await;

    let (_conv, session_db) = registry.create_session(Some("chat")).await.unwrap();
    let sid = session_db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    let (payload, schedule) =
        register_pinned_one_shot(&server, &session_db, &entry, &adb, "t1").await;
    assert!(server.peer_is_home_for(&sid, &entry.display_name).await);

    // Reserve the session as if another turn were processing it.
    assert!(server.processing.lock().await.insert(sid.clone()));
    let result = server.fire_agent_schedule(payload.clone()).await;
    assert!(
        server.processing.lock().await.contains(&sid),
        "busy skip must leave the existing reservation in place"
    );
    assert!(result.is_ok(), "busy session should be skipped: {result:?}");
    assert_eq!(
        adb.find_schedule("t1").await.unwrap().as_ref(),
        Some(&schedule),
        "busy skip must leave the one-shot row unchanged"
    );
    assert!(adb.list_schedule_fires().await.unwrap().is_empty());

    // Release only the reservation and dispatch the very same fire again.
    assert!(server.processing.lock().await.remove(&sid));
    if let Err(e) = server.fire_agent_schedule(payload).await {
        assert!(e.to_string().contains("No backends configured"), "{e}");
    }
    let fires = adb.list_schedule_fires().await.unwrap();
    assert_eq!(fires.len(), 1, "the free home session must record a fire");
    assert_eq!(fires[0].schedule_id, "t1");
    assert_eq!(fires[0].session_db_id, sid);
    assert!(!fires[0].fresh);
    assert!(adb.find_schedule("t1").await.unwrap().is_none());
}

#[tokio::test]
async fn agent_schedule_records_fire_even_on_llm_failure() {
    let (_instance, server, registry) = server_fixture().await;

    let (entry, adb) = seed_agent(&server, &registry, "delta").await;

    adb.upsert_schedule(Schedule::new(
        "f1",
        Trigger::Interval {
            period: std::time::Duration::from_secs(60),
        },
        "do thing",
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();

    let payload = fresh_schedule_payload(&entry.db_id.to_string(), "f1", "do thing");
    let _ = server.fire_agent_schedule(payload).await;

    // ScheduleFire should be recorded regardless of LLM outcome.
    let fires = adb.list_schedule_fires().await.unwrap();
    assert_eq!(
        fires.len(),
        1,
        "ScheduleFire should be recorded even on failure"
    );
    assert_eq!(fires[0].schedule_id, "f1");
    // Usage metadata will be None since the LLM call failed.
    assert!(fires[0].usage.is_none());
}

#[tokio::test]
async fn schedule_admission_serially_reserves_and_retires_at_max_fires() {
    let (_instance, server, registry) = server_fixture().await;
    let (_entry, adb) = seed_agent(&server, &registry, "accounting-serial").await;
    let mut schedule = Schedule::new(
        "recurring",
        Trigger::Cron {
            expr: "0 0 * * * *".into(),
        },
        "wake",
        crate::agent_db::ScheduleTarget::Fresh,
    );
    schedule.max_fires = Some(3);
    adb.upsert_schedule(schedule).await.unwrap();

    // Three admissions spend the budget; the third retires the row.
    for expected_count in 1..=3u32 {
        match server
            .try_admit_schedule_fire(&adb, "recurring", Utc::now(), true)
            .await
            .unwrap()
        {
            crate::server::schedule::ScheduleAdmission::Admitted { retired_now } => {
                assert_eq!(retired_now.is_some(), expected_count == 3);
            }
            crate::server::schedule::ScheduleAdmission::Retired(_) => {
                panic!("admission {expected_count} of 3 must succeed")
            }
        }
        let schedule = adb.find_schedule("recurring").await.unwrap().unwrap();
        assert_eq!(schedule.fire_count, expected_count);
    }

    let schedule = adb.find_schedule("recurring").await.unwrap().unwrap();
    assert_eq!(schedule.fire_count, 3);
    assert!(!schedule.enabled);

    // A fourth admission is denied — the cap holds serially too.
    assert!(
        matches!(
            server
                .try_admit_schedule_fire(&adb, "recurring", Utc::now(), true)
                .await
                .unwrap(),
            crate::server::schedule::ScheduleAdmission::Retired(_)
        ),
        "admission past max_fires must retire-skip"
    );
}

#[tokio::test]
async fn schedule_admission_rejects_missing_and_disabled_rows() {
    let (_instance, server, registry) = server_fixture().await;
    let (_entry, adb) = seed_agent(&server, &registry, "alpha").await;

    assert!(matches!(
        server
            .try_admit_schedule_fire(&adb, "missing", Utc::now(), true)
            .await
            .unwrap(),
        crate::server::schedule::ScheduleAdmission::Retired(reason)
            if reason == "schedule was removed"
    ));

    let mut schedule = Schedule::new(
        "disabled",
        Trigger::Interval {
            period: std::time::Duration::from_secs(60),
        },
        "check",
        crate::agent_db::ScheduleTarget::Fresh,
    );
    schedule.enabled = false;
    adb.upsert_schedule(schedule).await.unwrap();
    assert!(matches!(
        server
            .try_admit_schedule_fire(&adb, "disabled", Utc::now(), true)
            .await
            .unwrap(),
        crate::server::schedule::ScheduleAdmission::Retired(reason)
            if reason == "schedule is disabled"
    ));
}

#[tokio::test]
async fn schedule_admission_caps_overlapping_turns_at_max_fires() {
    // Hard-cap regression test: 12 concurrent overlapping admissions
    // against max_fires=3 must admit exactly 3 — the reservation happens
    // under the per-schedule lock, so no two turns can both pass at
    // count 0.
    let (_instance, server, registry) = server_fixture().await;
    let (_entry, adb) = seed_agent(&server, &registry, "accounting-concurrent").await;
    let mut schedule = Schedule::new(
        "recurring",
        Trigger::Cron {
            expr: "0 0 * * * *".into(),
        },
        "wake",
        crate::agent_db::ScheduleTarget::Fresh,
    );
    schedule.max_fires = Some(3);
    adb.upsert_schedule(schedule).await.unwrap();

    const ATTEMPTS: u32 = 12;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..ATTEMPTS {
        let server = server.clone();
        let adb = adb.clone();
        tasks.spawn(async move {
            server
                .try_admit_schedule_fire(&adb, "recurring", Utc::now(), true)
                .await
        });
    }
    let mut admitted = 0u32;
    let mut retired = 0u32;
    while let Some(result) = tasks.join_next().await {
        match result.unwrap().unwrap() {
            crate::server::schedule::ScheduleAdmission::Admitted { .. } => admitted += 1,
            crate::server::schedule::ScheduleAdmission::Retired(_) => retired += 1,
        }
    }
    assert_eq!(admitted, 3, "exactly max_fires admissions may succeed");
    assert_eq!(retired, ATTEMPTS - 3);

    let schedule = adb.find_schedule("recurring").await.unwrap().unwrap();
    assert_eq!(schedule.fire_count, 3);
    assert!(!schedule.enabled);
}

#[tokio::test]
async fn schedule_overlapping_fires_respect_max_fires_end_to_end() {
    // Failed turns refund their reservations. Keep the three admitted
    // turns in flight until all competing admissions have been checked;
    // spawning all tasks at once doesn't guarantee that overlap.
    let model = Arc::new(crate::test_support::MockBackend::new());
    let backend =
        BackendManager::with_mock(model.clone(), crate::test_support::empty_secrets().await);
    let (_instance, server, registry) = server_fixture_backend(
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(crate::test_support::context_hub().await),
        Some(backend),
    )
    .await;
    let gates: Vec<_> = (0..3)
        .map(|_| {
            model.push_err(crate::error::LlmError::Configuration {
                message: "held schedule failure".into(),
            });
            model.block_next_call()
        })
        .collect();
    let (entry, adb) = seed_agent(&server, &registry, "accounting-e2e").await;
    let owner_id = entry.db_id.to_string();
    let mut schedule = Schedule::new(
        "recurring",
        Trigger::Cron {
            expr: "0 0 * * * *".into(),
        },
        "wake",
        crate::agent_db::ScheduleTarget::Fresh,
    );
    schedule.max_fires = Some(3);
    adb.upsert_schedule(schedule).await.unwrap();
    let engine = schedule_engine_for(&server, &registry, &owner_id, &adb).await;
    let routine_id = crate::routine::RoutineId::new(format!("agent:{owner_id}:recurring"));
    let generation = engine.current_generation(&routine_id).await;
    assert!(
        generation.is_some(),
        "engine must seed a generation for the schedule"
    );

    const ATTEMPTS: usize = 12;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..ATTEMPTS {
        let server = server.clone();
        let mut payload = fresh_schedule_payload(&owner_id, "recurring", "wake");
        payload.generation = generation.clone();
        // Recurring fire: one-shot payloads check the bounds but reserve
        // no slot (their row is deleted after the turn).
        payload.one_shot = false;
        tasks.spawn(async move { server.fire_agent_schedule(payload).await });
    }
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        for gate in &gates {
            gate.wait_started().await;
        }
        for _ in 0..ATTEMPTS - gates.len() {
            tasks
                .join_next()
                .await
                .unwrap()
                .unwrap()
                .expect("excess fire should skip");
        }
        for gate in gates {
            gate.release();
        }
        while let Some(result) = tasks.join_next().await {
            let error = result.unwrap().unwrap_err();
            assert!(
                error.to_string().contains("held schedule failure"),
                "{error}"
            );
        }
    })
    .await
    .expect("prove overlap before any failed turn refunds");

    // Exactly max_fires turns ran: one audit row + one Fresh session each.
    // (Post-hoc counting would have run all 12.)
    let fires = adb.list_schedule_fires().await.unwrap();
    assert_eq!(
        fires.len(),
        3,
        "only max_fires overlapping turns may run, got {}",
        fires.len()
    );
    assert_eq!(
        registry.list_sessions().await.unwrap_or_default().len(),
        3,
        "each admitted Fresh turn creates exactly one session"
    );
    // All three turns failed, so all three slots refunded.
    let schedule = adb.find_schedule("recurring").await.unwrap().unwrap();
    assert_eq!(schedule.fire_count, 0);
    assert!(schedule.enabled);
}

#[tokio::test]
async fn schedule_admission_refund_frees_slot_after_failed_turn() {
    // Failed turns must not burn the "successful fires" budget: a refund
    // drops the count and re-enables a max-retired row, so the next fire
    // can spend the slot.
    let (_instance, server, registry) = server_fixture().await;
    let (_entry, adb) = seed_agent(&server, &registry, "accounting-refund").await;
    let mut schedule = Schedule::new(
        "recurring",
        Trigger::Cron {
            expr: "0 0 * * * *".into(),
        },
        "wake",
        crate::agent_db::ScheduleTarget::Fresh,
    );
    schedule.max_fires = Some(1);
    adb.upsert_schedule(schedule).await.unwrap();

    assert!(
        matches!(
            server
                .try_admit_schedule_fire(&adb, "recurring", Utc::now(), true)
                .await
                .unwrap(),
            crate::server::schedule::ScheduleAdmission::Admitted { .. }
        ),
        "first admission must succeed"
    );
    let schedule = adb.find_schedule("recurring").await.unwrap().unwrap();
    assert_eq!(schedule.fire_count, 1);
    assert!(
        !schedule.enabled,
        "admission spending the last slot retires"
    );

    server
        .refund_schedule_fire_admission(&adb, "recurring", Utc::now())
        .await
        .unwrap();
    let schedule = adb.find_schedule("recurring").await.unwrap().unwrap();
    assert_eq!(schedule.fire_count, 0);
    assert!(schedule.enabled, "refund must revive a max-retired row");

    assert!(
        matches!(
            server
                .try_admit_schedule_fire(&adb, "recurring", Utc::now(), true)
                .await
                .unwrap(),
            crate::server::schedule::ScheduleAdmission::Admitted { .. }
        ),
        "refunded slot must be re-admissible"
    );
}

// ---- Home-peer gate ---------------------------------------------------

fn make_agent_ref(db_id: &str, home: Option<&str>) -> crate::session::AgentRef {
    crate::session::AgentRef {
        db_id: db_id.to_string(),
        display_name: "x".to_string(),
        home_pubkey: home.map(str::to_string),
    }
}

#[tokio::test]
async fn is_home_returns_true_when_no_agent_ref_matches() {
    let (_inst, _server, registry) = server_fixture().await;
    let pk = registry.new_ephemeral_key("t").await.unwrap();
    let agents = vec![make_agent_ref("sha256:other", Some(&pk.to_string()))];
    assert!(is_home_for_agent_ref(&agents, "sha256:missing", &pk));
}

#[tokio::test]
async fn is_home_returns_true_when_home_pubkey_unset_legacy() {
    let (_inst, _server, registry) = server_fixture().await;
    let pk = registry.new_ephemeral_key("t").await.unwrap();
    let agents = vec![make_agent_ref("sha256:agent", None)];
    assert!(is_home_for_agent_ref(&agents, "sha256:agent", &pk));
}

#[tokio::test]
async fn is_home_returns_true_when_home_pubkey_matches_self() {
    let (_inst, _server, registry) = server_fixture().await;
    let pk = registry.new_ephemeral_key("t").await.unwrap();
    let agents = vec![make_agent_ref("sha256:agent", Some(&pk.to_string()))];
    assert!(is_home_for_agent_ref(&agents, "sha256:agent", &pk));
}

#[tokio::test]
async fn is_home_returns_false_when_home_pubkey_is_another_peer() {
    let (_inst, _server, registry) = server_fixture().await;
    let me = registry.new_ephemeral_key("me").await.unwrap();
    let other = registry.new_ephemeral_key("other").await.unwrap();
    let agents = vec![make_agent_ref("sha256:agent", Some(&other.to_string()))];
    assert!(!is_home_for_agent_ref(&agents, "sha256:agent", &me));
}

#[tokio::test]
async fn is_home_returns_true_on_corrupt_home_pubkey() {
    // Defensive: corrupt value yields legacy "any keyholder runs" rather
    // than silencing the agent permanently.
    let (_inst, _server, registry) = server_fixture().await;
    let pk = registry.new_ephemeral_key("t").await.unwrap();
    let agents = vec![make_agent_ref("sha256:agent", Some("not-a-pubkey"))];
    assert!(is_home_for_agent_ref(&agents, "sha256:agent", &pk));
}

#[tokio::test]
async fn peer_is_home_for_returns_true_when_agent_not_in_index() {
    let (_inst, server, _registry) = server_fixture().await;
    // No agent registered. Any session/agent name should pass (the
    // resolver wouldn't have picked us either way).
    assert!(server.peer_is_home_for("sha256:any", "ghost").await);
}

#[tokio::test]
async fn peer_is_home_for_returns_true_on_legacy_none_session() {
    let (_inst, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    let (_conv, session_db) = registry.create_session(Some("t")).await.unwrap();
    let sid = session_db.root_id().to_string();
    // Insert an AgentRef with explicit None home (mimics a session that
    // predates this feature, or one created without using attach).
    crate::session::update_meta_on_db(&session_db, |m| {
        m.agents.push(crate::session::AgentRef {
            db_id: entry.db_id.to_string(),
            display_name: "alpha".to_string(),
            home_pubkey: None,
        });
    })
    .await
    .unwrap();
    assert!(server.peer_is_home_for(&sid, "alpha").await);
}

#[tokio::test]
async fn peer_is_home_for_returns_true_when_home_matches_self() {
    let (_inst, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    let (_conv, session_db) = registry.create_session(Some("t")).await.unwrap();
    let sid = session_db.root_id().to_string();
    // attach_agent_to_session defaults home_pubkey to the attacher's key.
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    assert!(server.peer_is_home_for(&sid, "alpha").await);
}

#[tokio::test]
async fn peer_is_home_for_returns_false_when_home_is_another_peer() {
    let (_inst, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    let other = registry.new_ephemeral_key("other-peer").await.unwrap();
    let (_conv, session_db) = registry.create_session(Some("t")).await.unwrap();
    let sid = session_db.root_id().to_string();
    crate::session::update_meta_on_db(&session_db, |m| {
        m.agents.push(crate::session::AgentRef {
            db_id: entry.db_id.to_string(),
            display_name: "alpha".to_string(),
            home_pubkey: Some(other.to_string()),
        });
    })
    .await
    .unwrap();
    assert!(!server.peer_is_home_for(&sid, "alpha").await);
}

// ---- Bridge-home migration ------------------------------------------

fn bridge_set(keys: &[&eidetica::auth::crypto::PublicKey]) -> std::collections::HashSet<String> {
    keys.iter().map(|k| k.to_string()).collect()
}

#[tokio::test]
async fn a_session_hosted_on_a_bridge_is_migrated() {
    let (_inst, _server, registry) = server_fixture().await;
    let me = registry.new_ephemeral_key("me").await.unwrap();
    let bridge = registry.new_ephemeral_key("bridge").await.unwrap();
    let agents = vec![make_agent_ref("sha256:agent", Some(&bridge.to_string()))];
    assert_eq!(
        crate::server::bridge_home_to_migrate(
            &agents,
            "sha256:agent",
            &me,
            &bridge_set(&[&bridge])
        ),
        Some(bridge.to_string())
    );
}

#[tokio::test]
async fn a_session_hosted_on_another_agent_peer_is_left_alone() {
    // The case that must not regress: a legitimate remote host is not a
    // bridge, and seizing its sessions would break the single-owner
    // guarantee the home pubkey exists to provide.
    let (_inst, _server, registry) = server_fixture().await;
    let me = registry.new_ephemeral_key("me").await.unwrap();
    let bridge = registry.new_ephemeral_key("bridge").await.unwrap();
    let peer = registry.new_ephemeral_key("other-daemon").await.unwrap();
    let agents = vec![make_agent_ref("sha256:agent", Some(&peer.to_string()))];
    assert_eq!(
        crate::server::bridge_home_to_migrate(
            &agents,
            "sha256:agent",
            &me,
            &bridge_set(&[&bridge])
        ),
        None
    );
}

#[tokio::test]
async fn a_session_already_hosted_here_is_left_alone() {
    let (_inst, _server, registry) = server_fixture().await;
    let me = registry.new_ephemeral_key("me").await.unwrap();
    let agents = vec![make_agent_ref("sha256:agent", Some(&me.to_string()))];
    assert_eq!(
        crate::server::bridge_home_to_migrate(&agents, "sha256:agent", &me, &bridge_set(&[&me])),
        None
    );
}

#[tokio::test]
async fn a_legacy_or_corrupt_home_is_left_alone() {
    // Both fall through to the existing "any keyholder runs" behaviour
    // rather than being rewritten on a guess.
    let (_inst, _server, registry) = server_fixture().await;
    let me = registry.new_ephemeral_key("me").await.unwrap();
    let bridge = registry.new_ephemeral_key("bridge").await.unwrap();
    let set = bridge_set(&[&bridge]);
    let legacy = vec![make_agent_ref("sha256:agent", None)];
    assert_eq!(
        crate::server::bridge_home_to_migrate(&legacy, "sha256:agent", &me, &set),
        None
    );
    let corrupt = vec![make_agent_ref("sha256:agent", Some("not-a-pubkey"))];
    assert_eq!(
        crate::server::bridge_home_to_migrate(&corrupt, "sha256:agent", &me, &set),
        None
    );
}

#[tokio::test]
async fn no_published_bridge_keys_migrates_nothing() {
    // Logins predating the published-identity field leave the set empty.
    // That must cost a missed migration, never a wrong one.
    let (_inst, _server, registry) = server_fixture().await;
    let me = registry.new_ephemeral_key("me").await.unwrap();
    let bridge = registry.new_ephemeral_key("bridge").await.unwrap();
    let agents = vec![make_agent_ref("sha256:agent", Some(&bridge.to_string()))];
    assert_eq!(
        crate::server::bridge_home_to_migrate(
            &agents,
            "sha256:agent",
            &me,
            &std::collections::HashSet::new()
        ),
        None
    );
}

/// Helper mirroring what a bridge actually registers: a login carrying *both*
/// of its identities, which are different keys.
fn bridge_login(
    agent_pubkey: Option<&eidetica::auth::crypto::PublicKey>,
    peer_pubkey: Option<&eidetica::auth::crypto::PublicKey>,
) -> crate::agent_db::LoginRef {
    crate::agent_db::LoginRef {
        kind: "matrix".to_string(),
        identifier: "@chaz:example".to_string(),
        bridge_db_id: "sha256:bridgedb".to_string(),
        peer_pubkey: peer_pubkey.map(|k| k.to_string()),
        agent_pubkey: agent_pubkey.map(|k| k.to_string()),
        sync_addresses: Vec::new(),
    }
}

/// A bridge holds two unrelated keys, and only one of them can ever match a
/// session's home pubkey.
///
/// It authenticates to an agent DB with its bootstrapped *user* key — the one
/// `--print-pubkey` reports and an operator pre-authorizes — and that is the
/// key `attach` records as `home_pubkey`. Its *device* key is a separate
/// identity naming only where it is reachable on the transport. Publishing the
/// device key and comparing it against a home pubkey compares two disjoint key
/// spaces, so the migration cannot fire on any real deployment no matter how
/// many unit tests pass with a single key standing in for both.
#[tokio::test]
async fn the_published_bridge_key_is_the_one_sessions_are_homed_on() {
    let (_inst, _server, registry) = server_fixture().await;
    let me = registry.new_ephemeral_key("me").await.unwrap();
    // What the bridge bootstraps with, and what `attach` writes as home.
    let bridge_user_key = registry.new_ephemeral_key("bridge").await.unwrap();
    // The bridge's separate transport identity.
    let bridge_device_key = registry.new_ephemeral_key("bridge-device").await.unwrap();
    assert_ne!(bridge_user_key, bridge_device_key);

    let published = crate::server::build::bridge_pubkeys_from_logins(vec![bridge_login(
        Some(&bridge_user_key),
        Some(&bridge_device_key),
    )]);

    // The device key must not be what the daemon compares against...
    assert!(!published.contains(&bridge_device_key.to_string()));
    // ...and a session homed on the bridge's authorization key is recognised.
    let agents = vec![make_agent_ref(
        "sha256:agent",
        Some(&bridge_user_key.to_string()),
    )];
    assert_eq!(
        crate::server::bridge_home_to_migrate(&agents, "sha256:agent", &me, &published),
        Some(bridge_user_key.to_string())
    );
}

/// A login written before the bridge published its authorization key
/// contributes nothing, rather than falling back to the device key and
/// comparing across key spaces again.
#[tokio::test]
async fn a_login_without_a_published_agent_key_contributes_nothing() {
    let (_inst, _server, registry) = server_fixture().await;
    let bridge_device_key = registry.new_ephemeral_key("bridge-device").await.unwrap();
    let published = crate::server::build::bridge_pubkeys_from_logins(vec![bridge_login(
        None,
        Some(&bridge_device_key),
    )]);
    assert!(published.is_empty());
}

// ---- process_session gate -------------------------------------------

/// Register an Agent in the in-memory registry so resolve_agent_for_entry
/// can return it. Mirrors the shape used in `hydrate_picks_up_db_config_edits`.
fn register_alpha_agent_runtime(server: &Server) {
    server.agents().upsert(crate::agent::Agent {
        name: "alpha".to_string(),
        system_prompt: String::new(),
        system_prompt_files: vec![],
        default_model: Some("test-model".to_string()),
        allowed_tools: None,
        workers: HashMap::new(),
        max_spawn_depth: 1,
        autonomous: false,
        presets: HashMap::new(),
        tool_profile: None,
        max_context_tokens: None,
        capabilities: crate::grants::Grants::default(),
        grants: HashMap::new(),
    });
}

async fn write_user_message(session_db: &eidetica::Database, sid: &str) {
    let mut session = crate::session::Session::new(
        crate::types::ConversationId(sid.to_string()),
        session_db.clone(),
    )
    .await;
    session
        .add_entry(crate::session::SessionEntry {
            sender: "user".to_string(),
            content: "hello".to_string(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .expect("write user message");
}

#[tokio::test]
async fn process_session_skips_when_not_home_peer() {
    let (_inst, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);

    let (_conv, session_db) = registry.create_session(Some("t")).await.unwrap();
    let sid = session_db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();

    // Pin home to a different peer so the gate fires.
    let other = registry.new_ephemeral_key("other-peer").await.unwrap();
    crate::session::update_meta_on_db(&session_db, |m| {
        m.agents[0].home_pubkey = Some(other.to_string());
    })
    .await
    .unwrap();

    let backend = crate::backends::BackendManager::new(
        &None,
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&session_db, backend, Some("alpha".to_string()), None)
        .await
        .unwrap();

    write_user_message(&session_db, &sid).await;

    let entries_before = {
        let session = crate::session::Session::new(
            crate::types::ConversationId(sid.clone()),
            session_db.clone(),
        )
        .await;
        session.entries().len()
    };

    server.process_session(&sid).await.unwrap();

    // Gate released the lock inline before returning.
    assert!(!server.processing.lock().await.contains(&sid));

    let entries_after = {
        let session = crate::session::Session::new(
            crate::types::ConversationId(sid.clone()),
            session_db.clone(),
        )
        .await;
        session.entries().len()
    };
    assert_eq!(
        entries_before, entries_after,
        "non-home peer must not write any new entries"
    );
}

#[tokio::test]
async fn process_session_runs_when_home_pubkey_unset_legacy() {
    let (_inst, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);

    let (_conv, session_db) = registry.create_session(Some("t")).await.unwrap();
    let sid = session_db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();

    // Simulate a legacy session: clear the home_pubkey we just set on attach.
    crate::session::update_meta_on_db(&session_db, |m| {
        m.agents[0].home_pubkey = None;
    })
    .await
    .unwrap();

    let backend = crate::backends::BackendManager::new(
        &None,
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&session_db, backend, Some("alpha".to_string()), None)
        .await
        .unwrap();

    write_user_message(&session_db, &sid).await;

    server.process_session(&sid).await.unwrap();

    // Gate passed → no home-skip was recorded. Asserted on the skip counter
    // rather than the `processing` set: the latter is cleared by the spawned
    // task, so observing it holds only while that task is unpolled.
    assert_eq!(server.home_skip_count(&sid, "alpha").await, 0);
}

#[tokio::test]
async fn process_session_runs_when_home_matches_self() {
    let (_inst, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);

    let (_conv, session_db) = registry.create_session(Some("t")).await.unwrap();
    let sid = session_db.root_id().to_string();
    // attach defaults home_pubkey to this peer's key on alpha.
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();

    let backend = crate::backends::BackendManager::new(
        &None,
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&session_db, backend, Some("alpha".to_string()), None)
        .await
        .unwrap();

    write_user_message(&session_db, &sid).await;

    server.process_session(&sid).await.unwrap();

    // Gate passed → no home-skip recorded. See the note in the legacy test
    // above on why this is not asserted via the `processing` set.
    assert_eq!(server.home_skip_count(&sid, "alpha").await, 0);
}

// ---- fire_agent_schedule gate ---------------------------------------

#[tokio::test]
async fn fire_fresh_skips_when_agent_home_is_another_peer() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;

    // Overwrite the agent-level home_pubkey to a foreign key.
    let other = registry.new_ephemeral_key("other-peer").await.unwrap();
    crate::db_kind::write_agent_home_pubkey(adb.database(), &other)
        .await
        .unwrap();

    let sessions_before = registry.list_sessions().await.unwrap_or_default().len();
    let payload = fresh_schedule_payload(&entry.db_id.to_string(), "f1", "do the thing");
    let result = server.fire_agent_schedule(payload).await;
    assert!(result.is_ok(), "skip path returns Ok: {result:?}");

    // No new Fresh session should have been created.
    let sessions_after = registry.list_sessions().await.unwrap_or_default().len();
    assert_eq!(sessions_before, sessions_after);

    // No ScheduleFire recorded (the gate fires before any of the
    // schedule-fire bookkeeping runs).
    let fires = adb.list_schedule_fires().await.unwrap();
    assert!(fires.is_empty(), "non-home gate should not record a fire");
}

#[tokio::test]
async fn fire_fresh_runs_when_agent_home_is_unset_legacy() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;

    // Mimic a pre-feature agent DB by clearing the home_pubkey written
    // at create time.
    crate::db_kind::clear_agent_home_pubkey(adb.database())
        .await
        .unwrap();

    adb.upsert_schedule(Schedule::new(
        "f1",
        Trigger::OneShot {
            fire_at: Utc::now(),
        },
        "wake",
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();

    let payload = fresh_schedule_payload(&entry.db_id.to_string(), "f1", "wake");
    let _ = server.fire_agent_schedule(payload).await;
    // Even with the LLM call failing (no backends), a ScheduleFire is
    // recorded — which only happens when we get past the gate.
    let fires = adb.list_schedule_fires().await.unwrap();
    assert_eq!(fires.len(), 1, "legacy None must let the fire through");
}

async fn schedule_engine_for(
    server: &Arc<Server>,
    registry: &Arc<crate::session::SessionRegistry>,
    owner_id: &str,
    adb: &crate::agent_db::AgentDb,
) -> Arc<crate::routine::RoutineEngine> {
    let engine = crate::routine::RoutineEngine::new(registry.chaz_peer().clone(), None)
        .await
        .unwrap();
    engine.register_agent(owner_id, adb).await.unwrap();
    server.set_routine_engine(engine.clone());
    engine
}

#[tokio::test]
async fn due_agent_one_shot_reaches_pinned_session_once() {
    let slot = crate::instance::ServerSlot::default();
    let mut hub = crate::test_support::context_hub().await;
    hub.install_all(vec![Arc::new(
        crate::extensions::agent_schedule::AgentScheduleExtension::new(slot.clone()),
    )])
    .await
    .unwrap();
    let hub = Arc::new(hub);
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("one-shot delivered");
    let (_, stub_registry) = crate::test_support::fresh_session_registry().await;
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(stub_registry.chaz_peer().clone()).await,
    );
    let (_instance, server, registry) = server_fixture_backend(
        Arc::new(crate::test_support::MockHost::new()),
        hub.clone(),
        Some(backend.clone()),
    )
    .await;
    slot.set(server.clone());
    let (agent, adb) = seed_agent(&server, &registry, "alpha").await;
    let owner = agent.db_id.to_string();
    let (_conv, db) = registry.create_session(Some("pinned wake")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &agent)
        .await
        .unwrap();
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    let engine = crate::routine::RoutineEngine::new(registry.chaz_peer().clone(), Some(hub))
        .await
        .unwrap();
    server.set_routine_engine(engine.clone());

    let fire_at = Utc::now() + chrono::Duration::seconds(2);
    adb.upsert_schedule(Schedule::new(
        "due-wake",
        Trigger::OneShot { fire_at },
        "wake up",
        crate::agent_db::ScheduleTarget::Pinned {
            session_db_id: sid.clone(),
        },
    ))
    .await
    .unwrap();
    engine.register_agent(&owner, &adb).await.unwrap();
    let routine_id = crate::routine::RoutineId::new(format!("agent:{owner}:due-wake"));
    assert!(engine.current_generation(&routine_id).await.is_some());

    let before = server.owned_tasks.lock().unwrap().len();
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        // Hold the turn-start gate across dispatch and reload, even if DB work yields.
        let processing = server.processing.lock().await;
        while server.owned_tasks.lock().unwrap().len() == before {
            engine.tick().await;
        }
        let fires = server.owned_tasks.lock().unwrap().split_off(before);
        assert_eq!(fires.len(), 1, "one detached handler must be launched");
        adb.upsert_schedule(Schedule::new(
            "later-wake",
            Trigger::OneShot {
                fire_at: fire_at + chrono::Duration::hours(1),
            },
            "unrelated wake",
            crate::agent_db::ScheduleTarget::Fresh,
        ))
        .await
        .unwrap();
        engine.reload_agent(&owner, &adb).await.unwrap();
        drop(processing);
        for fire in fires {
            fire.await.unwrap();
        }
    })
    .await
    .expect("wait for real-clock dispatch and handler completion");
    slot.clear();

    let session = Session::new(ConversationId(sid.clone()), db).await;
    assert_eq!(
        session
            .entries()
            .iter()
            .filter(|entry| entry.entry_type == EntryType::Message
                && entry.content == "one-shot delivered")
            .count(),
        1,
        "the due handler must deliver one pinned-session output after reload"
    );
    let fires = adb.list_schedule_fires().await.unwrap();
    assert_eq!(fires.len(), 1, "the due handler must record one audit");
    assert_eq!(fires[0].session_db_id, sid);
    assert!(fires[0].fired_at >= fire_at);
    assert!(adb.find_schedule("due-wake").await.unwrap().is_none());
    assert!(engine.current_generation(&routine_id).await.is_none());
    engine.reload_agent(&owner, &adb).await.unwrap();
    assert!(engine.current_generation(&routine_id).await.is_none());
    assert_eq!(mock.recorded_calls().len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn fire_one_shot_skips_replacement_before_engine_reload() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;
    let owner = entry.db_id.to_string();
    let trigger = Trigger::OneShot {
        fire_at: Utc::now() + chrono::Duration::hours(1),
    };
    let mut schedule = Schedule::new(
        "wake",
        trigger,
        "old prompt",
        crate::agent_db::ScheduleTarget::Fresh,
    );
    adb.upsert_schedule(schedule.clone()).await.unwrap();
    let engine = schedule_engine_for(&server, &registry, &owner, &adb).await;
    let mut payload = fresh_schedule_payload(&owner, "wake", "old prompt");
    let generation = engine
        .current_generation(&payload.routine_id())
        .await
        .unwrap();
    payload.generation = Some(generation.clone());

    // Simulate the detached payload waiting until a same-ID edit is
    // committed, but before the engine has seen the new row.
    schedule.prompt = "replacement prompt".into();
    adb.upsert_schedule(schedule.clone()).await.unwrap();
    assert_eq!(
        engine.current_generation(&payload.routine_id()).await,
        Some(generation)
    );

    let result = server.fire_agent_schedule(payload).await;
    assert_eq!(adb.find_schedule("wake").await.unwrap(), Some(schedule));
    assert!(adb.list_schedule_fires().await.unwrap().is_empty());
    assert!(registry.list_sessions().await.unwrap().is_empty());
    result.unwrap();
}

#[tokio::test]
async fn fire_schedule_skips_dispatched_payload_after_removal() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;
    let owner_id = entry.db_id.to_string();
    adb.upsert_schedule(Schedule::new(
        "wake",
        Trigger::Cron {
            expr: "0 0 9 * * *".into(),
        },
        "old prompt",
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();
    let engine = schedule_engine_for(&server, &registry, &owner_id, &adb).await;
    let routine_id = crate::routine::RoutineId::new(format!("agent:{owner_id}:wake"));
    let mut payload = fresh_schedule_payload(&owner_id, "wake", "old prompt");
    payload.generation = engine.current_generation(&routine_id).await;

    adb.remove_schedule("wake").await.unwrap();
    engine.deregister_agent(&owner_id).await;

    server.fire_agent_schedule(payload).await.unwrap();
    assert!(adb.list_schedule_fires().await.unwrap().is_empty());
    assert!(
        registry
            .list_sessions()
            .await
            .unwrap_or_default()
            .is_empty()
    );
}

#[tokio::test]
async fn fire_schedule_skips_dispatched_payload_after_same_id_replacement() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;
    let owner_id = entry.db_id.to_string();
    adb.upsert_schedule(Schedule::new(
        "wake",
        Trigger::Cron {
            expr: "0 0 9 * * *".into(),
        },
        "old prompt",
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();
    let engine = schedule_engine_for(&server, &registry, &owner_id, &adb).await;
    let routine_id = crate::routine::RoutineId::new(format!("agent:{owner_id}:wake"));
    let mut payload = fresh_schedule_payload(&owner_id, "wake", "old prompt");
    payload.generation = engine.current_generation(&routine_id).await;

    adb.upsert_schedule(Schedule::new(
        "wake",
        Trigger::Cron {
            expr: "0 0 10 * * *".into(),
        },
        "replacement prompt",
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();
    engine.reload_agent(&owner_id, &adb).await.unwrap();

    server.fire_agent_schedule(payload).await.unwrap();
    assert!(adb.list_schedule_fires().await.unwrap().is_empty());
    assert!(
        registry
            .list_sessions()
            .await
            .unwrap_or_default()
            .is_empty()
    );
}

#[tokio::test]
async fn fire_schedule_skips_dispatched_payload_after_metadata_edit() {
    // Gap (a): a prompt-only edit keeps the same trigger/slot, so the
    // detached old payload must no longer validate — the generation now
    // names the executable content, not just the slot.
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;
    let owner_id = entry.db_id.to_string();
    adb.upsert_schedule(Schedule::new(
        "wake",
        Trigger::Cron {
            expr: "0 0 9 * * *".into(),
        },
        "old prompt",
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();
    let engine = schedule_engine_for(&server, &registry, &owner_id, &adb).await;
    let routine_id = crate::routine::RoutineId::new(format!("agent:{owner_id}:wake"));
    let mut payload = fresh_schedule_payload(&owner_id, "wake", "old prompt");
    payload.generation = engine.current_generation(&routine_id).await;

    // Metadata-only edit: same trigger, new prompt.
    adb.upsert_schedule(Schedule::new(
        "wake",
        Trigger::Cron {
            expr: "0 0 9 * * *".into(),
        },
        "replacement prompt",
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();
    engine.reload_agent(&owner_id, &adb).await.unwrap();

    server.fire_agent_schedule(payload).await.unwrap();
    assert!(adb.list_schedule_fires().await.unwrap().is_empty());
    assert!(
        registry
            .list_sessions()
            .await
            .unwrap_or_default()
            .is_empty()
    );
}

#[tokio::test]
async fn fire_schedule_runs_dispatched_payload_for_live_entry() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;
    let owner_id = entry.db_id.to_string();
    adb.upsert_schedule(Schedule::new(
        "wake",
        Trigger::OneShot {
            fire_at: Utc::now() + chrono::Duration::hours(1),
        },
        "wake",
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();
    let engine = schedule_engine_for(&server, &registry, &owner_id, &adb).await;
    let routine_id = crate::routine::RoutineId::new(format!("agent:{owner_id}:wake"));
    let mut payload = fresh_schedule_payload(&owner_id, "wake", "wake");
    payload.generation = engine.current_generation(&routine_id).await;

    let result = server.fire_agent_schedule(payload).await;
    assert!(result.is_err(), "empty test backend fails after the gate");
    assert_eq!(adb.list_schedule_fires().await.unwrap().len(), 1);
    assert_eq!(registry.list_sessions().await.unwrap_or_default().len(), 1);
}

#[tokio::test]
async fn fire_schedule_stale_at_turn_start_tears_down_fresh_session() {
    // A remove/replace landing between the pre-check and turn start must
    // not orphan the just-created Fresh session. Hold the processing lock
    // so the fire parks after target resolution (session created), retire
    // the engine entry mid-flight, then release: the late re-check fails
    // and the Fresh session must be torn down, not left Active.
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;
    let owner_id = entry.db_id.to_string();
    adb.upsert_schedule(Schedule::new(
        "wake",
        Trigger::OneShot {
            fire_at: Utc::now() + chrono::Duration::hours(1),
        },
        "wake",
        crate::agent_db::ScheduleTarget::Fresh,
    ))
    .await
    .unwrap();
    let engine = schedule_engine_for(&server, &registry, &owner_id, &adb).await;
    let routine_id = crate::routine::RoutineId::new(format!("agent:{owner_id}:wake"));
    let mut payload = fresh_schedule_payload(&owner_id, "wake", "wake");
    payload.generation = engine.current_generation(&routine_id).await;
    assert!(
        payload.generation.is_some(),
        "engine must seed a generation for the schedule"
    );

    // Park the fire after target resolution (Fresh session already
    // created) by holding the processing mutex it must acquire next.
    let guard = server.processing.lock().await;
    let server_clone = server.clone();
    let fire = tokio::spawn(async move { server_clone.fire_agent_schedule(payload).await });

    // Wait for the Fresh session to appear, then pull the engine entry
    // out from under the parked fire (simulates a remove/replace landing
    // mid-flight).
    let sid = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let sessions = registry.list_sessions().await.unwrap_or_default();
            if let Some(s) = sessions.first() {
                return s.session_db_id.clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fresh session should appear while the fire is parked");
    engine.deregister_agent(&owner_id).await;
    drop(guard);

    let result = fire.await.expect("fire task join");
    assert!(
        result.is_ok(),
        "stale turn-start skip returns Ok: {result:?}"
    );

    // No orphaned session: the row survives (append-only history) but is
    // Closed, the server holds no runtime claim, and nothing was recorded.
    let sessions = registry.list_sessions().await.unwrap_or_default();
    assert_eq!(sessions.len(), 1, "exactly the torn-down session");
    assert!(
        sessions
            .iter()
            .all(|s| s.status == crate::session::SessionStatus::Closed),
        "stale Fresh session must be Closed, not Active"
    );
    assert_eq!(sessions[0].session_db_id, sid);
    assert!(
        !server.is_session_open(&sid).await,
        "server runtime claim must be released"
    );
    assert!(
        !server.processing.lock().await.contains(&sid),
        "processing lock must be released"
    );
    assert!(
        adb.list_schedule_fires().await.unwrap().is_empty(),
        "stale fire must not record a ScheduleFire"
    );
}

#[tokio::test]
async fn fire_pinned_skips_when_session_home_is_another_peer() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, adb) = seed_agent(&server, &registry, "alpha").await;

    let (_conv, session_db) = registry.create_session(Some("chat")).await.unwrap();
    let sid = session_db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();

    // Rewrite the AgentRef's home_pubkey to another peer.
    let other = registry.new_ephemeral_key("other-peer").await.unwrap();
    crate::session::update_meta_on_db(&session_db, |m| {
        m.agents[0].home_pubkey = Some(other.to_string());
    })
    .await
    .unwrap();

    let (payload, schedule) =
        register_pinned_one_shot(&server, &session_db, &entry, &adb, "p1").await;
    assert!(!server.peer_is_home_for(&sid, &entry.display_name).await);
    assert_eq!(server.home_skip_count(&sid, &entry.display_name).await, 0);

    let result = server.fire_agent_schedule(payload).await;
    assert_eq!(
        server.home_skip_count(&sid, &entry.display_name).await,
        1,
        "the Pinned home guard must record the skip"
    );
    assert!(result.is_ok(), "skip path returns Ok: {result:?}");
    assert_eq!(
        adb.find_schedule("p1").await.unwrap().as_ref(),
        Some(&schedule),
        "foreign-home skip must leave the one-shot row unchanged"
    );
    assert!(
        adb.list_schedule_fires().await.unwrap().is_empty(),
        "foreign-home skip must not record a fire"
    );
}

#[tokio::test]
async fn watcher_registers_exposed_sessions_only() {
    // The daemon's agent-registry watcher must register sessions a bridge
    // exposed (so the agent answers them) and leave attached-but-unexposed
    // sessions alone. Single-peer stand-in for the cross-peer flow.
    let (instance, server, registry) = server_fixture().await;
    let agent = crate::session::test_helpers::make_agent_entry(&registry, "alpha").await;
    server.agent_index().register(agent.clone());

    // Exposed on a bridge → must be registered.
    let (_c, sdb) = registry.create_session(Some("exposed")).await.unwrap();
    let exposed = sdb.root_id().to_string();
    registry
        .attach_agent_to_session(&exposed, &agent)
        .await
        .unwrap();
    let adb = registry
        .open_agent_db(&agent.db_id, Some(&agent.pubkey))
        .await
        .unwrap()
        .unwrap();
    adb.expose_session_on(&exposed, "matrix").await.unwrap();

    // A known device with a published login, but no operator-approved route.
    // Having a peer record makes the old login-hint adoption path actionable.
    instance.enable_sync().await.unwrap();
    let sync = instance.sync().unwrap();
    let peer = registry.new_ephemeral_key("matrix-device").await.unwrap();
    sync.register_peer(&peer, None).await.unwrap();
    adb.register_login(crate::agent_db::LoginRef {
        kind: "matrix".into(),
        identifier: "@bridge:example.org".into(),
        bridge_db_id: "credentials".into(),
        peer_pubkey: Some(peer.to_string()),
        agent_pubkey: None,
        sync_addresses: vec![("http".into(), "127.0.0.1:8766".into())],
    })
    .await
    .unwrap();

    // Attached but never exposed → must be skipped.
    let (_c2, sdb2) = registry.create_session(Some("private")).await.unwrap();
    let private = sdb2.root_id().to_string();
    registry
        .attach_agent_to_session(&private, &agent)
        .await
        .unwrap();

    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let backend = crate::backends::BackendManager::new(&None, secrets);
    super::build::register_exposed_sessions(&server, &registry, &backend).await;

    assert!(
        server.is_watching_session(&exposed).await,
        "exposed session must be registered for the agent to answer"
    );
    assert!(
        !server.is_watching_session(&private).await,
        "attached-but-unexposed session must be skipped"
    );
    assert!(
        sync.get_peer_addresses(&peer, Some("http"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !sync
            .is_tree_synced_with_peer(&peer, adb.database().root_id())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn exposed_session_pull_logs_connection_failure_not_denial() {
    use eidetica::testing::{SimLoopback, SimNetwork, TestTransport};
    use tracing::instrument::WithSubscriber;

    let (daemon, server, registry) = server_fixture().await;
    let (_, adb) = seed_agent(&server, &registry, "alpha").await;
    let (bridge, bridge_registry) = crate::session::test_helpers::make_registry_with_sync().await;
    let (_, remote_session) = bridge_registry
        .create_session(Some("remote"))
        .await
        .unwrap();
    let root = remote_session.root_id();
    let session_id = root.to_string();
    adb.expose_session_on(&session_id, "matrix").await.unwrap();
    assert!(!daemon.has_entry(root).await);

    daemon.enable_sync().await.unwrap();
    let sync = daemon.sync().unwrap();
    let bridge_sync = bridge.sync().unwrap();
    let network = SimNetwork::new();
    let transport = SimLoopback::new(network.clone());
    let daemon_addr = transport.serve(&sync).await.unwrap();
    let bridge_addr = transport.serve(&bridge_sync).await.unwrap();
    let peer = bridge_sync.get_device_pubkey().unwrap();
    sync.register_peer(&peer, None).await.unwrap();
    sync.add_peer_address(&peer, bridge_addr.clone())
        .await
        .unwrap();
    sync.add_tree_sync(&peer, adb.database().root_id())
        .await
        .unwrap();
    // The only route returns ConnectionFailed rather than hanging or serving a rejection.
    network.partition(&daemon_addr, &bridge_addr);

    let mock = Arc::new(crate::test_support::MockBackend::new());
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let backend = BackendManager::with_mock(mock.clone(), secrets);
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("chaz_core::server::build=debug")
        .without_time()
        .with_ansi(false)
        .with_writer(log.reopen().unwrap())
        .finish();
    super::build::register_exposed_sessions(&server, &registry, &backend)
        .with_subscriber(subscriber)
        .await;

    let logs = std::fs::read_to_string(log.path()).unwrap();
    let session_field = format!("session_db_id={session_id:?}");
    let peer_field = format!("peer={peer}");
    let session_events = logs
        .lines()
        .filter(|line| line.split_whitespace().any(|f| f == session_field));
    let mut peer_events = Vec::new();
    for line in session_events {
        let lower = line.to_ascii_lowercase();
        assert!(
            !lower.contains("denied") && !lower.contains("refus"),
            "transport failure mislabeled as denial/refusal: {line}"
        );
        if line.split_whitespace().any(|f| f == peer_field) {
            peer_events.push(line);
        }
    }
    let [event] = peer_events.as_slice() else {
        panic!("expected one acquisition event for {peer} and {session_id}, got:\n{logs}");
    };
    let failure = format!(
        "Failed to connect to {}: sim link partitioned",
        bridge_addr.address
    );
    assert!(
        event.contains("Peer did not serve session tree:"),
        "{event}"
    );
    assert!(event.contains(&failure), "{event}");
    assert!(mock.recorded_calls().is_empty());
}

#[tokio::test]
async fn exposed_session_uses_verified_sync_signer_during_partial_sync() {
    use eidetica::auth::types::{
        DelegatedTreeRef, DelegationStep, PermissionBounds, SigKey, TreeReference,
    };
    use eidetica::backend::VerificationStatus;
    use eidetica::database::DatabaseKey;

    let (instance, server, registry) = server_fixture().await;
    let agent = crate::session::test_helpers::make_agent_entry(&registry, "alpha").await;
    server.agent_index().register(agent.clone());
    let adb = registry
        .open_agent_db(&agent.db_id, Some(&agent.pubkey))
        .await
        .unwrap()
        .unwrap();
    let parent = adb.database();
    // Only the delegated route is held by this peer, like a bridge-created session.
    let child = eidetica::Database::create(
        &instance,
        eidetica::auth::crypto::PrivateKey::generate(),
        eidetica::crdt::Doc::new(),
    )
    .await
    .unwrap();
    let txn = child.new_transaction().await.unwrap();
    txn.get_settings()
        .unwrap()
        .add_delegated_tree(DelegatedTreeRef {
            permission_bounds: PermissionBounds {
                max: eidetica::auth::Permission::Admin(0),
                min: None,
            },
            tree: TreeReference {
                root: parent.root_id().clone(),
                tips: parent.snapshot().await.unwrap().into_tips(),
            },
        })
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let identity = SigKey::Delegation {
        path: vec![DelegationStep {
            tree: parent.root_id().clone(),
            tips: parent.snapshot().await.unwrap().into_tips(),
        }],
        hint: SigKey::from_pubkey(&agent.pubkey).hint().clone(),
    };
    let key = {
        let mut user = registry.user_for_tests().await;
        user.map_key(&agent.pubkey, child.root_id(), identity)
            .await
            .unwrap();
        user.get_signing_key(&agent.pubkey).unwrap()
    };
    // The session and the agent registry agree on the attached Agent DB.
    crate::session::update_meta_on_db(&child, |meta| {
        meta.agents.push(crate::session::AgentRef {
            db_id: agent.db_id.to_string(),
            display_name: agent.display_name.clone(),
            home_pubkey: Some(agent.pubkey.to_string()),
        });
    })
    .await
    .unwrap();
    let id = child.root_id().to_string();
    adb.expose_session_on(&id, "matrix").await.unwrap();
    registry
        .open_session(&id)
        .await
        .expect("complete parent permits native discovery");
    let verified = parent.snapshot().await.unwrap();

    // Real native commits on a second peer, delivered descendant-before-ancestor.
    let (source, _source_user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("source", "test-password"),
    )
    .await
    .unwrap();
    for entry in parent.get_all_entries().await.unwrap() {
        source
            .backend()
            .local_engine()
            .unwrap()
            .put(entry)
            .await
            .unwrap();
    }
    let remote = eidetica::Database::open(&source, parent.root_id())
        .await
        .unwrap()
        .with_key(DatabaseKey::new(key.clone()));
    assert_eq!(remote.verify().await.unwrap().failed, 0);
    let txn = remote.new_transaction().await.unwrap();
    txn.get_store::<eidetica::store::DocStore>("delayed")
        .await
        .unwrap()
        .set_string("stage", "ancestor")
        .await
        .unwrap();
    let ancestor = txn.commit().await.unwrap();
    let txn = remote.new_transaction().await.unwrap();
    txn.get_store::<eidetica::store::DocStore>("delayed")
        .await
        .unwrap()
        .set_string("stage", "descendant")
        .await
        .unwrap();
    let descendant = txn.commit().await.unwrap();
    let engine = instance.backend().local_engine().unwrap();
    engine
        .put(remote.get_entry(&descendant).await.unwrap())
        .await
        .unwrap();
    assert_eq!(parent.verify().await.unwrap().failed, 0);
    assert_eq!(parent.snapshot().await.unwrap(), verified);
    assert_eq!(
        engine.get_verification_status(&descendant).await.unwrap(),
        VerificationStatus::Unverified
    );
    let discovered = eidetica::Database::find_sigkeys(&instance, child.root_id(), &agent.pubkey)
        .await
        .unwrap();
    assert!(
        !discovered.is_empty(),
        "verified signer remains discoverable"
    );
    assert!(discovered.iter().all(|(identity, _)| {
        matches!(identity, SigKey::Delegation { path, .. } if path.len() == 1 && path[0].tree == *parent.root_id() && path[0].tips == verified.tips())
    }));
    // Registration uses the accepted parent state, never the pending raw tip.
    registry.open_session_with_signer(&id).await.unwrap();
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let backend = crate::backends::BackendManager::new(&None, secrets);
    super::build::register_exposed_sessions(&server, &registry, &backend).await;
    assert!(registry.is_sync_enabled_for(child.root_id()).await.unwrap());
    assert!(server.is_watching_session(&id).await);
    assert_eq!(
        engine.get_verification_status(&descendant).await.unwrap(),
        VerificationStatus::Unverified
    );

    engine
        .put(remote.get_entry(&ancestor).await.unwrap())
        .await
        .unwrap();
    let report = parent.verify().await.unwrap();
    assert_eq!(report.failed, 0);
    assert_eq!(
        engine.get_verification_status(&descendant).await.unwrap(),
        VerificationStatus::Verified
    );
    // The existing agent-registry watcher performs this rescan on verified arrival.
    super::build::register_exposed_sessions(&server, &registry, &backend).await;
    assert!(registry.is_sync_enabled_for(child.root_id()).await.unwrap());
    assert!(server.is_watching_session(&id).await);
    let (_, writer, signer) = registry.open_session_with_signer(&id).await.unwrap();
    assert_eq!(signer.unwrap().public_key(), key.public_key());
    assert_eq!(writer.root_id(), child.root_id());
    assert!(
        matches!(writer.auth_identity(), Some(SigKey::Delegation { path, .. }) if path.len() == 1 && path[0].tree == *parent.root_id() && path[0].tips == vec![descendant])
    );
}

// ---------------------------------------------------------------------------
// Track A: transport/runtime split (`watch_session` + `claim_runtime`).
// ---------------------------------------------------------------------------

/// Make a fresh, registry-backed session and a no-op backend for the
/// runtime-ownership tests.
async fn fresh_session_and_backend(
    registry: &Arc<crate::session::SessionRegistry>,
) -> (eidetica::Database, crate::backends::BackendManager) {
    let (_conv, session_db) = registry.create_session(Some("chat")).await.unwrap();
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let backend = crate::backends::BackendManager::new(&None, secrets);
    (session_db, backend)
}

#[tokio::test]
async fn watch_session_is_transport_only_no_runtime_claim() {
    let (_instance, server, registry) = server_fixture().await;
    let (session_db, backend) = fresh_session_and_backend(&registry).await;
    let session_db_id = session_db.root_id().to_string();

    // Transport only: subscribes to I/O, but takes no runtime ownership.
    server
        .watch_session(&session_db, backend, Some("agent".to_string()), None)
        .await
        .unwrap();

    assert!(
        server.is_watching_session(&session_db_id).await,
        "watch_session wires transport"
    );
    assert!(
        server.runtime_owner_of(&session_db_id).is_none(),
        "watch_session must NOT claim runtime — no agent, no status"
    );
}

#[tokio::test]
async fn claim_runtime_fires_exactly_once_second_caller_errors() {
    let (_instance, server, registry) = server_fixture().await;
    let (session_db, backend) = fresh_session_and_backend(&registry).await;
    let session_db_id = session_db.root_id().to_string();

    server
        .watch_session(&session_db, backend, Some("agent".to_string()), None)
        .await
        .unwrap();

    // First claimant wins.
    let claimed = server
        .claim_runtime(
            &session_db,
            "agent".to_string(),
            0,
            crate::config::RuntimeMode::Always,
        )
        .await
        .unwrap();
    assert!(claimed, "first claim_runtime must take ownership");
    assert!(
        server.runtime_owner_of(&session_db_id).is_some(),
        "ownership recorded after the first claim"
    );

    // A second distinct caller is refused under `Always`.
    let second = server
        .claim_runtime(
            &session_db,
            "agent".to_string(),
            0,
            crate::config::RuntimeMode::Always,
        )
        .await;
    assert!(
        second.is_err(),
        "second claim_runtime under Always must error — ownership fires exactly once"
    );
}

#[tokio::test]
async fn claim_runtime_auto_skips_when_already_claimed() {
    let (_instance, server, registry) = server_fixture().await;
    let (session_db, backend) = fresh_session_and_backend(&registry).await;

    server
        .watch_session(&session_db, backend, Some("agent".to_string()), None)
        .await
        .unwrap();

    assert!(
        server
            .claim_runtime(
                &session_db,
                "agent".to_string(),
                0,
                crate::config::RuntimeMode::Auto
            )
            .await
            .unwrap(),
        "first Auto claim takes ownership"
    );

    // Auto gracefully skips (no error) when the session is already owned.
    let again = server
        .claim_runtime(
            &session_db,
            "agent".to_string(),
            0,
            crate::config::RuntimeMode::Auto,
        )
        .await
        .unwrap();
    assert!(!again, "Auto must skip (Ok(false)) when already claimed");
}

#[tokio::test]
async fn claim_runtime_never_does_not_claim() {
    let (_instance, server, registry) = server_fixture().await;
    let (session_db, backend) = fresh_session_and_backend(&registry).await;
    let session_db_id = session_db.root_id().to_string();

    server
        .watch_session(&session_db, backend, Some("agent".to_string()), None)
        .await
        .unwrap();

    let claimed = server
        .claim_runtime(
            &session_db,
            "agent".to_string(),
            0,
            crate::config::RuntimeMode::Never,
        )
        .await
        .unwrap();
    assert!(!claimed, "Never must never claim");
    assert!(
        server.runtime_owner_of(&session_db_id).is_none(),
        "Never leaves the session unowned — pure transport"
    );
}

#[tokio::test]
async fn deregister_session_releases_runtime_claim() {
    let (_instance, server, registry) = server_fixture().await;
    let (session_db, backend) = fresh_session_and_backend(&registry).await;
    let session_db_id = session_db.root_id().to_string();

    server
        .register_session(&session_db, backend, Some("agent".to_string()), None)
        .await
        .unwrap();
    assert!(
        server.runtime_owner_of(&session_db_id).is_some(),
        "register_session (Auto default) claims runtime"
    );

    server.deregister_session(&session_db_id).await;
    assert!(
        server.runtime_owner_of(&session_db_id).is_none(),
        "deregister_session releases the runtime claim so it can be re-claimed"
    );
}

/// A local commit must wake the agent without a synced update.
#[tokio::test]
async fn a_local_write_wakes_the_agent() {
    use crate::test_support::MockBackend;

    let (_instance, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);

    let (_conv, session_db) = registry.create_session(Some("t")).await.unwrap();
    let sid = session_db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();

    let mock = Arc::new(MockBackend::new());
    mock.push_text("ack from the host");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&session_db, backend, Some("alpha".to_string()), None)
        .await
        .unwrap();

    write_user_message(&session_db, &sid).await;

    assert!(
        await_agent_reply(&session_db, &sid, "alpha").await,
        "a locally committed write must drive the agent loop"
    );
}

async fn write_user_message_with_content(
    session_db: &eidetica::Database,
    sid: &str,
    content: &str,
) -> crate::session::TurnRequestId {
    let entry = crate::session::SessionEntry {
        sender: "user".to_string(),
        content: content.to_string(),
        timestamp: Utc::now(),
        entry_type: EntryType::Message,
        metadata: None,
        routing: None,
    };
    let mut session = crate::session::Session::new(
        crate::types::ConversationId(sid.to_string()),
        session_db.clone(),
    )
    .await;
    session.add_entry(entry).await.unwrap()
}

async fn await_call_count(mock: &crate::test_support::MockBackend, expected: usize) {
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            if mock.recorded_calls().len() >= expected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("backend call count did not advance");
}

async fn await_no_processing(server: &Server, sid: &str) {
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            if !server.processing.lock().await.contains(sid) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("turn did not finish");
}

#[tokio::test]
async fn request_before_observer_attach_is_reconciled_once() {
    use crate::test_support::MockBackend;

    let (_instance, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("t")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid, "before attach").await;

    let mock = Arc::new(MockBackend::new());
    mock.push_text("only reply");
    mock.push_text("duplicate reply");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
    await_no_processing(&server, &sid).await;
    for _ in 0..3 {
        server
            .notify_tx
            .send(ProcessingCommand::Wake(sid.clone()))
            .await
            .unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    assert_eq!(mock.recorded_calls().len(), 1);
    let session = Session::new(ConversationId(sid), db).await;
    assert!(
        session
            .attempts_for_test()
            .await
            .iter()
            .all(|attempt| { attempt.status == crate::session::TurnAttemptStatus::Completed })
    );
}

#[tokio::test]
async fn legacy_transcript_is_baselined_before_executor_registration() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("legacy")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();

    // Remove the new-session marker to model an older database, then write
    // completed history that includes a sender no longer in the registry.
    let txn = db.new_transaction().await.unwrap();
    let meta = txn
        .get_store::<eidetica::store::DocStore>("meta")
        .await
        .unwrap();
    meta.delete("turn_request_schema").await.unwrap();
    meta.delete("turn_request_baseline").await.unwrap();
    let entries = txn
        .get_store::<eidetica::store::Table<SessionEntry>>("entries")
        .await
        .unwrap();
    for (sender, content) in [
        ("user", "old one"),
        ("retired-agent", "old reply"),
        ("user", "old two"),
        ("alpha", "old reply two"),
    ] {
        entries
            .insert(SessionEntry {
                sender: sender.into(),
                content: content.into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
    }
    txn.commit().await.unwrap();

    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("new reply");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(mock.recorded_calls().is_empty());

    write_user_message_with_content(&db, &sid, "new work").await;
    await_call_count(&mock, 1).await;
    await_no_processing(&server, &sid).await;
    assert_eq!(mock.recorded_calls().len(), 1);
}

#[tokio::test]
async fn rejected_retry_does_not_mutate_attempts() {
    let (_instance, server, registry) = server_fixture().await;
    let (_conv, db) = registry.create_session(Some("retry")).await.unwrap();
    let sid = db.root_id().to_string();
    let request_id = write_user_message_with_content(&db, &sid, "retry me").await;
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    session
        .start_turn_attempt(request_id.clone())
        .await
        .unwrap();
    let before = session.attempts_for_test().await.len();

    let request = crate::session::SessionCommandRequest {
        command_id: TurnRequestId::parse("rejected-retry"),
        sender: "user".into(),
        created_at: Utc::now(),
        command: crate::session::SessionCommand::Retry {
            target_request_id: TurnRequestId::parse("unknown"),
            expected_interrupted_attempt_id: "missing".into(),
        },
    };
    session.submit_command(request).await.unwrap();
    server
        .watch_session(
            &db,
            crate::backends::BackendManager::new(
                &None,
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            ),
            Some("agent".into()),
            None,
        )
        .await
        .unwrap();
    server
        .notify_tx
        .send(ProcessingCommand::Wake(sid.clone()))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if session
                .command_result(&TurnRequestId::parse("rejected-retry"))
                .await
                .unwrap()
                .is_some()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        session
            .attempts_for_test()
            .await
            .iter()
            .filter(|attempt| attempt.request_id == request_id)
            .count(),
        before
    );
}

#[tokio::test]
async fn concurrent_retries_accept_exactly_one_attempt() {
    let (_instance, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("retry-race")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    let request_id = write_user_message_with_content(&db, &sid, "retry once").await;
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    session
        .start_turn_attempt(request_id.clone())
        .await
        .unwrap();

    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("one retry");
    let gate = mock.block_next_call();
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();

    let first = {
        let server = server.clone();
        let sid = sid.clone();
        let request_id = request_id.clone();
        tokio::spawn(async move { server.retry_interrupted_turn(&sid, &request_id).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(1), gate.wait_started())
        .await
        .unwrap();
    let second = server.retry_interrupted_turn(&sid, &request_id).await;
    gate.release();
    assert!(first.await.unwrap().is_ok());
    assert!(second.is_err());
    await_no_processing(&server, &sid).await;
    assert_eq!(mock.recorded_calls().len(), 1);
}

#[tokio::test]
async fn client_server_cannot_register_execution_or_retry() {
    let (_instance, executor, registry) = server_fixture().await;
    let (_conv, db) = registry.create_session(Some("client")).await.unwrap();
    let sid = db.root_id().to_string();
    let request_id = write_user_message_with_content(&db, &sid, "client request").await;
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let attempt = session
        .start_turn_attempt(request_id.clone())
        .await
        .unwrap();
    drop(executor);

    let client = client_server_fixture_from_registry(registry.clone()).await;
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("must not run");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    assert!(
        client
            .register_session(&db, backend, Some("agent".into()), None)
            .await
            .unwrap_err()
            .to_string()
            .contains("no executor loop")
    );
    assert_eq!(session.attempts_for_test().await, vec![attempt]);
    assert!(mock.recorded_calls().is_empty());
    assert!(client.routine_engine().is_none());

    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    client
        .watch_session(&db, backend, Some("agent".into()), None)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(client.interrupted_turns(&sid).await.is_ok());
    assert!(mock.recorded_calls().is_empty());
}

#[tokio::test]
async fn client_compact_runs_on_executor_and_preserves_concurrent_message() {
    let (_instance, executor, registry) = server_fixture().await;
    let (_conv, db) = registry
        .create_session(Some("compact-command"))
        .await
        .unwrap();
    let sid = db.root_id().to_string();
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_simple_text("durable compact summary");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    executor
        .register_session(&db, backend, Some("agent".into()), None)
        .await
        .unwrap();
    for content in ["one", "two", "three"] {
        let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
        session
            .add_entry(SessionEntry {
                sender: "agent".into(),
                content: content.into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
    }
    let source_snapshot = db.snapshot().await.unwrap();
    let client = client_server_fixture_from_registry(registry.clone()).await;
    let client_calls_before = mock.simple_call_count();
    let request = crate::session::SessionCommandRequest {
        command_id: TurnRequestId::parse("compact-stable-id"),
        sender: "user".into(),
        created_at: Utc::now(),
        command: crate::session::SessionCommand::Compact {
            source_snapshot: source_snapshot.clone(),
        },
    };
    let submitted = {
        let observer = client.observe_session_command(&sid).await.unwrap();
        let client_session = Session::new(ConversationId(sid.clone()), db.clone()).await;
        tokio::spawn(async move {
            client_session.submit_command(request).await.unwrap();
            observer
                .wait(&TurnRequestId::parse("compact-stable-id"))
                .await
        })
    };
    let mut concurrent = Session::new(ConversationId(sid.clone()), db.clone()).await;
    concurrent
        .add_entry(SessionEntry {
            sender: "agent".into(),
            content: "arrived during compact".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let result = submitted.await.unwrap().unwrap();
    assert!(matches!(
        result.outcome,
        crate::session::SessionCommandOutcome::Compact { .. }
    ));
    assert_eq!(mock.simple_call_count(), client_calls_before + 1);
    let observed = Session::new(ConversationId(sid), db).await;
    let context = observed.context_entries().await.unwrap();
    assert_eq!(context[0].entry_type, EntryType::Summary);
    assert_eq!(context[0].content, "durable compact summary");
    assert!(
        context
            .iter()
            .any(|entry| entry.content == "arrived during compact")
    );
}

#[tokio::test]
async fn command_dispatch_compact_makes_zero_client_model_calls() {
    let (_instance, executor, registry) = server_fixture().await;
    let (_conv, db) = registry
        .create_session(Some("compact-dispatch"))
        .await
        .unwrap();
    let sid = db.root_id().to_string();
    for content in ["one", "two", "three"] {
        let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
        session
            .add_entry(SessionEntry {
                sender: "agent".into(),
                content: content.into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
    }
    let executor_mock = Arc::new(crate::test_support::MockBackend::new());
    executor_mock.push_simple_text("executor summary");
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    executor
        .register_session(
            &db,
            crate::backends::BackendManager::with_mock(executor_mock.clone(), secrets.clone()),
            Some("agent".into()),
            None,
        )
        .await
        .unwrap();
    let client = client_server_fixture_from_registry(registry).await;
    let client_mock = Arc::new(crate::test_support::MockBackend::new());
    client_mock.push_simple_text("must not run");
    let client_backend =
        crate::backends::BackendManager::with_mock(client_mock.clone(), secrets.clone());
    let context = crate::commands::CommandContext {
        server: &client,
        secrets: &secrets,
        backend: &client_backend,
        session_db_id: &sid,
        session_db: &db,
        current_agent: "agent",
        session_name: Some("compact-dispatch"),
    };
    let outcome = crate::commands::dispatch(crate::commands::Command::Compact, &context).await;
    assert!(matches!(outcome, crate::commands::CommandOutcome::Text(_)));
    assert_eq!(executor_mock.simple_call_count(), 1);
    assert_eq!(client_mock.simple_call_count(), 0);
}

#[tokio::test]
async fn successive_compactions_use_the_prior_native_snapshot_boundary() {
    let (_instance, executor, registry) = server_fixture().await;
    let (_conv, db) = registry
        .create_session(Some("successive-compact"))
        .await
        .unwrap();
    let sid = db.root_id().to_string();
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_simple_text("first summary");
    mock.push_simple_text("second summary");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    executor
        .register_session(&db, backend, Some("default".into()), None)
        .await
        .unwrap();
    // Use the fixture's registered agent; an unknown sender queues a normal turn.
    for content in ["old one", "old two", "old three"] {
        let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
        session
            .add_entry(SessionEntry {
                sender: "default".into(),
                content: content.into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
    }
    let submit = |id: &str, snapshot| crate::session::SessionCommandRequest {
        command_id: TurnRequestId::parse(id),
        sender: "user".into(),
        created_at: Utc::now(),
        command: crate::session::SessionCommand::Compact {
            source_snapshot: snapshot,
        },
    };
    let first = executor
        .submit_session_command(&sid, submit("compact-first", db.snapshot().await.unwrap()))
        .await
        .unwrap();
    assert!(
        matches!(
            first.outcome,
            crate::session::SessionCommandOutcome::Compact { ref summary } if summary == "first summary"
        ),
        "unexpected first outcome: {:?}",
        first.outcome
    );
    for content in ["new one", "new two"] {
        let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
        session
            .add_entry(SessionEntry {
                sender: "default".into(),
                content: content.into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
    }
    let second = executor
        .submit_session_command(&sid, submit("compact-second", db.snapshot().await.unwrap()))
        .await
        .unwrap();
    assert!(
        matches!(
            second.outcome,
            crate::session::SessionCommandOutcome::Compact { ref summary } if summary == "second summary"
        ),
        "unexpected second outcome: {:?}",
        second.outcome
    );
    let context = Session::new(ConversationId(sid), db)
        .await
        .context_entries()
        .await
        .unwrap();
    assert_eq!(context.len(), 1, "{context:?}");
    assert_eq!(context[0].content, "second summary");
    assert_eq!(mock.simple_call_count(), 2);
    assert!(mock.recorded_calls().is_empty());
}

#[tokio::test]
async fn repeated_command_id_is_idempotent() {
    let (_instance, server, registry) = server_fixture().await;
    let (_conv, db) = registry
        .create_session(Some("command-dedup"))
        .await
        .unwrap();
    let sid = db.root_id().to_string();
    for content in ["one", "two", "three"] {
        let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
        session
            .add_entry(SessionEntry {
                sender: "agent".into(),
                content: content.into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
    }
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_simple_text("one summary");
    server
        .register_session(
            &db,
            crate::backends::BackendManager::with_mock(
                mock.clone(),
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            ),
            Some("agent".into()),
            None,
        )
        .await
        .unwrap();
    let request = crate::session::SessionCommandRequest {
        command_id: TurnRequestId::parse("same-command"),
        sender: "user".into(),
        created_at: Utc::now(),
        command: crate::session::SessionCommand::Compact {
            source_snapshot: db.snapshot().await.unwrap(),
        },
    };
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    session.submit_command(request.clone()).await.unwrap();
    session.submit_command(request).await.unwrap();
    server
        .notify_tx
        .send(ProcessingCommand::Wake(sid.clone()))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if session
                .command_result(&TurnRequestId::parse("same-command"))
                .await
                .unwrap()
                .is_some()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    for _ in 0..3 {
        server
            .notify_tx
            .send(ProcessingCommand::Wake(sid.clone()))
            .await
            .unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(mock.simple_call_count(), 1);
    assert_eq!(
        session
            .command_requests(&Default::default())
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn durable_retry_precondition_accepts_only_one_intent() {
    let (_instance, server, registry) = server_fixture().await;
    let (_conv, db) = registry
        .create_session(Some("durable-retry"))
        .await
        .unwrap();
    let sid = db.root_id().to_string();
    let target_id = write_user_message_with_content(&db, &sid, "retry target").await;
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let interrupted = session.start_turn_attempt(target_id.clone()).await.unwrap();
    let make_request = |id: &str| crate::session::SessionCommandRequest {
        command_id: TurnRequestId::parse(id),
        sender: "user".into(),
        created_at: Utc::now(),
        command: crate::session::SessionCommand::Retry {
            target_request_id: target_id.clone(),
            expected_interrupted_attempt_id: interrupted.attempt_id.clone(),
        },
    };
    session
        .submit_command(make_request("retry-one"))
        .await
        .unwrap();
    session
        .submit_command(make_request("retry-two"))
        .await
        .unwrap();
    server
        .watch_session(
            &db,
            crate::backends::BackendManager::new(
                &None,
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            ),
            Some("agent".into()),
            None,
        )
        .await
        .unwrap();
    server
        .notify_tx
        .send(ProcessingCommand::Wake(sid.clone()))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if session
                .command_result(&TurnRequestId::parse("retry-two"))
                .await
                .unwrap()
                .is_some()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let results = ["retry-one", "retry-two"]
        .into_iter()
        .map(TurnRequestId::parse)
        .collect::<Vec<_>>();
    let first = session.command_result(&results[0]).await.unwrap().unwrap();
    let second = session.command_result(&results[1]).await.unwrap().unwrap();
    assert_eq!(
        [first, second]
            .iter()
            .filter(|result| matches!(
                result.outcome,
                crate::session::SessionCommandOutcome::RetryAccepted { .. }
            ))
            .count(),
        1
    );
}

#[tokio::test]
async fn request_before_attempt_start_survives_restart_as_queued() {
    let (_instance, old_server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&old_server, &registry, "alpha").await;
    register_alpha_agent_runtime(&old_server);
    let (_conv, db) = registry.create_session(Some("t")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid, "queued across restart").await;
    drop(old_server);

    let (_instance2, restarted, _registry2) = server_fixture_from_registry(registry.clone()).await;
    register_alpha_agent_runtime(&restarted);
    restarted.agent_index().register(entry);
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("recovered");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    restarted
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
    await_no_processing(&restarted, &sid).await;
    assert!(restarted.interrupted_turns(&sid).await.unwrap().is_empty());
}

#[tokio::test]
async fn second_turn_during_first_response_is_preserved() {
    use crate::test_support::MockBackend;

    let (_instance, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("t")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    let mock = Arc::new(MockBackend::new());
    mock.push_text("first reply");
    mock.push_text("second reply");
    mock.push_text("duplicate reply");
    let gate = mock.block_next_call();
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();

    write_user_message_with_content(&db, &sid, "first").await;
    tokio::time::timeout(std::time::Duration::from_secs(1), gate.wait_started())
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid, "second").await;
    gate.release();
    await_call_count(&mock, 2).await;
    await_no_processing(&server, &sid).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    assert_eq!(mock.recorded_calls().len(), 2);
    assert!(
        mock.recorded_calls()[1]
            .messages
            .iter()
            .any(|message| matches!(
                message,
                crate::runtime::RuntimeMessage::User(content) if content == "second"
            ))
    );
}

#[tokio::test]
async fn transcript_commits_full_tool_exchange_before_progression() {
    use crate::test_support::MockBackend;
    use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
    use serde_json::{Value, json};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct LongTool(Arc<AtomicUsize>);
    impl Tool for LongTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "long".into(),
                description: "returns a long result".into(),
                parameters: json!({"type":"object"}),
            }
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a ToolContext,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + 'a>>
        {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("x".repeat(700)) })
        }
    }

    let (_instance, server, registry) = server_fixture().await;
    let calls = Arc::new(AtomicUsize::new(0));
    server.tools.register(LongTool(calls.clone()));
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("transcript")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    let request_id = write_user_message_with_content(&db, &sid, "run it").await;
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls(vec![(
        "call-stable".into(),
        "long".into(),
        "{\"k\":1}".into(),
    )]);
    mock.push_text("done");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    await_call_count(&mock, 2).await;
    await_no_processing(&server, &sid).await;

    let reopened = Session::new(ConversationId(sid), db).await;
    let attempt = reopened
        .attempts_for_test()
        .await
        .into_iter()
        .next()
        .unwrap();
    let transcript = reopened.turn_transcript(&attempt.attempt_id).await.unwrap();
    assert_eq!(transcript.len(), 3);
    assert!(
        transcript
            .iter()
            .enumerate()
            .all(|(index, record)| record.request_id == request_id
                && record.attempt_id == attempt.attempt_id
                && record.sequence == index as u64)
    );
    assert!(matches!(&transcript[0].message,
        crate::session::TurnTranscriptMessage::ModelResponse { tool_calls, .. }
        if tool_calls[0].id == "call-stable" && tool_calls[0].arguments == "{\"k\":1}"
    ));
    assert!(matches!(&transcript[1].message,
        crate::session::TurnTranscriptMessage::ToolResult { call_id, output, .. }
        if call_id == "call-stable" && output.len() == 700
    ));
    assert!(matches!(
        &transcript[2].message,
        crate::session::TurnTranscriptMessage::ModelResponse { terminal: true, .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        reopened
            .entries()
            .iter()
            .filter(|e| e.content == "done")
            .count(),
        1
    );
}

#[tokio::test]
async fn executor_turn_keeps_tools_past_former_iteration_cap() {
    // A live executor turn is not capped by the Agent's `max_spawn_depth`
    // (1 here, and the former default of 10 is also exceeded): every model
    // request offers tools until the model replies without a tool call.
    use crate::test_support::MockBackend;
    use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
    use serde_json::{Value, json};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Step(Arc<AtomicUsize>);
    impl Tool for Step {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "step".into(),
                description: "advances one step".into(),
                parameters: json!({"type":"object"}),
            }
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a ToolContext,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + 'a>>
        {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(format!("step {n}")) })
        }
    }

    const ROUNDS: usize = 12;
    let (_instance, server, registry) = server_fixture().await;
    let calls = Arc::new(AtomicUsize::new(0));
    server.tools.register(Step(calls.clone()));
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("long-turn")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid, "keep going").await;
    let mock = Arc::new(MockBackend::new());
    for i in 0..ROUNDS {
        mock.push_tool_calls(vec![(format!("call-{i}"), "step".into(), "{}".into())]);
    }
    mock.push_text("finished all steps");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    await_call_count(&mock, ROUNDS + 1).await;
    await_no_processing(&server, &sid).await;

    assert_eq!(calls.load(Ordering::SeqCst), ROUNDS);
    let recorded = mock.recorded_calls();
    assert_eq!(recorded.len(), ROUNDS + 1);
    assert!(
        recorded.iter().all(|call| !call.tools.is_empty()),
        "no model request withholds tools"
    );
    let reopened = Session::new(ConversationId(sid), db).await;
    assert_eq!(
        reopened
            .entries()
            .iter()
            .filter(|e| e.content == "finished all steps")
            .count(),
        1
    );
}

#[tokio::test]
async fn next_turn_replays_prior_native_tool_exchange() {
    use crate::test_support::MockBackend;
    use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
    use serde_json::{Value, json};
    use std::pin::Pin;

    struct Search;
    impl Tool for Search {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "kagi__search".into(),
                description: "search".into(),
                parameters: json!({"type":"object"}),
            }
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a ToolContext,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + 'a>>
        {
            // Whitespace avoids pathological tokenization; two spaces keep the cap inside UTF-8.
            Box::pin(async { Ok(format!("the retrieved result {}", "🦊  ".repeat(17_067))) })
        }
    }
    let (_instance, server, registry) = server_fixture().await;
    server.tools.register(Search);
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("replay")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid, "search it").await;
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls(vec![(
        "kagi-id".into(),
        "kagi__search".into(),
        "{\"q\":\"topic\"}".into(),
    )]);
    mock.push_text("I found it");
    mock.push_text("Yes, I searched");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    await_call_count(&mock, 2).await;
    await_no_processing(&server, &sid).await;
    write_user_message_with_content(&db, &sid, "Did you search?").await;
    await_call_count(&mock, 3).await;
    await_no_processing(&server, &sid).await;
    let reopened = Session::new(ConversationId(sid), db).await;
    let (_, history) = reopened.context_with_tool_history().await.unwrap();
    let output = history
        .iter()
        .flatten()
        .find_map(|record| match &record.message {
            crate::session::TurnTranscriptMessage::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .unwrap();
    assert!(output.len() <= 100 * 1024);
    assert!(output.contains("[tool output truncated at 100 KB]"));
    let messages = &mock.recorded_calls()[2].messages;
    assert!(
        messages.iter().any(
            |m| matches!(m, crate::runtime::RuntimeMessage::Assistant(s) if s == "I found it")
        )
    );
    assert!(
        matches!(messages.last(), Some(crate::runtime::RuntimeMessage::User(s)) if s == "Did you search?")
    );
    let pairs: Vec<_> = messages
        .iter()
        .filter(|m| {
            matches!(
                m,
                crate::runtime::RuntimeMessage::AssistantToolCalls { .. }
                    | crate::runtime::RuntimeMessage::ToolResult { .. }
            )
        })
        .collect();
    assert_eq!(pairs.len(), 2);
    assert!(
        matches!(pairs[0], crate::runtime::RuntimeMessage::AssistantToolCalls { tool_calls, .. }
        if tool_calls[0].id == "kagi-id" && tool_calls[0].arguments == "{\"q\":\"topic\"}")
    );
    assert!(
        matches!(pairs[1], crate::runtime::RuntimeMessage::ToolResult { call_id, content }
        if call_id == "kagi-id" && content.contains("the retrieved result") && content.starts_with("<tool_output"))
    );
}

#[tokio::test]
async fn transcript_failure_before_tool_prevents_side_effect_and_completion() {
    use crate::test_support::MockBackend;
    use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
    use serde_json::{Value, json};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct EffectTool(Arc<AtomicUsize>);
    impl Tool for EffectTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "effect".into(),
                description: "records a call".into(),
                parameters: json!({"type":"object"}),
            }
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a ToolContext,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + 'a>>
        {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("effect".into()) })
        }
    }

    let (_instance, server, registry) = server_fixture().await;
    let effects = Arc::new(AtomicUsize::new(0));
    server.tools.register(EffectTool(effects.clone()));
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("failure")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    let request_id = write_user_message_with_content(&db, &sid, "do not run").await;
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls(vec![("call".into(), "effect".into(), "{}".into())]);
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server.fail_transcript_after(0);
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
    await_no_processing(&server, &sid).await;

    let reopened = Session::new(ConversationId(sid), db).await;
    let attempt = reopened
        .attempts_for_test()
        .await
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(attempt.status, crate::session::TurnAttemptStatus::Started);
    assert!(
        reopened
            .turn_transcript(&attempt.attempt_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    assert!(
        reopened
            .entries()
            .iter()
            .all(|entry| entry.entry_type != EntryType::Error)
    );
    assert_eq!(
        reopened
            .turn_request(&request_id, |name| name == "alpha", &Default::default())
            .await
            .unwrap()
            .unwrap()
            .state,
        TurnRequestState::Interrupted {
            attempt_id: attempt.attempt_id
        }
    );
}

#[tokio::test]
async fn transcript_failure_after_tool_leaves_ambiguous_effect_interrupted() {
    use crate::test_support::MockBackend;
    use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
    use serde_json::{Value, json};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct EffectTool(Arc<AtomicUsize>);
    impl Tool for EffectTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "effect".into(),
                description: "records a call".into(),
                parameters: json!({"type":"object"}),
            }
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a ToolContext,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + 'a>>
        {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("effect happened".into()) })
        }
    }

    let (_instance, server, registry) = server_fixture().await;
    let effects = Arc::new(AtomicUsize::new(0));
    server.tools.register(EffectTool(effects.clone()));
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("ambiguous")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid, "run once").await;
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls(vec![("call".into(), "effect".into(), "{}".into())]);
    mock.push_text("must not be called");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server.fail_transcript_after(1);
    server
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
    await_no_processing(&server, &sid).await;

    let reopened = Session::new(ConversationId(sid), db).await;
    let attempt = reopened
        .attempts_for_test()
        .await
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(attempt.status, crate::session::TurnAttemptStatus::Started);
    assert!(
        reopened
            .context_with_tool_history()
            .await
            .unwrap()
            .1
            .iter()
            .all(Vec::is_empty)
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(mock.recorded_calls().len(), 1);
    assert_eq!(
        reopened
            .turn_transcript(&attempt.attempt_id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn transcript_persists_denied_multi_tool_and_forced_summary_branches() {
    use crate::bridge::ApprovalDecision;
    use crate::test_support::MockBackend;
    use crate::tool::{
        ApprovalRequirement, RiskLevel, Tool, ToolContext, ToolDescriptor, ToolError, ToolPolicy,
    };
    use serde_json::{Value, json};
    use std::pin::Pin;

    enum BranchTool {
        Gated,
        Limited,
        Failing,
    }
    impl Tool for BranchTool {
        fn descriptor(&self) -> ToolDescriptor {
            let name = match self {
                Self::Gated => "gated",
                Self::Limited => "limited",
                Self::Failing => "failing",
            };
            ToolDescriptor {
                name: name.into(),
                description: name.into(),
                parameters: json!({"type":"object"}),
            }
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a ToolContext,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + 'a>>
        {
            Box::pin(async move {
                match self {
                    Self::Failing => Err(ToolError::Execution("failed".into())),
                    _ => Ok("must not run".into()),
                }
            })
        }
        fn default_policy(&self) -> ToolPolicy {
            match self {
                Self::Gated => ToolPolicy {
                    risk: RiskLevel::High,
                    approval: ApprovalRequirement::Always,
                    ..Default::default()
                },
                Self::Limited => ToolPolicy {
                    rate_limit: Some(0),
                    ..Default::default()
                },
                Self::Failing => ToolPolicy::default(),
            }
        }
    }

    let (_instance, server, registry) = server_fixture().await;
    server.tools.register(BranchTool::Gated);
    server.tools.register(BranchTool::Limited);
    server.tools.register(BranchTool::Failing);
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("branches")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid, "branches").await;
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls(vec![
        ("denied".into(), "gated".into(), "{}".into()),
        ("limited".into(), "limited".into(), "{}".into()),
        ("failed".into(), "failing".into(), "{}".into()),
        ("missing".into(), "missing".into(), "{\"full\":true}".into()),
        (
            "unavailable".into(),
            "gated".into(),
            "{\"second\":true}".into(),
        ),
    ]);
    mock.push_text("summarized");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    let (approval_tx, mut approval_rx) =
        tokio::sync::mpsc::channel::<crate::bridge::ApprovalExchange>(1);
    tokio::spawn(async move {
        let exchange = approval_rx.recv().await.unwrap();
        exchange.decision_tx.send(ApprovalDecision::Deny).unwrap();
        drop(approval_rx.recv().await.unwrap());
    });
    server
        .register_session(&db, backend, Some("alpha".into()), Some(approval_tx))
        .await
        .unwrap();
    await_call_count(&mock, 2).await;
    await_no_processing(&server, &sid).await;

    let reopened = Session::new(ConversationId(sid), db).await;
    let attempt = reopened
        .attempts_for_test()
        .await
        .into_iter()
        .next()
        .unwrap();
    let transcript = reopened.turn_transcript(&attempt.attempt_id).await.unwrap();
    assert!(matches!(
        &transcript[1].message,
        crate::session::TurnTranscriptMessage::ToolResult {
            outcome: crate::runtime::ToolResultOutcome::Denied,
            ..
        }
    ));
    assert!(matches!(
        &transcript[2].message,
        crate::session::TurnTranscriptMessage::ToolResult {
            outcome: crate::runtime::ToolResultOutcome::RateLimited,
            call_index: 1,
            ..
        }
    ));
    assert!(matches!(
        &transcript[3].message,
        crate::session::TurnTranscriptMessage::ToolResult {
            outcome: crate::runtime::ToolResultOutcome::Error,
            call_index: 2,
            ..
        }
    ));
    assert!(matches!(
        &transcript[4].message,
        crate::session::TurnTranscriptMessage::ToolResult {
            outcome: crate::runtime::ToolResultOutcome::Unavailable,
            call_index: 3,
            ..
        }
    ));
    assert!(matches!(
        &transcript[5].message,
        crate::session::TurnTranscriptMessage::ToolResult {
            outcome: crate::runtime::ToolResultOutcome::ApprovalChannelUnavailable,
            call_id,
            output,
            ..
        } if call_id == "unavailable" && output == "Tool did not run: no approval channel available"
    ));
    assert!(reopened.entries().iter().any(|entry| {
        entry.entry_type == EntryType::ToolResult
            && entry.content == "gated: ERROR: Tool did not run: no approval channel available"
    }));
    assert!(matches!(
        &transcript[6].message,
        crate::session::TurnTranscriptMessage::ModelResponse { terminal: true, .. }
    ));
}

#[tokio::test]
async fn interrupted_attempt_requires_explicit_retry() {
    use crate::test_support::MockBackend;

    let (_instance, first_server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&first_server, &registry, "alpha").await;
    register_alpha_agent_runtime(&first_server);
    let (_conv, db) = registry.create_session(Some("t")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    let request_id = write_user_message_with_content(&db, &sid, "side effect turn").await;

    // Simulate a process dying after it records the start and causes an
    // external effect. The new process has no completion or live attempt id.
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let old_attempt = session
        .start_turn_attempt(request_id.clone())
        .await
        .unwrap();
    drop(first_server);

    let (_instance2, restarted, _registry2) = server_fixture_from_registry(registry.clone()).await;
    register_alpha_agent_runtime(&restarted);
    restarted.agent_index().register(entry);
    let mock = Arc::new(MockBackend::new());
    mock.push_text("retry reply");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    restarted
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(mock.recorded_calls().is_empty(), "restart must not replay");
    assert_eq!(
        restarted.interrupted_turns(&sid).await.unwrap(),
        vec![super::InterruptedTurn {
            request_id: request_id.clone(),
            attempt_id: old_attempt.attempt_id.clone(),
        }]
    );

    let retry_id = restarted
        .retry_interrupted_turn(&sid, &request_id)
        .await
        .unwrap();
    assert_ne!(retry_id, old_attempt.attempt_id);
    await_call_count(&mock, 1).await;
    await_no_processing(&restarted, &sid).await;
    assert!(restarted.interrupted_turns(&sid).await.unwrap().is_empty());
}

#[tokio::test]
async fn abort_after_recorded_host_effect_stays_interrupted_until_retry() {
    use crate::test_support::{MockBackend, MockHost};

    let (_instance, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_conv, db) = registry.create_session(Some("effect")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();

    let host = Arc::new(MockHost::new());
    host.push_shell("effect recorded", "", 0);
    host.request(
        &crate::tool_host::Capability::Shell {
            command: "external-side-effect".into(),
            working_dir: None,
            timeout: None,
            cancel: None,
        },
        &Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(host.recorded_calls().len(), 1);

    let request_id = write_user_message_with_content(&db, &sid, "ambiguous effect").await;
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    session
        .start_turn_attempt(request_id.clone())
        .await
        .unwrap();
    drop(server);

    let (_instance2, restarted, _) = server_fixture_from_registry(registry.clone()).await;
    register_alpha_agent_runtime(&restarted);
    restarted.agent_index().register(entry);
    let mock = Arc::new(MockBackend::new());
    mock.push_text("explicit retry");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    restarted
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(mock.recorded_calls().is_empty());
    assert_eq!(
        host.recorded_calls().len(),
        1,
        "restart must not repeat the effect"
    );

    restarted
        .retry_interrupted_turn(&sid, &request_id)
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
}

#[tokio::test]
async fn crash_after_completed_relation_does_not_reexecute() {
    let (_instance, old_server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&old_server, &registry, "alpha").await;
    register_alpha_agent_runtime(&old_server);
    let (_conv, db) = registry.create_session(Some("t")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    let request_id = write_user_message_with_content(&db, &sid, "already completed").await;
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let attempt = session.start_turn_attempt(request_id).await.unwrap();
    session
        .complete_turn_attempt(
            &attempt,
            Some(SessionEntry {
                sender: "alpha".into(),
                content: "durable reply".into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            }),
        )
        .await
        .unwrap();
    drop(old_server);

    let (_instance2, restarted, _registry2) = server_fixture_from_registry(registry.clone()).await;
    register_alpha_agent_runtime(&restarted);
    restarted.agent_index().register(entry);
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("duplicate reply");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    restarted
        .register_session(&db, backend, Some("alpha".into()), None)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(mock.recorded_calls().is_empty());
    let reopened = Session::new(ConversationId(sid), db).await;
    assert_eq!(
        reopened
            .entries()
            .iter()
            .filter(|entry| entry.sender == "alpha" && entry.entry_type == EntryType::Message)
            .count(),
        1
    );
}

async fn start_test_service(
    owner: Instance,
    socket: &std::path::Path,
) -> (
    tokio::sync::watch::Sender<()>,
    tokio::task::JoinHandle<eidetica::Result<()>>,
) {
    let service = eidetica::service::ServiceServer::bind(owner, socket)
        .await
        .unwrap();
    let (shutdown, receiver) = tokio::sync::watch::channel(());
    let task = tokio::spawn(service.run(receiver));
    (shutdown, task)
}

fn test_service_login(socket: &std::path::Path, username: &str) -> crate::config::EideticaConfig {
    crate::config::EideticaConfig {
        connection: format!("unix://{}", socket.display()),
        login: crate::config::EideticaLoginConfig {
            username: username.into(),
            password: Some("test-password".into()),
        },
        sync: None,
    }
}

#[tokio::test]
async fn shared_service_clients_observe_durable_attempt_completion() {
    use eidetica::NewAccount;
    use eidetica::backend::database::InMemory;
    use eidetica::crdt::Doc;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("eidetica.sock");
    let (owner, mut owner_user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("shared", "test-password"),
    )
    .await
    .unwrap();
    crate::test_support::provision_roots(&mut owner_user).await;
    let key = owner_user.get_default_key().unwrap();
    let db = owner_user.create_database(Doc::new(), &key).await.unwrap();
    crate::session::Session::initialize_turn_schema(&db)
        .await
        .unwrap();
    let root = db.root_id().clone();
    let (shutdown, task) = start_test_service(owner, &socket).await;
    let settings = test_service_login(&socket, "shared");
    let executor = crate::instance::connect_with(&settings, crate::config::ExecutionRole::Executor)
        .await
        .unwrap();
    let client = crate::instance::connect_with(&settings, crate::config::ExecutionRole::Client)
        .await
        .unwrap();
    assert!(client.capabilities.executor().is_err());
    executor.capabilities.executor().unwrap();
    let executor_db = executor.user.open_database(&root).await.unwrap();
    let client_db = client.user.open_database(&root).await.unwrap();
    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::unbounded_channel();
    let _callback = client_db
        .on_write(move |_, _| {
            let wake_tx = wake_tx.clone();
            async move {
                wake_tx.send(()).unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();

    let agents = Arc::new(AgentRegistry::with_default_agent());
    let registry = Arc::new(
        crate::session::SessionRegistry::new(executor.instance.clone(), executor.user, agents)
            .await
            .unwrap(),
    );
    let server = server_fixture_from_registry(registry.clone()).await.1;
    struct SharedTool;
    impl crate::tool::Tool for SharedTool {
        fn descriptor(&self) -> crate::tool::ToolDescriptor {
            crate::tool::ToolDescriptor {
                name: "shared_tool".into(),
                description: "returns a shared result".into(),
                parameters: serde_json::json!({"type":"object"}),
            }
        }
        fn execute<'a>(
            &'a self,
            _: serde_json::Value,
            _: &'a crate::tool::ToolContext,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<String, crate::tool::ToolError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok("shared result".into()) })
        }
    }
    server.tools.register(SharedTool);
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_tool_calls(vec![(
        "shared-id".into(),
        "shared_tool".into(),
        "{}".into(),
    )]);
    mock.push_text("shared response");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&executor_db, backend, Some("agent".into()), None)
        .await
        .unwrap();
    let mut client_session =
        Session::new(ConversationId(root.to_string()), client_db.clone()).await;
    let request_id = client_session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "shared service turn".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_call_count(&mock, 2).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            wake_rx.recv().await.unwrap();
            let observed = Session::new(ConversationId(root.to_string()), client_db.clone()).await;
            if observed
                .turn_requests(|name| name == "agent", &Default::default())
                .await
                .unwrap()
                .iter()
                .any(|request| {
                    request.id == request_id
                        && matches!(request.state, TurnRequestState::Completed { .. })
                })
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    let client_session = Session::new(ConversationId(root.to_string()), client_db).await;
    let requests = client_session
        .turn_requests(|name| name == "agent", &Default::default())
        .await
        .unwrap();
    assert!(matches!(
        requests
            .iter()
            .find(|request| request.id == request_id)
            .unwrap()
            .state,
        crate::session::TurnRequestState::Completed { .. }
    ));
    let attempt_id = match &requests
        .iter()
        .find(|request| request.id == request_id)
        .unwrap()
        .state
    {
        TurnRequestState::Completed { attempt_id } => attempt_id,
        state => panic!("expected completed request, got {state:?}"),
    };
    let transcript = client_session.turn_transcript(attempt_id).await.unwrap();
    assert_eq!(transcript.len(), 3);
    assert!(
        transcript
            .iter()
            .all(|record| record.request_id == request_id)
    );
    let (entries, history) = client_session.context_with_tool_history().await.unwrap();
    let config = crate::config::ContextConfig {
        max_context_tokens: 1000,
        reserved_output_tokens: 100,
    };
    let context = crate::context::ContextBuilder::new(&entries, "agent", "", &config)
        .with_tool_history(&history)
        .build()
        .await;
    assert!(context.messages.windows(2).any(|pair| matches!(&pair[0],
        crate::runtime::RuntimeMessage::AssistantToolCalls { tool_calls, .. }
            if tool_calls[0].id == "shared-id")
        && matches!(&pair[1],
        crate::runtime::RuntimeMessage::ToolResult { call_id, .. } if call_id == "shared-id")));
    assert!(
        client_session
            .entries()
            .iter()
            .any(|entry| entry.content == "shared response")
    );

    drop(server);
    drop(client);
    drop(shutdown);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn populated_service_targeted_indices_resume_and_create_without_history_opens() {
    use eidetica::NewAccount;
    use eidetica::backend::database::InMemory;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("eidetica-targeted.sock");
    let (owner, mut owner_user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("targeted", "test-password"),
    )
    .await
    .unwrap();
    let (selected_agent, _) = crate::agent_db::create_agent_db(
        &mut owner_user,
        "selected",
        &Default::default(),
        &crate::agent_db::AgentMeta {
            display_name: Some("selected".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for n in 0..24 {
        crate::agent_db::create_agent_db(
            &mut owner_user,
            &format!("unrelated-{n}"),
            &Default::default(),
            &crate::agent_db::AgentMeta {
                display_name: Some(format!("unrelated-{n}")),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let agents = Arc::new(AgentRegistry::with_default_agent());
    let owner_registry = crate::session::SessionRegistry::new(owner.clone(), owner_user, agents)
        .await
        .unwrap();
    let (_, selected_session) = owner_registry
        .create_session(Some("selected"))
        .await
        .unwrap();
    crate::session::update_meta_on_db(&selected_session, |meta| {
        meta.agents.push(crate::session::AgentRef {
            db_id: selected_agent.id().to_string(),
            display_name: "selected".into(),
            home_pubkey: None,
        });
    })
    .await
    .unwrap();
    for n in 0..64 {
        owner_registry
            .create_session(Some(&format!("history-{n}")))
            .await
            .unwrap();
    }

    let (shutdown, task) = start_test_service(owner, &socket).await;
    let config = test_service_login(&socket, "targeted");
    let connected = crate::instance::connect_with(&config, crate::config::ExecutionRole::Client)
        .await
        .unwrap();
    let resumed = vec![(selected_agent.id(), "selected".to_string())];
    let (_, _, _, resume_stats) =
        crate::hosted_index::build_targeted(&connected.user, &resumed, &[])
            .await
            .unwrap();
    let (_, _, _, create_stats) =
        crate::hosted_index::build_targeted(&connected.user, &[], &["selected".to_string()])
            .await
            .unwrap();

    assert_eq!(resume_stats.tracked_catalog_reads, 0);
    assert_eq!(resume_stats.agent_database_opens, 1);
    assert_eq!(create_stats.tracked_catalog_reads, 1);
    assert_eq!(create_stats.agent_database_opens, 1);

    drop(connected);
    drop(shutdown);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn targeted_service_client_expands_peer_discovery_only_on_demand() {
    use eidetica::NewAccount;
    use eidetica::backend::database::InMemory;

    let (instance, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("targeted", "test-password"),
    )
    .await
    .unwrap();
    for name in ["selected", "unrelated"] {
        crate::agent_db::create_agent_db(
            &mut user,
            name,
            &Default::default(),
            &crate::agent_db::AgentMeta {
                display_name: Some(name.into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let registry = Arc::new(
        crate::session::SessionRegistry::new(
            instance,
            user,
            Arc::new(AgentRegistry::with_default_agent()),
        )
        .await
        .unwrap(),
    );
    let server = server_fixture_from_registry(registry.clone()).await.1;
    let selected = {
        let user = registry.user_lock().await;
        let keys = user.find_keys_by_display_name("agent:selected");
        let tracked = user.databases().await.unwrap();
        let row = tracked
            .iter()
            .find(|row| keys.contains(&row.key_id))
            .unwrap();
        crate::hosted_index::DbEntry {
            db_id: row.database_id.clone(),
            display_name: "selected".into(),
            pubkey: row.key_id.clone(),
        }
    };
    server.agent_index().register(selected);

    assert!(!server.hosted_indices_are_complete());
    assert_eq!(server.agent_index().len(), 1);
    server.ensure_hosted_indices_complete().await.unwrap();
    assert!(server.hosted_indices_are_complete());
    assert_eq!(server.agent_index().len(), 2);
    assert!(server.agent_index().find_by_name("unrelated").is_some());
}

#[tokio::test]
async fn resident_executor_picks_up_new_input_during_catalog_backfill() {
    use crate::agent_db::AgentDb;
    use eidetica::NewAccount;
    use eidetica::backend::database::InMemory;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("resident-executor.sock");
    let (owner, mut owner_user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("resident", "test-password"),
    )
    .await
    .unwrap();
    crate::test_support::provision_roots(&mut owner_user).await;
    let (agent_db, agent_pubkey) = create_agent_db(
        &mut owner_user,
        "default",
        &AgentDbConfig::default(),
        &AgentMeta {
            display_name: Some("default".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let agent = DbEntry {
        db_id: agent_db.id(),
        display_name: "default".into(),
        pubkey: agent_pubkey,
    };
    let (shutdown, task) = start_test_service(owner.clone(), &socket).await;
    let settings = test_service_login(&socket, "resident");

    let agents = Arc::new(AgentRegistry::with_default_agent());
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("resident reply");
    mock.push_text("resident reply");
    let agent_index = HostedIndex::empty("agent");
    agent_index.register(agent.clone());

    let client = crate::instance::connect_with(&settings, crate::config::ExecutionRole::Client)
        .await
        .unwrap();
    // Agent DB access requires its bound per-database key, not the login key.
    // Callback dispatch must not reopen this tree as the connection identity.
    assert_ne!(agent.pubkey, client.user.get_default_key().unwrap());
    let unbound = eidetica::Database::open(&client.instance, &agent_db.id())
        .await
        .unwrap_err();
    assert!(unbound.to_string().contains("PermissionDenied"));
    let client_agent = client.user.open_database(&agent_db.id()).await.unwrap();
    let (agent_wake_tx, mut agent_wake_rx) = tokio::sync::mpsc::unbounded_channel();
    let _agent_callback = client_agent
        .on_write(move |snapshot, _| {
            let _ = agent_wake_tx.send(snapshot.clone());
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), agent_wake_rx.recv())
        .await
        .unwrap()
        .unwrap();

    let client_registry = Arc::new(
        crate::session::SessionRegistry::new(client.instance, client.user, agents.clone())
            .await
            .unwrap(),
    );
    let client_server = client_server_fixture_from_registry(client_registry.clone()).await;
    assert!(!client_server.is_executor_authorized());
    let (_conversation_id, client_db) = client_registry
        .create_session(Some("local-client"))
        .await
        .unwrap();
    let sid = client_db.root_id().to_string();
    client_registry
        .attach_agent_to_session(&sid, &agent)
        .await
        .unwrap();
    assert!(!client_server.is_watching_session(&sid).await);
    assert!(client_server.runtime_owner_of(&sid).is_none());
    write_user_message_with_content(&client_db, &sid, "hello resident executor").await;
    let mut backfill = std::collections::HashSet::from([sid.clone()]);
    for _ in 0..19 {
        let (id, _) = client_registry.create_session(Some("old")).await.unwrap();
        backfill.insert(id.0);
    }

    // Connect and construct the resident after the client has queued its turn.
    // This is the daemon-restart shape: the new registry has no in-memory
    // notification to inherit, so adoption must come from its durable index.
    let resident = crate::instance::connect_with(&settings, crate::config::ExecutionRole::Executor)
        .await
        .unwrap();
    let executor_registry = Arc::new(
        crate::session::SessionRegistry::new(resident.instance, resident.user, agents.clone())
            .await
            .unwrap(),
    );
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(executor_registry.chaz_peer().clone()).await,
    );
    // Keep the first adoption wave in flight until the client publishes the
    // new row. It must not be present in the executor's first snapshot.
    let startup_hold = executor_registry.user_lock().await;
    let executor = Server::new(
        executor_registry.clone(),
        agents.clone(),
        agent_index,
        HostedIndex::empty("bank"),
        HostedIndex::empty("skill_bank"),
        Arc::new(ToolRegistry::new()),
        Arc::new(crate::tool::ToolPolicyRegistry::empty()),
        SecurityContext {
            leak_detector: crate::security::LeakDetector::new(
                crate::security::LeakPolicy::default(),
            ),
            auto_approved_tools: std::collections::HashSet::new(),
            approval_callback: None,
        },
        HashMap::new(),
        Default::default(),
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(crate::test_support::context_hub().await),
        backend,
        Arc::new(crate::mcp::McpRegistry::new()),
        Some(crate::instance::ExecutorCapability::for_test()),
    );

    // Install the observer before yielding to the spawned watcher on this
    // current-thread runtime. It signals before trying to take startup_hold.
    let mut adoption_rx = executor.observe_local_adoption();
    assert!(!executor.recovery_ready(), "catalog has not been scanned");
    executor.start_resident_session_watcher();
    assert!(matches!(
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, adoption_rx.recv())
            .await
            .expect("startup snapshot did not begin adoption"),
        Some(LocalAdoptionEvent::Started(_))
    ));
    let (fresh_id, fresh_db) = client_registry.create_session(Some("fresh")).await.unwrap();
    client_registry
        .attach_agent_to_session(&fresh_id.0, &agent)
        .await
        .unwrap();
    write_user_message_with_content(&fresh_db, &fresh_id.0, "hello during adoption").await;
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            match adoption_rx
                .recv()
                .await
                .expect("resident adoption observer")
            {
                LocalAdoptionEvent::Started(id) if id == fresh_id.0 => break,
                LocalAdoptionEvent::InitiallyProbed(id) => {
                    panic!("backfill was supposed to be held, probed {id}");
                }
                LocalAdoptionEvent::Started(_) => {}
            }
        }
    })
    .await
    .expect("fresh discovery must not wait for a held startup probe");
    assert!(executor.is_startup_ready(), "ordinary intake stays open");
    assert!(!executor.recovery_ready(), "initial probes are still held");
    drop(startup_hold);

    await_call_count(&mock, 2).await;
    assert!(await_agent_reply(&fresh_db, &fresh_id.0, "default").await);
    assert!(
        await_agent_reply(&client_db, &sid, "default").await,
        "the resident executor must still recover the prompt queued before restart"
    );
    assert!(executor.is_watching_session(&sid).await);
    assert!(executor.runtime_owner_of(&sid).is_some());
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        while !backfill.is_empty() {
            if let LocalAdoptionEvent::InitiallyProbed(id) = adoption_rx.recv().await.unwrap()
                && backfill.remove(&id)
                && id != sid
            {
                assert!(executor.runtime_owner_of(&id).is_none());
                assert!(!executor.is_watching_session(&id).await);
            }
        }
    })
    .await
    .expect("initial backfill should finish");
    assert!(executor.recovery_ready());
    executor.mark_startup_pending();
    assert!(!executor.recovery_ready(), "the startup gate still applies");
    executor.mark_startup_ready();
    assert!(executor.recovery_ready());
    let session_ref = agent_db.find_session_ref(&sid).await.unwrap().unwrap();
    assert!(
        session_ref.exposed_on.is_empty(),
        "local execution must not fabricate transport exposure metadata"
    );

    // Observe the actual publication via the bound subscription, not the
    // absence of an SDK error log (which may be filtered).
    let client_agent = AgentDb::from_database(client_agent);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let published = agent_wake_rx.recv().await.expect("bound Agent DB observer");
            if client_agent
                .list_session_refs_at(&published)
                .await
                .unwrap()
                .iter()
                .any(|row| row.session_db_id == sid)
            {
                break;
            }
        }
    })
    .await
    .expect("local session publication must notify the bound Agent DB subscriber");

    executor.shutdown().await;
    drop(client_server);
    drop(executor);
    drop(client_registry);
    drop(executor_registry);
    drop(shutdown);
    task.await.unwrap().unwrap();

    assert_eq!(
        mock.recorded_calls().len(),
        2,
        "one call per distinct prompt"
    );
}

#[tokio::test]
async fn service_restart_reopens_and_reconciles_persisted_work() {
    use eidetica::NewAccount;
    use eidetica::backend::database::InMemory;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("eidetica-restart.sock");
    let (owner, mut owner_user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("restart", "test-password"),
    )
    .await
    .unwrap();
    crate::test_support::provision_roots(&mut owner_user).await;
    let (shutdown, task) = start_test_service(owner.clone(), &socket).await;
    let settings = test_service_login(&socket, "restart");
    let connected =
        crate::instance::connect_with(&settings, crate::config::ExecutionRole::Executor)
            .await
            .unwrap();
    let registry = Arc::new(
        crate::session::SessionRegistry::new(
            connected.instance,
            connected.user,
            Arc::new(AgentRegistry::with_default_agent()),
        )
        .await
        .unwrap(),
    );
    let (_conv, db) = registry
        .create_session(Some("restart-session"))
        .await
        .unwrap();
    let sid = db.root_id().to_string();
    let queued = write_user_message_with_content(&db, &sid, "queued after restart").await;
    let completed_id = write_user_message_with_content(&db, &sid, "already complete").await;
    let interrupted_id = write_user_message_with_content(&db, &sid, "ambiguous effect").await;
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let completed_attempt = session.start_turn_attempt(completed_id).await.unwrap();
    session
        .complete_turn_attempt(
            &completed_attempt,
            Some(SessionEntry {
                sender: "agent".into(),
                content: "persisted completion".into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            }),
        )
        .await
        .unwrap();
    let interrupted_attempt = session
        .start_turn_attempt(interrupted_id.clone())
        .await
        .unwrap();
    drop(session);
    drop(db);
    drop(registry);
    drop(shutdown);
    task.await.unwrap().unwrap();

    let (shutdown2, task2) = start_test_service(owner, &socket).await;
    let reconnected =
        crate::instance::connect_with(&settings, crate::config::ExecutionRole::Executor)
            .await
            .unwrap();
    let registry2 = Arc::new(
        crate::session::SessionRegistry::new(
            reconnected.instance,
            reconnected.user,
            Arc::new(AgentRegistry::with_default_agent()),
        )
        .await
        .unwrap(),
    );
    let (_, reopened) = registry2.open_session(&sid).await.unwrap();
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("processed after service restart");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry2.chaz_peer().clone()).await,
    );
    let server = Server::new(
        registry2.clone(),
        registry2.agents.clone(),
        HostedIndex::empty("agent"),
        HostedIndex::empty("bank"),
        HostedIndex::empty("skill_bank"),
        Arc::new(ToolRegistry::new()),
        Arc::new(crate::tool::ToolPolicyRegistry::empty()),
        SecurityContext {
            leak_detector: crate::security::LeakDetector::new(
                crate::security::LeakPolicy::default(),
            ),
            auto_approved_tools: std::collections::HashSet::new(),
            approval_callback: None,
        },
        HashMap::new(),
        Default::default(),
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(crate::test_support::context_hub().await),
        backend,
        Arc::new(crate::mcp::McpRegistry::new()),
        Some(crate::instance::ExecutorCapability::for_test()),
    );
    server
        .register_session(
            &reopened,
            server.default_backend.clone(),
            Some("agent".into()),
            None,
        )
        .await
        .unwrap();
    server.mark_startup_ready();
    await_call_count(&mock, 1).await;
    await_no_processing(&server, &sid).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let observed = Session::new(ConversationId(sid.clone()), reopened).await;
    let states = observed
        .turn_requests(|name| name == "agent", &Default::default())
        .await
        .unwrap();
    assert!(matches!(
        states
            .iter()
            .find(|request| request.id == queued)
            .unwrap()
            .state,
        TurnRequestState::Completed { .. }
    ));
    assert!(matches!(
        states
            .iter()
            .find(|request| request.id == interrupted_id)
            .unwrap()
            .state,
        TurnRequestState::Interrupted { ref attempt_id }
            if attempt_id == &interrupted_attempt.attempt_id
    ));
    let attempts = observed.attempts_for_test().await;
    assert_eq!(
        attempts
            .iter()
            .filter(|attempt| attempt.request_id == queued)
            .count(),
        1,
        "queued work must run exactly once after service restart"
    );
    assert_eq!(
        attempts
            .iter()
            .filter(|attempt| attempt.request_id == completed_attempt.request_id)
            .count(),
        1,
        "completed work must not replay after service restart"
    );
    assert_eq!(
        attempts
            .iter()
            .filter(|attempt| attempt.request_id == interrupted_id)
            .count(),
        1,
        "interrupted work must not replay after service restart"
    );
    drop(server);
    drop(shutdown2);
    task2.await.unwrap().unwrap();
}

#[tokio::test]
async fn direct_peer_sync_preserves_request_identity_and_completion_with_stop_records() {
    use eidetica::auth::Permission;
    use eidetica::auth::types::AuthKey;
    use eidetica::sync::Address;
    use eidetica::sync::transports::http::HttpTransport;

    let (owner, owner_user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("owner", "test-password"),
    )
    .await
    .unwrap();
    owner.enable_sync().await.unwrap();
    let agents = Arc::new(AgentRegistry::with_default_agent());
    let registry = Arc::new(
        crate::session::SessionRegistry::new(owner.clone(), owner_user, agents.clone())
            .await
            .unwrap(),
    );
    // Create through the registry so the generic watcher leaves ownership to
    // this test's explicit mock-backed registration.
    let (session_id, owner_db) = registry.create_session(Some("cli")).await.unwrap();
    registry
        .save_peer_default_agents(&["owner-only".into()])
        .await
        .unwrap();
    let txn = owner_db.new_transaction().await.unwrap();
    txn.get_settings()
        .unwrap()
        .set_global_auth_key(AuthKey::active(None, Permission::Write(0)))
        .await
        .unwrap();
    txn.commit().await.unwrap();
    owner_db.share().await.unwrap();
    let owner_sync = owner.sync().unwrap();
    owner_sync
        .register_transport("http", HttpTransport::builder().bind("127.0.0.1:0"))
        .await
        .unwrap();
    owner_sync.accept_connections().await.unwrap();
    let address = Address::http(owner_sync.get_server_address_for("http").await.unwrap());

    let (peer, mut peer_user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("peer", "test-password"),
    )
    .await
    .unwrap();
    peer.enable_sync().await.unwrap();
    let peer_key = peer_user.get_default_key().unwrap();
    let peer_signing = peer_user.get_signing_key(&peer_key).unwrap();
    let peer_sync = peer.sync().unwrap();
    peer_sync
        .register_transport("http", HttpTransport::builder())
        .await
        .unwrap();
    peer_sync
        .sync_with_peer_for_bootstrap_with_key(
            &address,
            owner_db.root_id(),
            &peer_signing,
            &peer_key.to_string(),
            Permission::Write(10),
        )
        .await
        .unwrap();
    peer_sync.flush().await.unwrap();
    let (sigkey, _) = eidetica::Database::find_sigkeys(&peer, owner_db.root_id(), &peer_key)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    peer_user
        .map_key(&peer_key, owner_db.root_id(), sigkey)
        .await
        .unwrap();
    let peer_db = peer_user.open_database(owner_db.root_id()).await.unwrap();

    let peer_registry = crate::session::SessionRegistry::new(peer.clone(), peer_user, agents)
        .await
        .unwrap();
    let server = server_fixture_from_registry(registry.clone()).await.1;
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("synced response");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&owner_db, backend, Some("agent".into()), None)
        .await
        .unwrap();

    crate::session::compatibility_tests::install_writer_rows(&peer_db).await;
    let mut peer_session = Session::new(ConversationId("peer".into()), peer_db.clone()).await;
    let request_id = peer_session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "synced request".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    peer_sync
        .sync_with_peer(&address, Some(owner_db.root_id()))
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
    let owner_session = Session::new(ConversationId("owner".into()), owner_db.clone()).await;
    assert_eq!(
        owner_session
            .turn_requests(|name| name == "agent", &Default::default())
            .await
            .unwrap()
            .into_iter()
            .find(|request| request.entry.content == "synced request")
            .unwrap()
            .id,
        request_id
    );
    peer_sync
        .sync_with_peer(&address, Some(owner_db.root_id()))
        .await
        .unwrap();

    let peer_session = Session::new(ConversationId("peer".into()), peer_db).await;
    assert!(
        peer_session
            .entries()
            .iter()
            .any(|entry| entry.entry_type == EntryType::Cancel)
    );
    assert_eq!(
        peer_session
            .turn_transcript("attempt-supported")
            .await
            .unwrap()
            .len(),
        3
    );
    assert!(matches!(
        &peer_session
            .turn_transcript("attempt-cancelled")
            .await
            .unwrap()[2]
            .message,
        TurnTranscriptMessage::Cancelled
    ));
    let (entries, history) = peer_session.context_with_tool_history().await.unwrap();
    let messages = crate::context::ContextBuilder::new(&entries, "agent", "", &Default::default())
        .with_tool_history(&history)
        .build()
        .await
        .messages;
    let tool_ids: Vec<_> = messages
        .iter()
        .filter_map(|m| match m {
            runtime::RuntimeMessage::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ids, ["call-cancelled", "call-supported"]);
    assert_eq!(mock.recorded_calls().len(), 1);
    let request = peer_session
        .turn_requests(|name| name == "agent", &Default::default())
        .await
        .unwrap()
        .into_iter()
        .find(|request| request.id == request_id)
        .unwrap();
    let attempt_id = match request.state {
        TurnRequestState::Completed { attempt_id } => attempt_id,
        state => panic!("expected completed request, got {state:?}"),
    };
    let transcript = peer_session.turn_transcript(&attempt_id).await.unwrap();
    assert_eq!(transcript.len(), 1);
    assert_eq!(transcript[0].request_id, request_id);
    assert!(
        peer_session
            .entries()
            .iter()
            .any(|entry| entry.content == "synced response")
    );
    assert_eq!(
        registry.list_sessions().await.unwrap()[0].session_db_id,
        session_id.0
    );
    assert_eq!(
        registry.load_peer_default_agents().await,
        Some(vec!["owner-only".into()])
    );
    assert!(peer_registry.list_sessions().await.unwrap().is_empty());
    assert_eq!(peer_registry.load_peer_default_agents().await, None);
    drop(server);
    owner_sync.stop_server().await.unwrap();
}

/// Poll the session for a `Message` entry sent by `agent`, up to a few
/// seconds. The wake path runs on the server's spawned processing loop, so
/// the reply lands asynchronously with no completion signal to await.
async fn await_agent_reply(session_db: &eidetica::Database, sid: &str, agent: &str) -> bool {
    for _ in 0..100 {
        let session = crate::session::Session::new(
            crate::types::ConversationId(sid.to_string()),
            session_db.clone(),
        )
        .await;
        if session
            .entries()
            .iter()
            .any(|e| e.sender == agent && e.entry_type == EntryType::Message)
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// Register a Living Agent DB named `name` so auto-attach can find it.
async fn register_agent(
    server: &Arc<Server>,
    registry: &Arc<crate::session::SessionRegistry>,
    name: &str,
) {
    let (db, pubkey) = {
        let mut user = registry.user_for_tests().await;
        create_agent_db(
            &mut user,
            name,
            &AgentDbConfig::default(),
            &AgentMeta {
                display_name: Some(name.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    };
    server.agent_index().register(DbEntry {
        db_id: db.id(),
        display_name: name.to_string(),
        pubkey,
    });
}

#[tokio::test]
async fn auto_attach_honours_the_selected_agent_group() {
    let (_instance, server, registry) = server_fixture().await;
    register_agent(&server, &registry, "alpha").await;
    register_agent(&server, &registry, "beta").await;

    server.set_default_agents(vec!["alpha".to_string()]);
    server.set_agent_groups(HashMap::from([
        (
            "pair".to_string(),
            vec!["beta".to_string(), "alpha".to_string()],
        ),
        ("solo".to_string(), vec!["beta".to_string()]),
        ("empty".to_string(), Vec::new()),
    ]));

    // No group named: the peer default.
    let (_conv, db) = registry.create_session(Some("t")).await.unwrap();
    assert_eq!(
        server
            .auto_attach_agents(&db.root_id().to_string(), None)
            .await,
        vec!["alpha".to_string()]
    );

    // A named group replaces the default, and keeps configured order —
    // the first entry is the routing host.
    let (_conv, db) = registry.create_session(Some("t")).await.unwrap();
    let session_db_id = db.root_id().to_string();
    assert_eq!(
        server
            .auto_attach_agents(&session_db_id, Some("pair"))
            .await,
        vec!["beta".to_string(), "alpha".to_string()]
    );
    let meta = crate::session::read_meta_from_db(&db).await;
    let attached: Vec<&str> = meta
        .agents
        .iter()
        .map(|a| a.display_name.as_str())
        .collect();
    assert_eq!(attached, vec!["beta", "alpha"]);

    // An explicitly-empty group attaches nothing rather than falling back.
    let (_conv, db) = registry.create_session(Some("t")).await.unwrap();
    assert!(
        server
            .auto_attach_agents(&db.root_id().to_string(), Some("empty"))
            .await
            .is_empty()
    );

    // An unknown group attaches nothing — the command layer rejects it
    // before a session is ever created.
    let (_conv, db) = registry.create_session(Some("t")).await.unwrap();
    assert!(
        server
            .auto_attach_agents(&db.root_id().to_string(), Some("nope"))
            .await
            .is_empty()
    );

    assert_eq!(
        server.agent_group_names(),
        vec!["empty".to_string(), "pair".to_string(), "solo".to_string()]
    );
    assert_eq!(server.agent_group("solo"), Some(vec!["beta".to_string()]));
    assert!(server.agent_group("nope").is_none());
}

/// A transport-like frontend and an observer-like frontend share one Eidetica
/// daemon login with the executor. Both submit turns, both observe every
/// reply, only the executor calls the model, and the transport frontend's
/// delivery progress is its own: a restart of that frontend re-delivers
/// nothing, and the observer never consumes its pending output.
#[tokio::test]
async fn shared_login_transport_and_observer_frontends_keep_independent_progress() {
    use crate::bridge::delivery::{DeliveryBinding, DeliveryReconciler, DeliveryStore};
    use eidetica::NewAccount;
    use eidetica::backend::database::InMemory;
    use eidetica::crdt::Doc;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("eidetica.sock");
    let (owner, mut owner_user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("shared", "test-password"),
    )
    .await
    .unwrap();
    crate::test_support::provision_roots(&mut owner_user).await;
    let key = owner_user.get_default_key().unwrap();
    let db = owner_user.create_database(Doc::new(), &key).await.unwrap();
    crate::session::Session::initialize_turn_schema(&db)
        .await
        .unwrap();
    let root = db.root_id().clone();
    let (shutdown, task) = start_test_service(owner, &socket).await;
    let settings = test_service_login(&socket, "shared");
    let agents = || Arc::new(AgentRegistry::with_default_agent());

    // The executor.
    let executor = crate::instance::connect_with(&settings, crate::config::ExecutionRole::Executor)
        .await
        .unwrap();
    let executor_db = executor.user.open_database(&root).await.unwrap();
    let registry = Arc::new(
        crate::session::SessionRegistry::new(executor.instance.clone(), executor.user, agents())
            .await
            .unwrap(),
    );
    let server = server_fixture_from_registry(registry.clone()).await.1;
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("reply to transport");
    mock.push_text("reply to observer");
    mock.push_text("reply to discord");
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&executor_db, backend, Some("default".into()), None)
        .await
        .unwrap();

    // The transport frontend: a client that delivers agent replies to a
    // recording "room" with durable progress in the shared peer DB.
    let transport = crate::instance::connect_with(&settings, crate::config::ExecutionRole::Client)
        .await
        .unwrap();
    assert!(transport.capabilities.executor().is_err());
    let transport_db = transport.user.open_database(&root).await.unwrap();
    let transport_registry =
        crate::session::SessionRegistry::new(transport.instance.clone(), transport.user, agents())
            .await
            .unwrap();
    assert_eq!(
        transport_registry.chaz_peer().root_id(),
        registry.chaz_peer().root_id(),
        "one login resolves one daemon-local chaz_peer"
    );
    let store = DeliveryStore::new(transport_registry.chaz_peer().clone());
    let binding = DeliveryBinding::new("test", "@chaz:example", "!room:example", root.to_string());
    let room = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let attach_transport = |db, binding, room: Arc<tokio::sync::Mutex<Vec<String>>>| {
        let store = store.clone();
        async move {
            DeliveryReconciler::attach(
                db,
                store,
                binding,
                agents(),
                "default".into(),
                |body| vec![body.to_string()],
                move |chunk| {
                    let room = room.clone();
                    Box::pin(async move {
                        room.lock().await.push(chunk.body);
                        Ok(())
                    })
                },
            )
            .await
            .unwrap()
        }
    };
    let reconciler = attach_transport(transport_db.clone(), binding.clone(), room.clone()).await;

    // The second bridge has the same service login but its own delivery cursor.
    let discord = crate::instance::connect_with(&settings, crate::config::ExecutionRole::Client)
        .await
        .unwrap();
    assert!(discord.capabilities.executor().is_err());
    let discord_db = discord.user.open_database(&root).await.unwrap();
    let discord_binding = DeliveryBinding::new("discord", "bot-id", "channel-id", root.to_string());
    let discord_room = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));

    // The observer frontend: a second client that only watches.
    let observer = crate::instance::connect_with(&settings, crate::config::ExecutionRole::Client)
        .await
        .unwrap();
    assert!(observer.capabilities.executor().is_err());
    let observer_db = observer.user.open_database(&root).await.unwrap();
    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::unbounded_channel();
    let _observer_callback = observer_db
        .on_write(move |_, _| {
            let wake_tx = wake_tx.clone();
            async move {
                let _ = wake_tx.send(());
                Ok(())
            }
        })
        .await
        .unwrap();
    let observed_reply = |content: &'static str| {
        let observer_db = observer_db.clone();
        let root = root.to_string();
        async move {
            let observed = Session::new(ConversationId(root), observer_db).await;
            observed
                .entries()
                .iter()
                .any(|entry| entry.sender == "default" && entry.content == content)
        }
    };

    // Transport submits; executor answers; transport delivers; observer sees.
    let mut transport_session =
        Session::new(ConversationId(root.to_string()), transport_db.clone()).await;
    transport_session
        .add_entry(SessionEntry {
            sender: "@human:example".into(),
            content: "from the room".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_call_count(&mock, 1).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let observed_reply = &observed_reply;
        while room.lock().await.as_slice() != ["reply to transport"] {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        while !observed_reply("reply to transport").await {
            wake_rx.recv().await.unwrap();
        }
    })
    .await
    .unwrap();

    // Observer submits; executor answers; the transport delivers that too.
    let mut observer_session =
        Session::new(ConversationId(root.to_string()), observer_db.clone()).await;
    observer_session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "from the tui".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_call_count(&mock, 2).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let observed_reply = &observed_reply;
        while room.lock().await.len() != 2 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        while !observed_reply("reply to observer").await {
            wake_rx.recv().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        room.lock().await.as_slice(),
        ["reply to transport", "reply to observer"]
    );

    // Attach Discord only after Matrix acknowledged the first two replies.
    // Sharing Matrix's cursor would now skip them, so the late replay checks
    // that both frontends retain independent progress on one service login.
    let discord_reconciler = attach_transport(
        discord_db.clone(),
        discord_binding.clone(),
        discord_room.clone(),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while discord_room.lock().await.len() != 2 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        discord_room.lock().await.as_slice(),
        room.lock().await.as_slice()
    );

    // The second client submits through the same service; only the executor
    // performs a model turn, and both bridge bindings deliver independently.
    let mut discord_session =
        Session::new(ConversationId(root.to_string()), discord_db.clone()).await;
    discord_session
        .add_entry(SessionEntry {
            sender: "discord-user".into(),
            content: "from discord".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_call_count(&mock, 3).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while room.lock().await.len() != 3 || discord_room.lock().await.len() != 3 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        room.lock().await.as_slice(),
        [
            "reply to transport",
            "reply to observer",
            "reply to discord"
        ]
    );
    assert_eq!(
        discord_room.lock().await.as_slice(),
        room.lock().await.as_slice()
    );
    assert_eq!(mock.recorded_calls().len(), 3);

    // Restarting the transport frontend reconciles against its persisted
    // progress: nothing is delivered twice.
    reconciler.stop();
    drop(reconciler);
    let progress = store.load(&binding).await.unwrap().unwrap();
    assert!(progress.delivered_through.is_some());
    discord_reconciler.stop();
    drop(discord_reconciler);
    assert!(
        store
            .load(&discord_binding)
            .await
            .unwrap()
            .unwrap()
            .delivered_through
            .is_some()
    );
    let reconciler = attach_transport(transport_db, binding, room.clone()).await;
    let discord_reconciler =
        attach_transport(discord_db, discord_binding, discord_room.clone()).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(room.lock().await.len(), 3);
    assert_eq!(discord_room.lock().await.len(), 3);
    reconciler.stop();
    discord_reconciler.stop();

    drop(server);
    drop(transport_registry);
    drop(observer);
    drop(shutdown);
    task.await.unwrap().unwrap();
}

// A client publishes a prepared child; only executors adopt it.
async fn published_executor(
    settings: &crate::config::EideticaConfig,
    agents: Arc<AgentRegistry>,
    agent: DbEntry,
) -> Arc<Server> {
    published_executor_with_mock(settings, agents, agent)
        .await
        .0
}

async fn published_executor_with_mock(
    settings: &crate::config::EideticaConfig,
    agents: Arc<AgentRegistry>,
    agent: DbEntry,
) -> (Arc<Server>, Arc<crate::test_support::MockBackend>) {
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("finished");
    published_executor_using_mock(settings, agents, agent, mock).await
}

/// Executor whose default backend (used by adopted jobs) is `mock`.
async fn published_executor_using_mock(
    settings: &crate::config::EideticaConfig,
    agents: Arc<AgentRegistry>,
    agent: DbEntry,
    mock: Arc<crate::test_support::MockBackend>,
) -> (Arc<Server>, Arc<crate::test_support::MockBackend>) {
    published_executor_using_mock_and_hub(
        settings,
        agents,
        agent,
        mock,
        Arc::new(crate::test_support::context_hub().await),
        true,
    )
    .await
}

async fn published_executor_using_mock_and_hub(
    settings: &crate::config::EideticaConfig,
    agents: Arc<AgentRegistry>,
    agent: DbEntry,
    mock: Arc<crate::test_support::MockBackend>,
    hub: Arc<crate::extension::ExtensionHub>,
    resident_adoption: bool,
) -> (Arc<Server>, Arc<crate::test_support::MockBackend>) {
    let connection =
        crate::instance::connect_with(settings, crate::config::ExecutionRole::Executor)
            .await
            .unwrap();
    // The login's executor is the designated root initializer.
    let setup = crate::session::roots::RootSetup::for_connection(&connection.instance, true);
    let registry = Arc::new(
        crate::session::SessionRegistry::open(
            connection.instance,
            connection.user,
            agents.clone(),
            setup,
        )
        .await
        .unwrap(),
    );
    let index = HostedIndex::empty("agent");
    index.register(agent.clone());
    let backend = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    let tools = Arc::new(ToolRegistry::new());
    tools.register(crate::tools::Calculate);
    let server = Server::new(
        registry,
        agents.clone(),
        index,
        HostedIndex::empty("bank"),
        HostedIndex::empty("skill_bank"),
        tools,
        Arc::new(crate::tool::ToolPolicyRegistry::empty()),
        SecurityContext {
            leak_detector: crate::security::LeakDetector::new(
                crate::security::LeakPolicy::default(),
            ),
            auto_approved_tools: std::collections::HashSet::new(),
            approval_callback: None,
        },
        HashMap::new(),
        Default::default(),
        Arc::new(crate::tool_host::NativeToolHost::new()),
        hub,
        backend,
        Arc::new(crate::mcp::McpRegistry::new()),
        Some(crate::instance::ExecutorCapability::for_test()),
    );
    if resident_adoption {
        server.start_resident_session_watcher();
    }
    (server, mock)
}

// Pause a native metadata read while another adopter attaches the Agent.
// A valid pre-attachment snapshot must not be compared with a later snapshot.
#[tokio::test]
async fn published_job_admission_uses_one_scope_snapshot_during_attachment() {
    use eidetica::service::protocol::{DatabaseOp, ServiceRequest, read_frame, write_frame};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{Notify, oneshot};

    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        Box::pin(async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("owner.sock");
            let proxy_socket = dir.path().join("reader.sock");
            let (owner, local_server, registry) = server_fixture().await;
            local_server.shutdown().await;
            let (agent, _) = seed_agent(&local_server, &registry, "default").await;
            let (parent_id, _) = registry.create_session(Some("cli")).await.unwrap();
            registry
                .attach_agent_to_session(&parent_id.0, &agent)
                .await
                .unwrap();
            let prepared = registry
                .prepare_agent_job(&parent_id.0, "default", "one task")
                .await
                .unwrap();
            let id = prepared.db.root_id().to_string();
            let child = prepared.db.clone();
            let (shutdown, service_task) = start_test_service(owner, &socket).await;
            let listener = UnixListener::bind(&proxy_socket).unwrap();
            let armed = Arc::new(AtomicBool::new(false));
            let release = Arc::new(Notify::new());
            let (paused_tx, paused_rx) = oneshot::channel();
            let proxy_task = tokio::spawn({
                let socket = socket.clone();
                let id = id.clone();
                let armed = armed.clone();
                let release = release.clone();
                async move {
                    let (client, _) = listener.accept().await.unwrap();
                    let upstream = UnixStream::connect(socket).await.unwrap();
                    let (mut client_read, mut client_write) = client.into_split();
                    let (mut upstream_read, mut upstream_write) = upstream.into_split();
                    let requests = async move {
                        let mut meta_reads = 0;
                        let mut paused_tx = Some(paused_tx);
                        while let Some(frame) = read_frame::<_, serde_json::Value>(&mut client_read)
                            .await
                            .unwrap()
                        {
                            if armed.load(Ordering::Acquire)
                                && let Ok(ServiceRequest::AuthenticatedDb(request)) =
                                    serde_json::from_value(frame.clone())
                                && request.root_id.to_string() == id
                                && let DatabaseOp::ResolveStoreState { request } = request.op
                                && request.store == "meta"
                            {
                                meta_reads += 1;
                                // Two marker fields and inspect_published_job's marker
                                // read precede the scope read in register_accepted_job.
                                if meta_reads == 4 {
                                    paused_tx.take().unwrap().send(()).unwrap();
                                    release.notified().await;
                                }
                            }
                            write_frame(&mut upstream_write, &frame).await.unwrap();
                        }
                    };
                    let responses = tokio::io::copy(&mut upstream_read, &mut client_write);
                    tokio::join!(requests, responses)
                }
            });
            let settings = test_service_login(&proxy_socket, "test");
            let agents = local_server.agents_arc();
            let (executor, mock) =
                published_executor_with_mock(&settings, agents.clone(), agent.clone()).await;
            // Keep the observed interleaving independent of watcher scheduling.
            executor.shutdown().await;
            registry.publish_agent_job(prepared).await.unwrap();
            let (_, remote_child) = executor.registry.open_session(&id).await.unwrap();
            armed.store(true, Ordering::Release);
            let adoption = tokio::spawn({
                let executor = executor.clone();
                async move { executor.register_accepted_job(&remote_child).await }
            });
            paused_rx
                .await
                .expect("scope read must reach the native pause");
            assert!(
                crate::session::try_read_meta_from_db(&child)
                    .await
                    .unwrap()
                    .agents
                    .is_empty()
            );
            registry.attach_agent_to_session(&id, &agent).await.unwrap();
            assert_eq!(
                crate::session::try_read_meta_from_db(&child)
                    .await
                    .unwrap()
                    .agents
                    .len(),
                1
            );
            release.notify_one();
            assert!(adoption.await.unwrap().unwrap());
            let rejection = crate::session::jobs::read_job_rejection(&child)
                .await
                .unwrap();
            assert!(
                mock.recorded_calls().is_empty(),
                "admission does not run a model"
            );
            proxy_task.abort();
            let _ = proxy_task.await;
            assert!(
                rejection.is_none(),
                "valid concurrent attachment was rejected: {rejection:?}"
            );
            assert!(
                executor.is_watching_session(&id).await,
                "the original published child must be watched"
            );
            let settings = test_service_login(&socket, "test");
            let restarted = published_executor(&settings, agents, agent).await;
            while !restarted.is_watching_session(&id).await {
                tokio::task::yield_now().await;
            }
            assert!(
                restarted
                    .validate_accepted_job(&child)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                registry
                    .list_sessions()
                    .await
                    .unwrap()
                    .iter()
                    .filter(|row| row
                        .source
                        .as_deref()
                        .is_some_and(|source| source.starts_with("job-stage:")))
                    .count(),
                1
            );
            assert_eq!(
                Session::new(ConversationId(id.clone()), child.clone())
                    .await
                    .entries()
                    .iter()
                    .filter(|entry| entry.entry_type == EntryType::Directive)
                    .count(),
                1
            );
            restarted.shutdown().await;
            drop(shutdown);
            service_task.await.unwrap().unwrap();
        }),
    )
    .await
    .expect("concurrent admission and restart must finish");
}

#[tokio::test]
async fn published_job_admission_rejects_malformed_or_untrusted_scope() {
    let (_owner, server, registry) = server_fixture().await;
    server.shutdown().await;
    let (agent, _) = seed_agent(&server, &registry, "default").await;
    let (parent_id, _) = registry.create_session(Some("cli")).await.unwrap();
    registry
        .attach_agent_to_session(&parent_id.0, &agent)
        .await
        .unwrap();
    let other_agent = serde_json::to_string(&vec![make_agent_ref("other-agent", None)]).unwrap();
    let narrow = serde_json::to_string(&crate::grants::Grants {
        shell: Some(crate::grants::ShellGrant {
            allow: crate::grants::Allowlist::Only(vec![]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    for (field, value) in [
        ("agents", "not-json"),
        ("capabilities", "not-json"),
        ("host_agent_db_id", "other-agent"),
        ("agents", other_agent.as_str()),
        ("capabilities", narrow.as_str()),
    ] {
        let prepared = registry
            .prepare_agent_job(&parent_id.0, "default", "one task")
            .await
            .unwrap();
        let child = prepared.db.clone();
        let txn = child.new_transaction().await.unwrap();
        txn.get_store::<eidetica::store::DocStore>("meta")
            .await
            .unwrap()
            .set_string(field, value)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let id = registry.publish_agent_job(prepared).await.unwrap();
        assert!(server.register_accepted_job(&child).await.unwrap());
        assert!(
            crate::session::jobs::read_job_rejection(&child)
                .await
                .unwrap()
                .is_some(),
            "{field}={value} must be rejected"
        );
        assert!(
            crate::session::jobs::read_accepted_job(&child)
                .await
                .unwrap()
                .is_none(),
            "{field}={value} must not authorize execution"
        );
        assert!(!server.is_watching_session(&id.0).await, "{field}={value}");
    }
}

#[tokio::test]
async fn published_job_admission_refuses_catalog_corruption_and_routing_mismatch() {
    use eidetica::store::DocStore;

    let (_owner, server, registry) = server_fixture().await;
    server.shutdown().await;
    let (agent, _) = seed_agent(&server, &registry, "default").await;
    let (parent_id, _) = registry.create_session(Some("cli")).await.unwrap();
    registry
        .attach_agent_to_session(&parent_id.0, &agent)
        .await
        .unwrap();

    for (store_name, reason) in [
        ("session_catalog", "invalid catalog status"),
        ("sessions", "catalog differs"),
    ] {
        let prepared = registry
            .prepare_agent_job(&parent_id.0, "default", "one task")
            .await
            .unwrap();
        let child = prepared.db.clone();
        let id = registry.publish_agent_job(prepared).await.unwrap();
        let txn = registry.chaz_group().new_transaction().await.unwrap();
        let store = txn.get_store::<DocStore>(store_name).await.unwrap();
        if store_name == "session_catalog" {
            let mut row = store.get_node(&id.0).await.unwrap();
            row.set("status", "unknown");
            store.set_node(&id.0, row).await.unwrap();
        } else {
            store.set_string(&id.0, "unrelated").await.unwrap();
        }
        txn.commit().await.unwrap();

        assert!(server.register_accepted_job(&child).await.unwrap());
        let rejection = crate::session::jobs::read_job_rejection(&child)
            .await
            .unwrap()
            .unwrap();
        assert!(
            rejection.contains(reason),
            "unexpected rejection: {rejection}"
        );
        assert!(
            crate::session::jobs::read_accepted_job(&child)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!server.is_watching_session(&id.0).await);
    }
}

// The published DB ID is the handle; neither watcher creates a replacement.
#[tokio::test]
async fn published_job_is_adopted_without_creating_another_child() {
    Box::pin(async {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("published.sock");
        let (owner, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("job-test", "test-password"),
        )
        .await
        .unwrap();
        crate::test_support::provision_roots(&mut user).await;
        let restricted = crate::grants::Grants {
            shell: Some(crate::grants::ShellGrant {
                allow: crate::grants::Allowlist::Only(vec![]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut agent_config = AgentDbConfig::default();
        agent_config.grants.insert("calculate".into(), restricted);
        agent_config.max_spawn_depth = Some(2);
        let (agent_db, pubkey) = create_agent_db(
            &mut user,
            "default",
            &agent_config,
            &AgentMeta {
                display_name: Some("default".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let agent = DbEntry {
            db_id: agent_db.id(),
            display_name: "default".into(),
            pubkey,
        };
        let (shutdown, task) = start_test_service(owner, &socket).await;
        let settings = test_service_login(&socket, "job-test");
        let agents = Arc::new(AgentRegistry::with_default_agent());
        let mut configured = agents.get("default").unwrap();
        configured.max_spawn_depth = 2;
        configured.grants.insert(
            "calculate".into(),
            crate::grants::Grants {
                shell: Some(crate::grants::ShellGrant {
                    allow: crate::grants::Allowlist::Only(vec![]),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        agents.upsert(configured);
        let client = crate::instance::connect_with(&settings, crate::config::ExecutionRole::Client)
            .await
            .unwrap();
        let client_registry = Arc::new(
            crate::session::SessionRegistry::new(client.instance, client.user, agents.clone())
                .await
                .unwrap(),
        );
        let (parent_id, _) = client_registry.create_session(Some("cli")).await.unwrap();
        client_registry
            .attach_agent_to_session(&parent_id.0, &agent)
            .await
            .unwrap();
        let prepared = client_registry
            .prepare_agent_job(&parent_id.0, "default", "one task")
            .await
            .unwrap();
        let id = prepared.db.root_id().to_string();
        assert!(
            !client_registry
                .list_sessions()
                .await
                .unwrap()
                .iter()
                .any(|row| row.session_db_id == id)
        );
        let client_server = client_server_fixture_from_registry(client_registry.clone()).await;
        assert!(!client_server.executor_authorized);
        let mut executors = Vec::new();
        for _ in 0..2 {
            executors.push(published_executor(&settings, agents.clone(), agent.clone()).await);
        }
        assert_eq!(
            client_registry.publish_agent_job(prepared).await.unwrap().0,
            id
        );
        assert_eq!(
            client_server.job_status(&id).await.unwrap().state,
            crate::session::jobs::JobState::Pending
        );
        let (_, child) = client_registry.open_session(&id).await.unwrap();
        assert!(client_server.register_accepted_job(&child).await.is_err());
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let mut watching = false;
                for server in &executors {
                    watching |= server.is_watching_session(&id).await;
                }
                if watching {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("published child must be adopted by an executor");
        let rows = client_registry.list_sessions().await.unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| row
                    .source
                    .as_deref()
                    .is_some_and(|source| source.starts_with("job-stage:")))
                .count(),
            1
        );
        assert_eq!(
            Session::new(ConversationId(id.clone()), child.clone())
                .await
                .entries()
                .iter()
                .filter(|entry| entry.entry_type == EntryType::Directive)
                .count(),
            1
        );
        assert!(
            crate::session::jobs::read_accepted_job(&child)
                .await
                .unwrap()
                .is_some()
        );
        // A second executor can adopt the same handle after the first one has
        // accepted it; neither has a creation path in this watcher.
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !executors[0].is_watching_session(&id).await
                || !executors[1].is_watching_session(&id).await
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("both executors must adopt the same child ID");
        let refs = agent_db.list_session_refs().await.unwrap();
        assert_eq!(
            refs.iter().filter(|row| row.session_db_id == id).count(),
            1,
            "duplicate Agent DB session references for one child"
        );
        // Poll these phases as siblings so the nested-job frame is off the
        // debug test stack when the restarted executor builds its context hub.
        let (nested_id, nested_db) = Box::pin(async {
            // The accepted child is itself a parent. Its durable per-tool and depth
            // limits are inherited even when its model turn has already completed.
            let first = crate::session::jobs::read_accepted_job(&child)
                .await
                .unwrap()
                .unwrap();
            let nested = client_registry
                .prepare_agent_job(&id, "default", "nested")
                .await
                .unwrap();
            let nested_id = nested.db.root_id().to_string();
            client_registry.publish_agent_job(nested).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                while crate::session::jobs::read_accepted_job(
                    &client_registry.open_session(&nested_id).await.unwrap().1,
                )
                .await
                .unwrap()
                .is_none()
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("nested published child must be accepted");
            let (_, nested_db) = client_registry.open_session(&nested_id).await.unwrap();
            let second = crate::session::jobs::read_accepted_job(&nested_db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                second.definition.call_depth,
                first.definition.call_depth + 1
            );
            assert_eq!(
                second.definition.tool_ceilings,
                first.definition.tool_ceilings
            );
            assert_eq!(
                second.definition.capability_ceiling,
                first.definition.capability_ceiling
            );
            assert_eq!(
                second.definition.max_call_depth,
                first.definition.max_call_depth
            );
            assert_eq!(second.definition.allowed_tools, vec!["calculate"]);
            assert_eq!(
                second.definition.tool_ceilings["calculate"]
                    .shell
                    .as_ref()
                    .unwrap()
                    .allow,
                crate::grants::Allowlist::Only(vec![])
            );
            for server in &executors {
                assert!(
                    server
                        .validate_accepted_job(&nested_db)
                        .await
                        .unwrap()
                        .is_some()
                );
            }
            let over_depth = client_registry
                .prepare_agent_job(&nested_id, "default", "third")
                .await
                .unwrap();
            let over_depth_id = over_depth.db.root_id().to_string();
            client_registry.publish_agent_job(over_depth).await.unwrap();
            let forged = client_registry
                .prepare_agent_job(&parent_id.0, "default", "one task")
                .await
                .unwrap();
            let forged_id = forged.db.root_id().to_string();
            let mut forged_session =
                Session::new(ConversationId(forged_id.clone()), forged.db.clone()).await;
            forged_session
                .add_entry(SessionEntry {
                    sender: "client".into(),
                    content: "second directive".into(),
                    timestamp: Utc::now(),
                    entry_type: EntryType::Directive,
                    metadata: None,
                    routing: None,
                })
                .await
                .unwrap();
            client_registry.publish_agent_job(forged).await.unwrap();
            let (narrow_id, narrow_parent) =
                client_registry.create_session(Some("cli")).await.unwrap();
            client_registry
                .attach_agent_to_session(&narrow_id.0, &agent)
                .await
                .unwrap();
            Session::new(narrow_id.clone(), narrow_parent)
                .await
                .update_meta(|meta| {
                    meta.capabilities.shell = Some(crate::grants::ShellGrant {
                        allow: crate::grants::Allowlist::Only(vec![]),
                        ..Default::default()
                    });
                })
                .await
                .unwrap();
            let narrow = client_registry
                .prepare_agent_job(&narrow_id.0, "default", "narrow")
                .await
                .unwrap();
            let narrow_job_id = narrow.db.root_id().to_string();
            client_registry.publish_agent_job(narrow).await.unwrap();
            let forged_parent = client_registry
                .prepare_agent_job(&parent_id.0, "default", "linked")
                .await
                .unwrap();
            let forged_parent_id = forged_parent.db.root_id().to_string();
            let txn = forged_parent.db.new_transaction().await.unwrap();
            txn.get_store::<eidetica::store::DocStore>("job_request")
                .await
                .unwrap()
                .set_string(
                    "v1",
                    serde_json::to_string(&crate::session::JobRequest {
                        parent_id: narrow_id.0.clone(),
                        target: "default".into(),
                        task: "linked".into(),
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            txn.commit().await.unwrap();
            client_registry
                .publish_agent_job(forged_parent)
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                while !matches!(
                    client_server.job_status(&forged_id).await.unwrap().state,
                    crate::session::jobs::JobState::Rejected { .. }
                ) || !matches!(
                    client_server
                        .job_status(&narrow_job_id)
                        .await
                        .unwrap()
                        .state,
                    crate::session::jobs::JobState::Rejected { .. }
                ) || !matches!(
                    client_server
                        .job_status(&forged_parent_id)
                        .await
                        .unwrap()
                        .state,
                    crate::session::jobs::JobState::Rejected { .. }
                ) || !matches!(
                    client_server
                        .job_status(&over_depth_id)
                        .await
                        .unwrap()
                        .state,
                    crate::session::jobs::JobState::Rejected { .. }
                ) {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("invalid and narrow published jobs must be rejected");
            for rejected_id in [
                &forged_id,
                &narrow_job_id,
                &forged_parent_id,
                &over_depth_id,
            ] {
                let (_, db) = client_registry.open_session(rejected_id).await.unwrap();
                assert!(
                    crate::session::jobs::read_accepted_job(&db)
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(!executors[0].is_watching_session(rejected_id).await);
                assert!(!executors[1].is_watching_session(rejected_id).await);
            }
            for server in &executors {
                server.shutdown().await;
            }
            (nested_id, nested_db)
        })
        .await;
        Box::pin(async {
            let restarted = published_executor(&settings, agents.clone(), agent.clone()).await;
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                while !restarted.is_watching_session(&id).await
                    || !restarted.is_watching_session(&nested_id).await
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("restart must re-adopt both published handles");
            assert!(
                restarted
                    .validate_accepted_job(&child)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                restarted
                    .validate_accepted_job(&nested_db)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                client_registry
                    .list_sessions()
                    .await
                    .unwrap()
                    .iter()
                    .filter(|row| row
                        .source
                        .as_deref()
                        .is_some_and(|source| source.starts_with("job-stage:")))
                    .count(),
                6
            );
            let changed = Session::new(ConversationId(nested_id.clone()), nested_db.clone()).await;
            changed
                .update_meta(|meta| meta.agents[0].home_pubkey = Some("forged-home".into()))
                .await
                .unwrap();
            assert!(restarted.validate_accepted_job(&nested_db).await.is_err());
            changed
                .update_meta(|meta| meta.agents[0].home_pubkey = Some(agent.pubkey.to_string()))
                .await
                .unwrap();
            assert!(
                restarted
                    .validate_accepted_job(&nested_db)
                    .await
                    .unwrap()
                    .is_some()
            );
            restarted.shutdown().await;
        })
        .await;
        for server in executors {
            server.shutdown().await;
        }
        client_server.shutdown().await;
        drop(shutdown);
        task.await.unwrap().unwrap();
    })
    .await;
}

tokio::task_local! {
    static LATE_JOB_RESULT_JSON: String;
}

// Simulate a receipt landing between the two reads without racing a watcher.
pub(super) async fn publish_late_job_result(db: &eidetica::Database) {
    if let Ok(json) = LATE_JOB_RESULT_JSON.try_with(Clone::clone) {
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<eidetica::store::DocStore>("job_result")
            .await
            .unwrap()
            .set_string("v1", &json)
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }
}

#[tokio::test]
async fn accepted_job_result_reads_preserve_processing_ownership() {
    use crate::session::jobs::{JobResult, JobState, JobTerminal, read_job_result};
    use crate::test_support::{MockBackend, MockHost};

    Box::pin(async {
        let host = Arc::new(MockHost::new());
        let (_owner, server, registry) = server_fixture_with_host(host.clone()).await;
        // Drive wakes explicitly, but use real admission and execution. The
        // processing loop is the only owned task on a fresh fixture.
        let processing_loop = {
            let mut tasks = server.owned_tasks.lock().unwrap();
            assert_eq!(tasks.len(), 1);
            tasks.pop().unwrap()
        };
        processing_loop.abort();
        assert!(processing_loop.await.unwrap_err().is_cancelled());

        let (agent, _) = seed_agent(&server, &registry, "default").await;
        let (parent_id, _) = registry.create_session(Some("cli")).await.unwrap();
        registry
            .attach_agent_to_session(&parent_id.0, &agent)
            .await
            .unwrap();
        let mock = Arc::new(MockBackend::new());
        mock.push_text("finished");
        let backend = BackendManager::with_mock(
            mock.clone(),
            crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
        );
        let submit = async |task| {
            let sid = server
                .submit_agent_job(&parent_id.0, "default", task)
                .await
                .unwrap();
            let (id, db) = registry.open_session(&sid).await.unwrap();
            assert!(server.register_accepted_job(&db).await.unwrap());
            server.sessions.lock().await.get_mut(&sid).unwrap().backend = backend.clone();
            (sid, Session::new(id, db).await)
        };

        let (sid, session) = submit("retry after a read error").await;
        let error = LATE_JOB_RESULT_JSON
            .scope("not json".into(), server.process_session(&sid))
            .await
            .unwrap_err();
        assert!(error.is::<serde_json::Error>(), "{error:#}");
        assert!(!server.processing.lock().await.contains(&sid));
        assert!(session.attempts_for_test().await.is_empty());
        assert_eq!(
            server.semaphore.available_permits(),
            MAX_CONCURRENT_LLM_CALLS
        );
        assert!(mock.recorded_calls().is_empty());
        assert!(host.recorded_calls().is_empty());

        // The same stored error now hits the first read. This wake must not
        // clear the reservation held by a different owner.
        assert!(server.processing.lock().await.insert(sid.clone()));
        let error = server.process_session(&sid).await.unwrap_err();
        assert!(error.is::<serde_json::Error>(), "{error:#}");
        assert!(server.processing.lock().await.remove(&sid));

        let txn = session.database().new_transaction().await.unwrap();
        assert!(
            txn.get_store::<eidetica::store::DocStore>("job_result")
                .await
                .unwrap()
                .delete("v1")
                .await
                .unwrap()
        );
        txn.commit().await.unwrap();
        assert_eq!(
            server.job_status(&sid).await.unwrap().state,
            JobState::Queued
        );
        assert!(server.process_session(&sid).await.unwrap().is_none());
        await_no_processing(&server, &sid).await;
        assert_eq!(
            server.job_status(&sid).await.unwrap().state,
            JobState::Succeeded {
                text: Some("finished".into())
            }
        );
        let attempts = session.attempts_for_test().await;
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].status,
            crate::session::TurnAttemptStatus::Completed
        );
        assert_eq!(mock.recorded_calls().len(), 1);

        let (sid, session) = submit("receipt arrives during admission").await;
        let receipt = JobResult {
            attempt_id: "already-delivered".into(),
            terminal: JobTerminal::Success {
                text: Some("done elsewhere".into()),
            },
            execution_id: None,
        };
        let outcome = LATE_JOB_RESULT_JSON
            .scope(
                serde_json::to_string(&receipt).unwrap(),
                server.process_session(&sid),
            )
            .await
            .unwrap();
        assert!(outcome.is_none());
        assert!(!server.processing.lock().await.contains(&sid));
        assert!(session.attempts_for_test().await.is_empty());
        assert_eq!(
            read_job_result(session.database()).await.unwrap(),
            Some(receipt)
        );
        assert_eq!(mock.recorded_calls().len(), 1);
        assert!(host.recorded_calls().is_empty());
        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn job_participation_refusal_preserves_processing_reservation() {
    use eidetica::store::{DocStore, Table};
    use tracing::instrument::WithSubscriber;

    let mock = Arc::new(crate::test_support::MockBackend::new());
    let backend =
        BackendManager::with_mock(mock.clone(), crate::test_support::empty_secrets().await);
    let (_instance, server, registry) = server_fixture_backend(
        Arc::new(crate::test_support::MockHost::new()),
        Arc::new(crate::test_support::context_hub().await),
        Some(backend),
    )
    .await;
    // Drive wakes directly; leave the server running so it can retain capacity waiters.
    let dispatcher = server.owned_tasks.lock().unwrap().pop().unwrap();
    dispatcher.abort();
    assert!(dispatcher.await.unwrap_err().is_cancelled());

    let (agent, _) = seed_agent(&server, &registry, "default").await;
    let (parent, _) = registry.create_session(Some("cli")).await.unwrap();
    registry
        .attach_agent_to_session(&parent.0, &agent)
        .await
        .unwrap();

    for held in [false, true] {
        let prepared = registry
            .prepare_agent_job(&parent.0, "default", "queued task")
            .await
            .unwrap();
        let child = prepared.db.clone();
        let sid = registry.publish_agent_job(prepared).await.unwrap().0;
        assert!(server.register_accepted_job(&child).await.unwrap());
        let permits = if held {
            let permits = server
                .semaphore
                .clone()
                .try_acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)
                .unwrap();
            assert!(
                Box::pin(server.process_session(&sid))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(server.processing.lock().await.contains(&sid));
            assert!(!server.owned_tasks.lock().unwrap()[0].is_finished());
            Some(permits)
        } else {
            // Match the held case's activation record without admitting a waiter.
            crate::session::execution::activate_fresh(&child)
                .await
                .unwrap();
            None
        };
        // Simulate a legacy write after activation. Admission remains valid,
        // but the next wake must stop at the execution participation gate.
        let txn = child.new_transaction().await.unwrap();
        txn.get_store::<DocStore>("job_owner")
            .await
            .unwrap()
            .set_string("v1", "legacy")
            .await
            .unwrap();
        txn.commit().await.unwrap();
        assert!(
            server
                .validate_accepted_job(&child)
                .await
                .unwrap()
                .is_some()
        );

        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("chaz_core::server::jobs=warn")
            .without_time()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        assert!(
            Box::pin(server.process_session(&sid))
                .with_subscriber(subscriber)
                .await
                .unwrap()
                .is_none()
        );
        let logs = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            logs.lines().any(|line| line.contains(&sid)
                && line.contains(
                    "Job session is not on the execution-participation protocol; holding"
                )
                && line.contains("legacy ownership writes after execution activation")),
            "{logs}"
        );
        assert_eq!(
            server.processing.lock().await.contains(&sid),
            held,
            "refusal does not own the reservation"
        );
        assert_eq!(server.owned_tasks.lock().unwrap().len(), usize::from(held));
        assert_eq!(
            server.semaphore.available_permits(),
            if held { 0 } else { MAX_CONCURRENT_LLM_CALLS }
        );

        if held {
            // Withdraw the runtime so the original waiter releases its marker
            // when capacity returns, without starting an attempt.
            server.deregister_session(&sid).await;
            assert!(server.processing.lock().await.contains(&sid));
            let waiter = server.owned_tasks.lock().unwrap().pop().unwrap();
            drop(permits);
            tokio::time::timeout(ASYNC_TEST_TIMEOUT, waiter)
                .await
                .unwrap()
                .unwrap();
            assert!(!server.processing.lock().await.contains(&sid));
        }
        assert_eq!(
            server.semaphore.available_permits(),
            MAX_CONCURRENT_LLM_CALLS
        );
        assert!(server.live_attempts.lock().await.is_empty());
        assert!(
            child
                .new_transaction()
                .await
                .unwrap()
                .get_store::<Table<crate::session::TurnAttempt>>("turn_attempts")
                .await
                .unwrap()
                .search(|_| true)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(mock.recorded_calls().is_empty());
    }
    server.shutdown().await;
}

#[tokio::test]
async fn accepted_job_restart_uses_agent_db_depth_not_yaml() {
    use crate::commands::{Command, CommandContext, CommandOutcome, dispatch};
    use crate::session::jobs::{JobState, read_accepted_job};

    let dir = tempfile::tempdir().unwrap();
    Box::pin(async {
        let socket = dir.path().join("job-depth.sock");
        let (owner, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("job-depth", "test-password"),
        )
        .await
        .unwrap();
        let config: crate::config::Config = serde_yaml::from_str(concat!(
            "agents:\n  - name: default\n    max_spawn_depth: 2\n",
            "  - name: target\n    max_spawn_depth: 2\n",
        ))
        .unwrap();
        let mut entries = Vec::new();
        for cfg in config.agents.as_ref().unwrap() {
            let (db, pubkey) = create_agent_db(
                &mut user,
                &cfg.name,
                &AgentDbConfig::from_agent_config(cfg),
                &AgentMeta {
                    display_name: Some(cfg.name.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            entries.push(DbEntry {
                db_id: db.id(),
                display_name: cfg.name.clone(),
                pubkey,
            });
        }
        let (shutdown, task) = start_test_service(owner, &socket).await;
        let settings = test_service_login(&socket, "job-depth");
        let (executor, mock) = published_executor_with_mock(
            &settings,
            Arc::new(seed_registry(&config)),
            entries[0].clone(),
        )
        .await;
        executor.agent_index().register(entries[1].clone());
        let permits = executor
            .semaphore
            .clone()
            .try_acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)
            .unwrap();
        let registry = executor.registry();
        let (parent_id, parent_db) = registry.create_session(Some("cli")).await.unwrap();
        registry
            .attach_agent_to_session(&parent_id.0, &entries[0])
            .await
            .unwrap();
        let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
        let ctx = CommandContext {
            server: &executor,
            secrets: &secrets,
            backend: &executor.default_backend,
            session_db_id: &parent_id.0,
            session_db: &parent_db,
            current_agent: "default",
            session_name: None,
        };
        for (name, depth) in [("default", "4"), ("target", "3")] {
            match dispatch(
                Command::AgentSet {
                    agent_ref: name.into(),
                    field: "max_spawn_depth".into(),
                    value: depth.into(),
                },
                &ctx,
            )
            .await
            {
                CommandOutcome::Text(_) => {}
                CommandOutcome::Error(error) => panic!("/agent set failed: {error}"),
                _ => panic!("unexpected /agent set outcome"),
            }
        }
        let id = executor
            .submit_agent_job(&parent_id.0, "target", "held across restart")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !executor.processing.lock().await.contains(&id) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("accepted job must be queued for capacity");
        let (_, child) = registry.open_session(&id).await.unwrap();
        let accepted = read_accepted_job(&child).await.unwrap().unwrap();
        assert_eq!(accepted.definition.max_call_depth, 3);
        assert_eq!(
            executor.job_status(&id).await.unwrap().state,
            JobState::Queued
        );
        assert!(mock.recorded_calls().is_empty());
        executor.shutdown().await;
        drop(permits);

        // A new executor rebuilds the registry from unchanged YAML, not the old
        // process's /agent set-updated runtime entries. The service retains the DBs.
        let fresh_agents = Arc::new(seed_registry(&config));
        assert_eq!(fresh_agents.get("default").unwrap().max_spawn_depth, 2);
        assert_eq!(fresh_agents.get("target").unwrap().max_spawn_depth, 2);
        let (restarted, next_mock) =
            published_executor_with_mock(&settings, fresh_agents, entries[0].clone()).await;
        restarted.agent_index().register(entries[1].clone());
        let _permits = restarted
            .semaphore
            .clone()
            .try_acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)
            .unwrap();
        assert_eq!(
            restarted
                .validate_accepted_job(&child)
                .await
                .expect("restart must validate against persisted AgentDb depths"),
            Some(accepted.clone())
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !restarted.is_watching_session(&id).await {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("restart must adopt the original queued child");
        assert_eq!(
            restarted.job_status(&id).await.unwrap().state,
            JobState::Queued
        );
        assert!(next_mock.recorded_calls().is_empty());
        assert_eq!(
            read_accepted_job(&child).await.unwrap(),
            Some(accepted.clone())
        );

        // Hydration is not permission to rewrite an accepted ceiling. A real DB
        // policy change must still fail depth/authority validation, in either direction.
        let target_db = restarted
            .registry()
            .open_agent_db(&entries[1].db_id, Some(&entries[1].pubkey))
            .await
            .unwrap()
            .unwrap();
        let mut cfg = target_db.read_config().await.unwrap();
        for (depth, error) in [
            (0, "spawn depth exceeds Agent ceiling"),
            (5, "accepted job authority differs from parent"),
        ] {
            cfg.max_spawn_depth = Some(depth);
            target_db.write_config(&cfg).await.unwrap();
            let refused = restarted.validate_accepted_job(&child).await.unwrap_err();
            assert!(refused.to_string().contains(error), "{refused}");
            assert_eq!(
                read_accepted_job(&child).await.unwrap(),
                Some(accepted.clone())
            );
        }
        cfg.max_spawn_depth = Some(3);
        target_db.write_config(&cfg).await.unwrap();
        assert_eq!(
            restarted.validate_accepted_job(&child).await.unwrap(),
            Some(accepted)
        );
        assert_eq!(
            restarted
                .registry()
                .list_sessions()
                .await
                .unwrap()
                .iter()
                .filter(|row| row
                    .source
                    .as_deref()
                    .is_some_and(|s| s.starts_with("job-stage:")))
                .count(),
            1,
            "restart must not create a replacement child"
        );
        restarted.shutdown().await;
        drop(shutdown);
        task.await.unwrap().unwrap();
    })
    .await;
}

#[tokio::test]
async fn client_submission_publishes_one_child_then_executor_runs_it() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("client-submit.sock");
    // Keep setup, publication and execution in separate poll frames for the default debug stack.
    let (owner, agent, foreign_home) = Box::pin(async {
        let (owner, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("submitter", "test-password"),
        )
        .await
        .unwrap();
        let (agent_db, pubkey) = create_agent_db(
            &mut user,
            "default",
            &AgentDbConfig::default(),
            &AgentMeta {
                display_name: Some("default".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let agent = DbEntry {
            db_id: agent_db.id(),
            display_name: "default".into(),
            pubkey,
        };
        crate::test_support::provision_roots(&mut user).await;
        let (_, foreign_home) = create_agent_db(
            &mut user,
            "foreign",
            &AgentDbConfig::default(),
            &AgentMeta {
                display_name: Some("foreign".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (owner, agent, foreign_home)
    })
    .await;
    let (client, registry, parent_id, settings, agents, shutdown, task, id, child) =
        Box::pin(async {
            let (shutdown, task) = start_test_service(owner, &socket).await;
            let settings = test_service_login(&socket, "submitter");
            let agents = Arc::new(AgentRegistry::with_default_agent());
            let client =
                crate::instance::connect_with(&settings, crate::config::ExecutionRole::Client)
                    .await
                    .unwrap();
            let registry = Arc::new(
                crate::session::SessionRegistry::new(client.instance, client.user, agents.clone())
                    .await
                    .unwrap(),
            );
            let (parent_id, _) = registry.create_session(Some("cli")).await.unwrap();
            registry
                .attach_agent_to_session(&parent_id.0, &agent)
                .await
                .unwrap();
            let client = client_server_fixture_from_registry(registry.clone()).await;
            assert!(!client.is_executor_authorized());
            // Discard the reply as if the caller lost the publication acknowledgement.
            client
                .submit_agent_job(&parent_id.0, "default", "one task")
                .await
                .unwrap();
            let jobs: Vec<_> = registry
                .list_sessions()
                .await
                .unwrap()
                .into_iter()
                .filter(|row| {
                    row.source
                        .as_deref()
                        .is_some_and(|s| s.starts_with("job-stage:"))
                })
                .collect();
            assert_eq!(
                jobs.len(),
                1,
                "inspection must recover the sole published handle"
            );
            let id = &jobs[0].session_db_id;
            assert_eq!(
                client.job_status(id).await.unwrap().state,
                crate::session::jobs::JobState::Pending
            );
            let (_, child) = registry.open_session(id).await.unwrap();
            assert_eq!(
                Session::new(ConversationId(id.clone()), child.clone())
                    .await
                    .entries()
                    .iter()
                    .filter(|entry| entry.entry_type == EntryType::Directive)
                    .count(),
                1
            );
            assert!(client.register_accepted_job(&child).await.is_err());
            assert!(!client.is_watching_session(id).await);
            (
                client,
                registry,
                parent_id,
                settings,
                agents,
                shutdown,
                task,
                id.clone(),
                child,
            )
        })
        .await;

    Box::pin(async {
        let id = &id;
        let agent_for_narrow = agent.clone();
        let (executor, mock) = published_executor_with_mock(&settings, agents, agent).await;
        let finished = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            client.wait_job(id, std::time::Duration::from_secs(14)),
        )
        .await
        .expect("executor should run the prewritten Directive")
        .unwrap();
        assert_eq!(
            finished.state,
            crate::session::jobs::JobState::Succeeded {
                text: Some("finished".into())
            }
        );
        assert_eq!(client.job_status(id).await.unwrap(), finished);
        assert_eq!(
            mock.recorded_calls().len(),
            1,
            "one mock model execution, none on client"
        );
        assert_eq!(
            registry
                .list_sessions()
                .await
                .unwrap()
                .iter()
                .filter(|row| row
                    .source
                    .as_deref()
                    .is_some_and(|s| s.starts_with("job-stage:")))
                .count(),
            1
        );
        assert_eq!(
            Session::new(ConversationId(id.clone()), child)
                .await
                .entries()
                .iter()
                .filter(|entry| entry.entry_type == EntryType::Directive)
                .count(),
            1
        );
        let invalid = client
            .submit_agent_job(&parent_id.0, "not-hosted", "invalid")
            .await
            .unwrap();
        let (narrow_id, narrow_db) = registry.create_session(Some("cli")).await.unwrap();
        registry
            .attach_agent_to_session(&narrow_id.0, &agent_for_narrow)
            .await
            .unwrap();
        Session::new(narrow_id.clone(), narrow_db)
            .await
            .update_meta(|meta| {
                meta.capabilities.shell = Some(crate::grants::ShellGrant {
                    allow: crate::grants::Allowlist::Only(vec![]),
                    ..Default::default()
                });
            })
            .await
            .unwrap();
        let narrow = client
            .submit_agent_job(&narrow_id.0, "default", "narrow")
            .await
            .unwrap();
        for rejected in [&invalid, &narrow] {
            let status = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                client.wait_job(rejected, std::time::Duration::from_secs(14)),
            )
            .await
            .expect("executor must reject invalid request")
            .unwrap();
            assert!(
                matches!(
                    status.state,
                    crate::session::jobs::JobState::Rejected { .. }
                ),
                "{status:?}"
            );
        }
        assert_eq!(
            mock.recorded_calls().len(),
            1,
            "rejected children cannot execute"
        );
        // An old-style staged marker plus a Directive cannot enter ordinary or
        // published-job execution, even when its ID appears in the catalog.
        let obsolete = registry
            .prepare_agent_job(&parent_id.0, "default", "obsolete")
            .await
            .unwrap();
        let obsolete_id = obsolete.db.root_id().to_string();
        crate::db_kind::write_marker(
            &obsolete.db,
            crate::db_kind::KIND_SESSION,
            "job-stage:obsolete",
        )
        .await
        .unwrap();
        registry.publish_agent_job(obsolete).await.unwrap();
        assert!(
            !executor
                .register_accepted_job(&registry.open_session(&obsolete_id).await.unwrap().1)
                .await
                .unwrap()
        );
        assert!(!executor.is_watching_session(&obsolete_id).await);
        assert!(
            executor
                .register_session(
                    &registry.open_session(&obsolete_id).await.unwrap().1,
                    executor.default_backend.clone(),
                    None,
                    None
                )
                .await
                .is_err()
        );
        assert_eq!(mock.recorded_calls().len(), 1);

        // A published, accepted job waits for capacity without a Started attempt.
        let permits = executor
            .semaphore
            .clone()
            .acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)
            .await
            .unwrap();
        mock.push_text("after capacity");
        let queued = client
            .submit_agent_job(&parent_id.0, "default", "queued")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !executor.processing.lock().await.contains(&queued) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("published job must wait for a runtime permit");
        let (_, queued_db) = registry.open_session(&queued).await.unwrap();
        assert_eq!(
            client.job_status(&queued).await.unwrap().state,
            crate::session::jobs::JobState::Queued
        );
        assert!(
            queued_db
                .new_transaction()
                .await
                .unwrap()
                .get_store::<eidetica::store::Table<crate::session::TurnAttempt>>("turn_attempts")
                .await
                .unwrap()
                .search(|_| true)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(mock.recorded_calls().len(), 1);
        let queued_tips = queued_db.snapshot().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(4500)).await;
        assert_eq!(
            queued_db.snapshot().await.unwrap(),
            queued_tips,
            "queued participation has zero timer writes beyond the former TTL"
        );
        assert_eq!(
            crate::session::execution::participants(&queued_db)
                .await
                .unwrap()
                .len(),
            1
        );
        drop(permits);
        assert_eq!(
            client
                .wait_job(&queued, std::time::Duration::from_secs(14))
                .await
                .unwrap()
                .state,
            crate::session::jobs::JobState::Succeeded {
                text: Some("after capacity".into())
            }
        );

        // Kill an attempt after the mock recorded a call, then reopen the same ID.
        mock.push_text("effect may have happened");
        let gate = mock.block_next_call();
        let held = client
            .submit_agent_job(&parent_id.0, "default", "interrupted")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(15), gate.wait_started())
            .await
            .expect("job attempt must start");
        executor.shutdown().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_stopped())
            .await
            .expect("shutdown must cancel the model call");
        let (_, held_db) = registry.open_session(&held).await.unwrap();
        let directive_id = crate::session::jobs::read_accepted_job(&held_db)
            .await
            .unwrap()
            .unwrap()
            .directive_id;
        assert!(matches!(
            client.job_status(&held).await.unwrap().state,
            crate::session::jobs::JobState::StartedUnknown { .. }
        ));
        let (restarted, next_mock) = published_executor_with_mock(
            &settings,
            Arc::new(AgentRegistry::with_default_agent()),
            agent_for_narrow,
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !restarted.is_watching_session(&held).await {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("restart must adopt held job");
        assert!(
            next_mock.recorded_calls().is_empty(),
            "uncertain attempt must not auto-replay"
        );
        assert!(matches!(
            restarted.job_status(&held).await.unwrap().state,
            crate::session::jobs::JobState::Interrupted { .. }
        ));
        restarted
            .retry_interrupted_turn(&held, &crate::session::TurnRequestId::parse(directive_id))
            .await
            .unwrap();
        assert_eq!(
            client
                .wait_job(&held, std::time::Duration::from_secs(14))
                .await
                .unwrap()
                .state,
            crate::session::jobs::JobState::Succeeded {
                text: Some("finished".into())
            }
        );
        assert_eq!(next_mock.recorded_calls().len(), 1);
        let (_, foreign_parent) = registry.open_session(&parent_id.0).await.unwrap();
        Session::new(parent_id.clone(), foreign_parent)
            .await
            .update_meta(|meta| meta.agents[0].home_pubkey = Some(foreign_home.to_string()))
            .await
            .unwrap();
        let refused = client
            .submit_agent_job(&parent_id.0, "default", "foreign parent home")
            .await
            .unwrap();
        let refused_status = client
            .wait_job(&refused, std::time::Duration::from_secs(2))
            .await
            .unwrap();
        assert!(
            matches!(
                refused_status.state,
                crate::session::jobs::JobState::Rejected { .. }
            ),
            "{refused_status:?}"
        );
        assert_eq!(next_mock.recorded_calls().len(), 1);
        restarted.shutdown().await;
        client.shutdown().await;
        drop(shutdown);
        task.await.unwrap().unwrap();
    })
    .await;
}

#[tokio::test]
async fn chaz_query_reports_persisted_agent_job_tool_ceilings() {
    use crate::runtime::RuntimeMessage;
    use crate::test_support::MockBackend;
    let (_instance, user) =
        Instance::create_backend(Box::new(InMemory::new()), NewAccount::passwordless("test"))
            .await
            .unwrap();
    let agents = Arc::new(AgentRegistry::with_default_agent());
    let registry = Arc::new(
        crate::session::SessionRegistry::new(_instance.clone(), user, agents.clone())
            .await
            .unwrap(),
    );
    let agent_index = HostedIndex::empty("agent");
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls(vec![(
        "query-tools".into(),
        "chaz".into(),
        serde_json::json!({"query": "tools", "period": null}).to_string(),
    )]);
    mock.push_text("done");
    let policies = Arc::new(crate::tool::ToolPolicyRegistry::empty());
    let tools = Arc::new(ToolRegistry::new());
    tools.register(crate::tools::ChazTool {
        policies: policies.clone(),
    });
    tools.register(crate::tools::Calculate);
    tools.register(crate::tools::GetTime);
    let host = Arc::new(crate::test_support::MockHost::new());
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    let server = Server::new(
        registry.clone(),
        agents,
        agent_index,
        HostedIndex::empty("bank"),
        HostedIndex::empty("skill_bank"),
        tools,
        policies,
        crate::test_support::permissive_security(),
        HashMap::new(),
        Default::default(),
        host.clone(),
        Arc::new(crate::test_support::context_hub().await),
        backend,
        Arc::new(crate::mcp::McpRegistry::new()),
        Some(crate::instance::ExecutorCapability::for_test()),
    );
    let (parent, parent_db) = seed_agent(&server, &registry, "parent").await;
    let mut parent_cfg = parent_db.read_config().await.unwrap();
    parent_cfg.tools = Some(vec!["calculate".into(), "chaz".into()]);
    parent_cfg.grants.insert("calculate".into(), serde_json::from_value(serde_json::json!({
        "shell": {"allow": []}, "network": {"endpoints": []}, "fs": {"allow_read": [], "allow_write": []}
    })).unwrap());
    parent_db.write_config(&parent_cfg).await.unwrap();
    let parent_agent = registry.agents.build_from_db_config("parent", &parent_cfg);
    registry.agents.upsert(parent_agent);
    let (_target, target_db) = seed_agent(&server, &registry, "child").await;
    let target_cfg = target_db.read_config().await.unwrap();
    assert!(target_cfg.grants.is_empty(), "target itself is permissive");
    registry
        .agents
        .upsert(registry.agents.build_from_db_config("child", &target_cfg));
    let (parent_id, _) = registry.create_session(Some("cli")).await.unwrap();
    registry
        .attach_agent_to_session(&parent_id.0, &parent)
        .await
        .unwrap();
    server.start_resident_session_watcher();
    let id = server
        .submit_agent_job(&parent_id.0, "child", "inspect your own tools")
        .await
        .unwrap();
    let status = server
        .wait_job(&id, std::time::Duration::from_secs(15))
        .await
        .unwrap();
    assert!(
        matches!(
            status.state,
            crate::session::jobs::JobState::Succeeded { .. }
        ),
        "{status:?}"
    );
    let (_, db) = registry.open_session(&id).await.unwrap();
    let accepted = crate::session::jobs::read_accepted_job(&db)
        .await
        .unwrap()
        .unwrap();
    let calls = mock.recorded_calls();
    assert_eq!(calls.len(), 2);
    let content = calls[1]
        .messages
        .iter()
        .find_map(|m| match m {
            RuntimeMessage::ToolResult { content, .. } => Some(content),
            _ => None,
        })
        .unwrap();
    // Runtime wraps successful JSON output as untrusted data.
    let begin = content.find('{').unwrap();
    let end = content.rfind('}').unwrap();
    let output: serde_json::Value = serde_json::from_str(&content[begin..=end]).unwrap();
    let rows = output["tools"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["calculate", "chaz"]
    );
    assert_eq!(
        rows[0]["effective_grants"],
        serde_json::to_value(&accepted.definition.tool_ceilings["calculate"]).unwrap()
    );
    assert_eq!(
        rows[0]["effective_grants"]["shell"]["allow"],
        serde_json::json!([])
    );
    assert_eq!(
        rows[0]["effective_grants"]["network"]["endpoints"],
        serde_json::json!([])
    );
    assert_eq!(
        rows[0]["effective_grants"]["fs"]["allow_read"],
        serde_json::json!([])
    );
    assert!(host.recorded_calls().is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn costs_command_preserves_operator_text_contract() {
    let (_instance, server, registry) = server_fixture().await;
    let (id, db) = registry.create_session(Some("cli")).await.unwrap();
    let mut session = Session::new(id.clone(), db.clone()).await;
    session
        .update_meta(|m| m.name = Some("fixture".into()))
        .await
        .unwrap();
    session
        .add_entry(SessionEntry {
            sender: "agent".into(),
            content: "message".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: Some(crate::runtime::ResponseMetadata {
                model: "model".into(),
                usage: crate::runtime::TokenUsage {
                    prompt_tokens: 100,
                    completion_tokens: 50,
                    cached_tokens: Some(10),
                    cost_usd: Some(0.25),
                    ..Default::default()
                },
                ..Default::default()
            }),
            routing: None,
        })
        .await
        .unwrap();
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let ctx = crate::commands::CommandContext {
        server: &server,
        secrets: &secrets,
        backend: &server.default_backend,
        session_db_id: &id.0,
        session_db: &db,
        current_agent: "agent",
        session_name: Some("fixture"),
    };
    let crate::commands::CommandOutcome::Text(text) =
        crate::commands::dispatch(crate::commands::Command::ListCosts, &ctx).await
    else {
        panic!("costs must return text")
    };
    assert_eq!(
        text,
        concat!(
            "LLM usage\n  Sessions: 1 scanned, 1 with recorded usage\n",
            "  Total: 1 call | 100 prompt + 50 completion (10 cached) | $0.2500\n",
            "\nBy model:\n  model                                       1 call  $0.2500\n",
            "\nTop sessions:\n  fixture                          [cli   ]    1 call  $0.2500\n"
        )
    );
    server.shutdown().await;
}

// ---- User stop requests ---------------------------------------------------

/// A registered session with `alpha` attached, answered by `backend`.
async fn gated_session(
    server: &Arc<Server>,
    registry: &Arc<crate::session::SessionRegistry>,
    entry: &DbEntry,
    backend: Arc<crate::test_support::MockBackend>,
) -> (eidetica::Database, String) {
    let (_conv, session_db) = registry.create_session(Some("t")).await.unwrap();
    let sid = session_db.root_id().to_string();
    registry.attach_agent_to_session(&sid, entry).await.unwrap();
    let backend = crate::backends::BackendManager::with_mock(
        backend,
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&session_db, backend, Some("alpha".to_string()), None)
        .await
        .unwrap();
    (session_db, sid)
}

async fn session_entries(session_db: &eidetica::Database, sid: &str) -> Vec<SessionEntry> {
    crate::session::Session::new(
        crate::types::ConversationId(sid.to_string()),
        session_db.clone(),
    )
    .await
    .entries()
    .to_vec()
}

/// Poll until at least `n` entries match `pred`; `false` after ~5s.
async fn await_entries(
    session_db: &eidetica::Database,
    sid: &str,
    n: usize,
    pred: impl Fn(&SessionEntry) -> bool,
) -> bool {
    for _ in 0..100 {
        if session_entries(session_db, sid)
            .await
            .iter()
            .filter(|e| pred(e))
            .count()
            >= n
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

fn is_stop(e: &SessionEntry) -> bool {
    e.sender == "alpha" && e.entry_type == EntryType::Error && e.content == TURN_STOPPED_MESSAGE
}
fn is_reply(e: &SessionEntry) -> bool {
    e.sender == "alpha" && e.entry_type == EntryType::Message
}

/// End to end through the executor, model-free: a user's stop event ends the
/// turn it targets and nothing else. The turn in a second session keeps
/// running and completes; a later turn in the stopped session is untouched by
/// the old stop, by a late-arriving stop stamped before it began, and by a
/// stop an agent writes.
#[tokio::test]
async fn a_user_stop_ends_only_the_turn_it_targets() {
    let (_inst, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);

    let stopped_backend = Arc::new(crate::test_support::MockBackend::new());
    stopped_backend.push_text("must not reply after stop");
    let stopped_gate = stopped_backend.block_next_call();
    let other_backend = Arc::new(crate::test_support::MockBackend::new());
    other_backend.push_text("reply");
    let other_gate = other_backend.block_next_call();
    let (db1, s1) = gated_session(&server, &registry, &entry, stopped_backend.clone()).await;
    let (db2, s2) = gated_session(&server, &registry, &entry, other_backend.clone()).await;

    write_user_message(&db1, &s1).await;
    write_user_message(&db2, &s2).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(stopped_gate.wait_started(), other_gate.wait_started());
    })
    .await
    .expect("both model calls must start before stop");

    // The stop: the same client API as /stop, persisted to the session.
    let mut client = Session::new(ConversationId(s1.clone()), db1.clone()).await;
    assert!(client.request_stop("user").await.unwrap());
    let old_stop = client.entries().last().unwrap().clone();
    assert!(
        await_entries(&db1, &s1, 1, is_stop).await,
        "the stop never ended the running turn"
    );
    assert!(
        !session_entries(&db1, &s1).await.iter().any(is_reply),
        "a stopped turn must not also reply"
    );

    // Unrelated work continues: the other session's turn is still running
    // and completes normally once its model call returns.
    assert!(!session_entries(&db2, &s2).await.iter().any(is_stop));
    other_gate.release();
    assert!(
        await_entries(&db2, &s2, 1, is_reply).await,
        "the other session's turn must complete"
    );

    await_no_processing(&server, &s1).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        stopped_gate.wait_stopped(),
    )
    .await
    .expect("stop must drop the in-flight model request");
    stopped_backend.push_text("reply");
    let next_gate = stopped_backend.block_next_call();
    write_user_message(&db1, &s1).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), next_gate.wait_started())
        .await
        .expect("turn 2 never started");

    // A delayed/repeated old event cannot stop the new attempt, even with
    // a future timestamp. An agent-written exact target is ignored too.
    let mut client = Session::new(ConversationId(s1.clone()), db1.clone()).await;
    let mut late = old_stop.clone();
    late.timestamp = Utc::now() + chrono::Duration::days(1);
    client.add_entry(late).await.unwrap();
    client.add_entry(old_stop).await.unwrap();
    assert!(client.request_stop("alpha").await.unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        session_entries(&db1, &s1)
            .await
            .iter()
            .filter(|e| is_stop(e))
            .count(),
        1,
        "turn 2 must not be stopped by a stale or agent-written stop"
    );

    next_gate.release();
    assert!(
        await_entries(&db1, &s1, 1, is_reply).await,
        "turn 2 must complete"
    );
    await_no_processing(&server, &s1).await;
    await_no_processing(&server, &s2).await;
    assert!(server.turns.lock().await.is_empty());
    server.shutdown().await;
}

/// A stop between durable start and runtime registration must be found by
/// the spawn path's fresh scan. Failed terminal persistence must not settle it.
#[tokio::test]
async fn a_stop_that_lands_before_the_turn_starts_still_stops_it() {
    for fail_terminal in [false, true] {
        let (_inst, server, registry) = server_fixture().await;
        let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
        register_alpha_agent_runtime(&server);
        let mock = Arc::new(crate::test_support::MockBackend::new());
        let (db, sid) = gated_session(&server, &registry, &entry, mock.clone()).await;
        // No dispatcher: only spawn's registration scan can observe this stop.
        server.shutdown().await;
        server.shutting_down.store(false, Ordering::Release);
        write_user_message(&db, &sid).await;
        let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
        let (request, _) = session
            .next_turn_request(|_| false, &Default::default())
            .await
            .unwrap()
            .unwrap();
        let attempt = session
            .start_turn_attempt(request.id.clone())
            .await
            .unwrap();
        let mut frontend = Session::new(ConversationId(sid.clone()), db.clone()).await;
        assert!(frontend.request_stop("user").await.unwrap());
        if fail_terminal {
            server.fail_transcript_after(0);
        }
        server.processing.lock().await.insert(sid.clone());
        server
            .live_attempts
            .lock()
            .await
            .insert(attempt.attempt_id.clone());
        let manager = crate::backends::BackendManager::with_mock(
            mock.clone(),
            crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
        );
        server
            .spawn_agent_task(
                sid.clone(),
                session,
                server.agents.get("alpha").unwrap(),
                None,
                manager,
                attempt.clone(),
                SpawnContext {
                    worker_prompt: None,
                    worker_model: None,
                    worker_role_suffix: None,
                    job_projection: None,
                    job_retry: None,
                    job_incarnation: None,
                    job_authority: None,
                    call_depth: 0,
                    max_call_depth: 0,
                    parent_tools: None,
                    completion_tx: None,
                    processing: server.processing.clone(),
                    turns: server.turns.clone(),
                },
                None,
                None,
            )
            .await;
        await_no_processing(&server, &sid).await;
        let reopened = Session::new(ConversationId(sid), db).await;
        let state = reopened
            .turn_request(&request.id, |name| name == "alpha", &Default::default())
            .await
            .unwrap()
            .unwrap()
            .state;
        let transcript = reopened.turn_transcript(&attempt.attempt_id).await.unwrap();
        if fail_terminal {
            assert_eq!(
                state,
                TurnRequestState::Interrupted {
                    attempt_id: attempt.attempt_id
                }
            );
            assert!(transcript.is_empty());
            assert!(!reopened.entries().iter().any(is_stop));
        } else {
            assert!(
                matches!(state, TurnRequestState::Completed { .. }),
                "{state:?}"
            );
            assert_eq!(transcript.len(), 1);
            assert!(matches!(
                transcript[0].message,
                TurnTranscriptMessage::Cancelled
            ));
            assert!(reopened.entries().iter().any(is_stop));
        }
        assert!(
            mock.recorded_calls().is_empty(),
            "pre-start stop must not call the model"
        );
        server.shutdown().await;
    }
}

#[tokio::test]
async fn an_idle_stop_does_not_target_queued_or_future_work() {
    let (_inst, server, registry) = server_fixture().await;
    let (_conv, db) = registry.create_session(Some("idle-stop")).await.unwrap();
    let sid = db.root_id().to_string();
    server.shutdown().await;
    write_user_message(&db, &sid).await;
    let mut client = Session::new(ConversationId(sid), db).await;
    assert!(!client.request_stop("user").await.unwrap());
    assert!(
        !client
            .entries()
            .iter()
            .any(|e| e.entry_type == EntryType::Cancel)
    );
}

/// Real native shell wait, cancelled by a persisted frontend event. The
/// ready marker proves execution started; the delayed child marker detects
/// leaked descendants. No provider or production state is involved.
#[cfg(unix)]
#[tokio::test]
async fn a_user_stop_kills_shell_descendants_and_preserves_native_replay() {
    let (_inst, server, registry) = server_fixture().await;
    let (entry, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    server.tools.register(crate::tools::ShellExec);
    let directory = tempfile::tempdir().unwrap();
    let ready = directory.path().join("ready");
    let leaked = directory.path().join("leaked");
    let command = format!(
        "echo ready > '{}'; (sleep 2; echo leaked > '{}') & wait",
        ready.display(),
        leaked.display()
    );
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_tool_calls(vec![
        (
            "shell-1".into(),
            "shell".into(),
            serde_json::json!({"command": command}).to_string(),
        ),
        (
            "shell-2".into(),
            "shell".into(),
            serde_json::json!({"command": "echo should-not-run"}).to_string(),
        ),
    ]);
    mock.push_text("next turn reply");
    let (_conv, db) = registry.create_session(Some("stop-shell")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    let manager = crate::backends::BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    let (approval_tx, mut approval_rx) = mpsc::channel::<crate::bridge::ApprovalExchange>(8);
    let approver = tokio::spawn(async move {
        while let Some(exchange) = approval_rx.recv().await {
            let _ = exchange
                .decision_tx
                .send(crate::bridge::ApprovalDecision::Approve);
        }
    });
    server
        .register_session(&db, manager, Some("alpha".into()), Some(approval_tx))
        .await
        .unwrap();
    write_user_message(&db, &sid).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("shell must actually start before it is stopped");
    let started = std::time::Instant::now();
    let mut frontend = Session::new(ConversationId(sid.clone()), db.clone()).await;
    assert!(frontend.request_stop("user").await.unwrap());
    assert!(await_entries(&db, &sid, 1, is_stop).await);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "cancellation must beat the child command"
    );
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let attempts = session.attempts_for_test().await;
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0].status,
        crate::session::TurnAttemptStatus::Completed
    );
    let records = session
        .turn_transcript(&attempts[0].attempt_id)
        .await
        .unwrap();
    let cancelled: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.message {
            TurnTranscriptMessage::ToolResult {
                call_id,
                outcome: runtime::ToolResultOutcome::Cancelled,
                ..
            } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(cancelled, vec!["shell-1", "shell-2"]);
    let terminal = records.last().unwrap();
    assert_eq!(terminal.request_id, attempts[0].request_id);
    assert_eq!(terminal.message, TurnTranscriptMessage::Cancelled);
    let stopped = session
        .entries()
        .iter()
        .find(|entry| is_stop(entry))
        .unwrap();
    assert_eq!(
        stopped
            .metadata
            .as_ref()
            .unwrap()
            .turn_attempt_id
            .as_deref(),
        Some(attempts[0].attempt_id.as_str()),
        "completed model usage stays linked to the stopped attempt"
    );
    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
    assert!(!leaked.exists(), "a stopped shell descendant survived");
    assert_eq!(
        mock.recorded_calls().len(),
        1,
        "no model continuation after stop"
    );
    write_user_message(&db, &sid).await;
    assert!(await_entries(&db, &sid, 1, is_reply).await);
    let calls = mock.recorded_calls();
    let replayed: Vec<_> = calls[1]
        .messages
        .iter()
        .filter_map(|message| match message {
            runtime::RuntimeMessage::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        replayed,
        vec!["shell-1", "shell-2"],
        "cancelled native exchanges replay completely"
    );
    server.shutdown().await;
    approver.abort();
}

#[tokio::test]
async fn unknown_commands_and_outcomes_do_not_execute() {
    use crate::session::compatibility_tests::install_writer_rows;
    use crate::test_support::{MockBackend, MockHost};
    use serde_json::json;

    let host = Arc::new(MockHost::new());
    let (_instance, server, registry) = server_fixture_with_host(host.clone()).await;
    let (_conv, db) = registry
        .create_session(Some("reader-compatibility"))
        .await
        .unwrap();
    let sid = db.root_id().to_string();
    install_writer_rows(&db).await;
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let unknown = SessionCommandRequest {
        command_id: TurnRequestId::parse("future-command"),
        sender: "user".into(),
        created_at: Utc::now(),
        command: serde_json::from_value(
            json!({"FutureCommand":{"compact":true,"retry":"request-supported"}}),
        )
        .unwrap(),
    };
    session.submit_command(unknown.clone()).await.unwrap();
    let known_with_unknown_result = SessionCommandRequest {
        command_id: TurnRequestId::parse("future-result"),
        sender: "user".into(),
        created_at: Utc::now(),
        command: SessionCommand::Compact {
            source_snapshot: db.snapshot().await.unwrap(),
        },
    };
    session
        .submit_command(known_with_unknown_result.clone())
        .await
        .unwrap();
    let txn = db.new_transaction().await.unwrap();
    txn.get_store::<eidetica::store::Table<SessionCommandResult>>("session_command_results")
        .await
        .unwrap()
        .set(
            "future-result",
            SessionCommandResult {
                command_id: known_with_unknown_result.command_id.clone(),
                attempt_id: "future-attempt".into(),
                completed_at: Utc::now(),
                outcome: serde_json::from_value(
                    json!({"FutureOutcome":{"summary":"not a success"}}),
                )
                .unwrap(),
            },
        )
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let mock = Arc::new(MockBackend::new());
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("default".into()), None)
        .await
        .unwrap();
    assert!(server.process_session(&sid).await.unwrap().is_none());
    assert!(mock.recorded_calls().is_empty());
    assert_eq!(mock.simple_call_count(), 0);
    assert!(host.recorded_calls().is_empty());
    assert_eq!(
        session.attempts_for_test().await.len(),
        2,
        "unsupported records must not start attempts"
    );
    assert!(
        session
            .command_result(&unknown.command_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        server
            .process_session_command(
                &sid,
                Session::new(ConversationId(sid.clone()), db.clone()).await,
                unknown,
                None
            )
            .await
            .is_err()
    );
    assert_eq!(session.attempts_for_test().await.len(), 2);
    assert_eq!(
        session
            .context_entries()
            .await
            .unwrap()
            .iter()
            .filter(|entry| matches!(entry.entry_type, EntryType::Message))
            .map(|entry| entry.content.as_str())
            .collect::<Vec<_>>(),
        [
            "ordinary cancelled conversation",
            "ordinary supported conversation"
        ]
    );
    assert!(matches!(
        session
            .command_result(&known_with_unknown_result.command_id)
            .await
            .unwrap()
            .unwrap()
            .outcome,
        SessionCommandOutcome::Unknown { .. }
    ));
    server.shutdown().await;
}

/// An effectful same-batch tool must run only after the parent reacquires.
struct PermitProbe {
    semaphore: Arc<Semaphore>,
    calls: Arc<AtomicUsize>,
}

impl crate::tool::Tool for PermitProbe {
    fn descriptor(&self) -> crate::tool::ToolDescriptor {
        crate::tool::ToolDescriptor {
            name: "permit_probe".into(),
            description: "Check execution capacity".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }
    }

    fn execute<'a>(
        &'a self,
        _: serde_json::Value,
        _: &'a ToolContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>,
    > {
        Box::pin(async move {
            assert!(
                self.semaphore.available_permits() < MAX_CONCURRENT_LLM_CALLS,
                "effectful tool must hold execution capacity"
            );
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("capacity held".into())
        })
    }
}

/// A child held well past the former four-second claim TTL settles as the
/// sole execution, with no ownership writes while it runs, and its waiting
/// parent receives the result. Settlement needs no fresh claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sole_job_settles_after_former_claim_ttl_without_ownership_writes() {
    use crate::session::jobs::JobState;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("delayed-settlement.sock");
    let (owner, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("delayed-settlement", "test-password"),
    )
    .await
    .unwrap();
    let (agent_db, pubkey) = create_agent_db(
        &mut user,
        "default",
        &AgentDbConfig::default(),
        &AgentMeta {
            display_name: Some("default".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let agent = DbEntry {
        db_id: agent_db.id(),
        display_name: "default".into(),
        pubkey,
    };
    let (shutdown, service_task) = start_test_service(owner, &socket).await;
    // Delay an actual client-signed receipt transaction before the native
    // service persists it. All other frames remain real Eidetica operations;
    // no completion, authorization or storage result is fabricated.
    let proxy_socket = dir.path().join("delayed-receipt.sock");
    let listener = tokio::net::UnixListener::bind(&proxy_socket).unwrap();
    let delayed = Arc::new(AtomicUsize::new(0));
    let receipt_started = Arc::new(tokio::sync::Notify::new());
    let target = Arc::new(std::sync::Mutex::new(None::<String>));
    let proxy = ActivityHeartbeat(tokio::spawn({
        let target = target.clone();
        let delayed = delayed.clone();
        let receipt_started = receipt_started.clone();
        async move {
            use eidetica::service::protocol::{
                DatabaseOp, ServiceRequest, read_frame, write_frame,
            };
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (client, _) = accepted.unwrap();
                        let service = tokio::net::UnixStream::connect(&socket).await.unwrap();
                        let target = target.clone();
                        let delayed = delayed.clone();
                        let receipt_started = receipt_started.clone();
                        connections.spawn(async move {
                            let (mut from_client, mut to_client) = client.into_split();
                            let (mut from_service, mut to_service) = service.into_split();
                            let requests = async {
                                while let Some(frame) = read_frame::<_, serde_json::Value>(&mut from_client).await? {
                                    if let Ok(ServiceRequest::AuthenticatedDb(request)) = serde_json::from_value::<ServiceRequest>(frame.clone())
                                        && let DatabaseOp::SubmitSignedEntry { entry } = request.op
                                        && entry.in_subtree("job_result")
                                        && target.lock().unwrap().as_deref() == Some(request.root_id.to_string().as_str())
                                    {
                                        delayed.fetch_add(1, Ordering::SeqCst);
                                        receipt_started.notify_one();
                                        tokio::time::sleep(Duration::from_millis(4500)).await;
                                    }
                                    write_frame(&mut to_service, &frame).await?;
                                }
                                Ok::<_, eidetica::Error>(())
                            };
                            let responses = async {
                                tokio::io::copy(&mut from_service, &mut to_client).await?;
                                Ok::<_, eidetica::Error>(())
                            };
                            tokio::select! { result = requests => result, result = responses => result }
                        });
                    },
                    Some(result) = connections.join_next() => { result.unwrap().unwrap(); },
                }
            }
        }
    }));
    let settings = test_service_login(&proxy_socket, "delayed-settlement");
    let (executor, child_mock) = published_executor_with_mock(
        &settings,
        Arc::new(AgentRegistry::with_default_agent()),
        agent.clone(),
    )
    .await;
    let registry = executor.registry.clone();
    let client = client_server_fixture_from_registry(registry.clone()).await;
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let slot = crate::instance::ServerSlot::default();
    slot.set(executor.clone());
    executor.tools.register(crate::tools::JobWaitTool {
        server: slot.clone(),
    });
    let (sid, db) = registry
        .create_session(Some("delayed-parent"))
        .await
        .unwrap();
    registry
        .attach_agent_to_session(&sid.0, &agent)
        .await
        .unwrap();
    let child = registry
        .prepare_agent_job(&sid.0, "default", "slow child")
        .await
        .unwrap();
    let child_id = child.db.root_id().to_string();
    let child_db = child.db.clone();
    let child_gate = child_mock.block_next_call();
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_tool_calls([(
        "wait".into(),
        "job_wait".into(),
        serde_json::json!({"session_db_id": child_id, "timeout_seconds": 240}).to_string(),
    )]);
    mock.push_text("parent finished");
    let first = mock.block_next_call();
    let final_call = mock.block_next_call();
    executor
        .register_session(
            &db,
            crate::backends::BackendManager::with_mock(mock.clone(), secrets.clone()),
            None,
            None,
        )
        .await
        .unwrap();
    registry.publish_agent_job(child).await.unwrap();
    Session::new(sid.clone(), db)
        .await
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "observe child".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), first.wait_started())
        .await
        .expect("parent starts");
    first.release();
    tokio::time::timeout(Duration::from_secs(30), child_gate.wait_started())
        .await
        .expect("child starts");
    *target.lock().unwrap() = Some(child_id.clone());
    let held_tips = child_db.snapshot().await.unwrap();
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert_eq!(
        child_db.snapshot().await.unwrap(),
        held_tips,
        "no ownership/renewal writes while a running job waits on storage"
    );
    let participants = crate::session::execution::participants(&child_db)
        .await
        .unwrap();
    assert_eq!(participants.len(), 1);
    assert_eq!(
        crate::session::execution::ordered_starts(&child_db)
            .await
            .unwrap()
            .len(),
        1
    );
    let settlement_started = std::time::Instant::now();
    child_gate.release();
    tokio::time::timeout(Duration::from_secs(15), receipt_started.notified())
        .await
        .expect("the real receipt transaction reaches delayed native storage");
    tokio::time::timeout(Duration::from_secs(60), final_call.wait_started())
        .await
        .expect("parent continues after the child settles");
    assert!(settlement_started.elapsed() >= Duration::from_millis(4500));
    assert_eq!(
        delayed.load(Ordering::SeqCst),
        1,
        "one real terminal transaction, never resubmitted"
    );
    assert_eq!(
        client.job_status(&child_id).await.unwrap().state,
        JobState::Succeeded {
            text: Some("finished".into())
        }
    );
    let receipt = crate::session::jobs::read_job_result(&child_db)
        .await
        .unwrap()
        .unwrap();
    let branch = crate::session::execution::ordered_starts(&child_db)
        .await
        .unwrap()
        .remove(0)
        .start
        .id;
    assert_eq!(receipt.execution_id.as_deref(), Some(branch.as_str()));
    let calls = mock.recorded_calls();
    assert!(calls[1].messages.iter().any(|message| matches!(message,
        crate::runtime::RuntimeMessage::ToolResult { call_id, content }
            if call_id == "wait" && content.contains("finished"))));
    final_call.release();
    executor.shutdown().await;
    client.shutdown().await;
    let _ = shutdown.send(());
    let _ = service_task.await;
    drop(proxy);
}

/// A later competing branch of a running job does not stop it: the earlier
/// branch is told once, at its next model boundary, and delivers normally.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn running_job_branch_gets_one_parallel_notice_and_still_delivers() {
    use crate::session::jobs::JobState;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("parallel-notice.sock");
    let (owner, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("parallel-notice", "test-password"),
    )
    .await
    .unwrap();
    let (agent_db, pubkey) = create_agent_db(
        &mut user,
        "default",
        &AgentDbConfig::default(),
        &AgentMeta {
            display_name: Some("default".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let agent = DbEntry {
        db_id: agent_db.id(),
        display_name: "default".into(),
        pubkey,
    };
    let (shutdown, service_task) = start_test_service(owner, &socket).await;
    let settings = test_service_login(&socket, "parallel-notice");
    // The child makes one tool call, so its second model request is a safe
    // non-closing boundary after the rival branch appears.
    let child_mock = Arc::new(crate::test_support::MockBackend::new());
    child_mock.push_tool_calls([("probe".into(), "missing_tool".into(), "{}".into())]);
    child_mock.push_text("finished");
    let (executor, child_mock) = published_executor_using_mock(
        &settings,
        Arc::new(AgentRegistry::with_default_agent()),
        agent.clone(),
        child_mock,
    )
    .await;
    let registry = executor.registry.clone();
    let client = client_server_fixture_from_registry(registry.clone()).await;
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let slot = crate::instance::ServerSlot::default();
    slot.set(executor.clone());
    executor.tools.register(crate::tools::JobWaitTool {
        server: slot.clone(),
    });
    let (sid, db) = registry
        .create_session(Some("notice-parent"))
        .await
        .unwrap();
    registry
        .attach_agent_to_session(&sid.0, &agent)
        .await
        .unwrap();
    let child = registry
        .prepare_agent_job(&sid.0, "default", "slow child")
        .await
        .unwrap();
    let child_id = child.db.root_id().to_string();
    let child_db = child.db.clone();
    let child_gate = child_mock.block_next_call();
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_tool_calls([(
        "wait".into(),
        "job_wait".into(),
        serde_json::json!({"session_db_id": child_id, "timeout_seconds": 240}).to_string(),
    )]);
    mock.push_text("parent finished");
    let first = mock.block_next_call();
    let final_call = mock.block_next_call();
    executor
        .register_session(
            &db,
            crate::backends::BackendManager::with_mock(mock.clone(), secrets.clone()),
            None,
            None,
        )
        .await
        .unwrap();
    registry.publish_agent_job(child).await.unwrap();
    Session::new(sid.clone(), db)
        .await
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "observe child".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), first.wait_started())
        .await
        .expect("parent starts");
    first.release();
    tokio::time::timeout(Duration::from_secs(30), child_gate.wait_started())
        .await
        .expect("child starts");
    let rival = crate::session::execution::test_compete(&child_db)
        .await
        .unwrap();
    child_gate.release();
    tokio::time::timeout(Duration::from_secs(60), final_call.wait_started())
        .await
        .expect("parent continues after the child settles");
    assert_eq!(
        client.job_status(&child_id).await.unwrap().state,
        JobState::Succeeded {
            text: Some("finished".into())
        }
    );
    let receipt = crate::session::jobs::read_job_result(&child_db)
        .await
        .unwrap()
        .unwrap();
    let branch = crate::session::execution::ordered_starts(&child_db)
        .await
        .unwrap()
        .remove(0)
        .start
        .id;
    assert_eq!(receipt.execution_id.as_deref(), Some(branch.as_str()));
    let child_calls = child_mock.recorded_calls();
    let notices: Vec<_> = child_calls
        .iter()
        .flat_map(|call| call.messages.iter())
        .filter(|message| matches!(message,
            crate::runtime::RuntimeMessage::User(text) if text.starts_with("Parallel execution evidence")))
        .collect();
    assert_eq!(notices.len(), 1, "one bounded notice, never repeated");
    assert!(
        matches!(notices[0], crate::runtime::RuntimeMessage::User(text)
        if text.contains(&rival) && text.contains("other-executor") && text.contains("job_status"))
    );
    assert!(
        crate::session::execution::yields(&child_db)
            .await
            .unwrap()
            .is_empty(),
        "the earlier branch keeps running"
    );
    assert!(
        client
            .job_execution_transcript(&child_id, &rival, "", 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !client
            .job_execution_transcript(&child_id, &branch, "finished", 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let (_outside_instance, outsider, _) = server_fixture().await;
    assert!(
        outsider
            .job_execution_transcript(&child_id, &branch, "", 0, 10)
            .await
            .is_err(),
        "knowing the branch handle is not DB authorization"
    );
    assert!(
        client
            .job_execution_transcript(&child_id, "absent", "", 0, 10)
            .await
            .is_err()
    );
    outsider.shutdown().await;
    let calls = mock.recorded_calls();
    assert!(calls[1].messages.iter().any(|message| matches!(message,
        crate::runtime::RuntimeMessage::ToolResult { call_id, content }
            if call_id == "wait" && content.contains("finished"))));
    final_call.release();
    executor.shutdown().await;
    client.shutdown().await;
    let _ = shutdown.send(());
    let _ = service_task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ten_job_wait_parents_yield_capacity_and_reacquire_before_continuing() {
    use crate::session::jobs::JobState;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wait-capacity.sock");
    let (owner, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("wait-capacity", "test-password"),
    )
    .await
    .unwrap();
    let (agent_db, pubkey) = create_agent_db(
        &mut user,
        "default",
        &AgentDbConfig::default(),
        &AgentMeta {
            display_name: Some("default".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let agent = DbEntry {
        db_id: agent_db.id(),
        display_name: "default".into(),
        pubkey,
    };
    let (shutdown, service_task) = start_test_service(owner, &socket).await;
    let settings = test_service_login(&socket, "wait-capacity");
    let (executor, child_mock) = published_executor_with_mock(
        &settings,
        Arc::new(AgentRegistry::with_default_agent()),
        agent.clone(),
    )
    .await;
    let registry = executor.registry.clone();
    let client = client_server_fixture_from_registry(registry.clone()).await;
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let slot = crate::instance::ServerSlot::default();
    slot.set(executor.clone());
    executor.tools.register(crate::tools::JobWaitTool {
        server: slot.clone(),
    });
    let probe_calls = Arc::new(AtomicUsize::new(0));
    executor.tools.register(PermitProbe {
        semaphore: executor.semaphore.clone(),
        calls: probe_calls.clone(),
    });
    let mut parents = Vec::new();
    let mut children = Vec::new();
    let mut child_gates = Vec::new();
    for n in 0..MAX_CONCURRENT_LLM_CALLS {
        let (sid, db) = registry.create_session(Some("wait-parent")).await.unwrap();
        registry
            .attach_agent_to_session(&sid.0, &agent)
            .await
            .unwrap();
        let child = registry
            .prepare_agent_job(&sid.0, "default", &format!("child-{n}"))
            .await
            .unwrap();
        let child_id = child.db.root_id().to_string();
        children.push((child_id.clone(), child));
        if n > 0 {
            child_mock.push_text("finished");
        }
        child_gates.push(child_mock.block_next_call());
        let mock = Arc::new(crate::test_support::MockBackend::new());
        mock.push_tool_calls([
            (
                format!("wait-{n}"),
                "job_wait".into(),
                serde_json::json!({
                    "session_db_id": child_id, "timeout_seconds": 240,
                })
                .to_string(),
            ),
            (format!("probe-{n}"), "permit_probe".into(), "{}".into()),
        ]);
        mock.push_text("parent finished");
        let first = mock.block_next_call();
        let final_call = mock.block_next_call();
        executor
            .register_session(
                &db,
                crate::backends::BackendManager::with_mock(mock.clone(), secrets.clone()),
                None,
                None,
            )
            .await
            .unwrap();
        Session::new(sid.clone(), db)
            .await
            .add_entry(SessionEntry {
                sender: "user".into(),
                content: "observe child".into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Directive,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), first.wait_started())
            .await
            .unwrap();
        parents.push((sid, mock, first, final_call));
    }
    assert_eq!(executor.semaphore.available_permits(), 0);
    for (_, child) in &children {
        // Publish below by value; here the prepared DBs remain inert.
        assert!(
            crate::session::jobs::read_accepted_job(&child.db)
                .await
                .unwrap()
                .is_none()
        );
    }
    let mut child_ids = Vec::new();
    for (id, child) in children {
        registry.publish_agent_job(child).await.unwrap();
        child_ids.push(id);
    }
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let processing = executor.processing.lock().await.clone();
            if child_ids.iter().all(|id| processing.contains(id)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("children must queue before parents yield");
    for id in &child_ids {
        assert_eq!(client.job_status(id).await.unwrap().state, JobState::Queued);
    }
    assert!(child_mock.recorded_calls().is_empty());
    for (_, _, first, _) in &parents {
        first.release();
    }
    let children_started = tokio::time::timeout(Duration::from_secs(120), async {
        for gate in &child_gates {
            gate.wait_started().await;
        }
    })
    .await;
    assert!(
        children_started.is_ok(),
        "ten observing parents must not starve their children: permits={}, child calls={}, probe calls={}, parent calls={:?}",
        executor.semaphore.available_permits(),
        child_mock.recorded_calls().len(),
        probe_calls.load(Ordering::SeqCst),
        parents
            .iter()
            .map(|(_, mock, _, _)| mock.recorded_calls().len())
            .collect::<Vec<_>>()
    );
    assert_eq!(child_mock.recorded_calls().len(), MAX_CONCURRENT_LLM_CALLS);
    assert_eq!(executor.semaphore.available_permits(), 0);
    assert_eq!(probe_calls.load(Ordering::SeqCst), 0);
    for gate in &child_gates {
        gate.release();
    }
    tokio::time::timeout(Duration::from_secs(120), async {
        for (_, _, _, final_call) in &parents {
            final_call.wait_started().await;
        }
    })
    .await
    .expect("parents must reacquire before the next model call");
    assert_eq!(
        executor.semaphore.available_permits(),
        0,
        "ten resumed parent models must each own capacity"
    );
    assert_eq!(probe_calls.load(Ordering::SeqCst), MAX_CONCURRENT_LLM_CALLS);
    for id in &child_ids {
        assert_eq!(
            client.job_status(id).await.unwrap().state,
            JobState::Succeeded {
                text: Some("finished".into())
            }
        );
    }
    // Even after observation, ten resumed model calls exclude an eleventh
    // job. It must remain queued without a Started attempt.
    child_mock.push_text("extra finished");
    let extra = client
        .submit_agent_job(&parents[0].0.0, "default", "extra")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(120), async {
        while !executor.processing.lock().await.contains(&extra) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        client.job_status(&extra).await.unwrap().state,
        JobState::Queued
    );
    assert_eq!(child_mock.recorded_calls().len(), MAX_CONCURRENT_LLM_CALLS);
    let (_, extra_db) = registry.open_session(&extra).await.unwrap();
    assert!(
        extra_db
            .new_transaction()
            .await
            .unwrap()
            .get_store::<eidetica::store::Table<TurnAttempt>>("turn_attempts")
            .await
            .unwrap()
            .search(|_| true)
            .await
            .unwrap()
            .is_empty()
    );
    for (_, mock, _, final_call) in &parents {
        let calls = mock.recorded_calls();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].messages.iter().any(|msg| matches!(msg,
            runtime::RuntimeMessage::ToolResult { content, .. } if content.contains("Succeeded"))));
        final_call.release();
    }
    tokio::time::timeout(Duration::from_secs(120), async {
        while executor.semaphore.available_permits() != MAX_CONCURRENT_LLM_CALLS {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("all permits must return after parents complete");
    assert_eq!(
        client
            .wait_job(&extra, Duration::from_secs(10))
            .await
            .unwrap()
            .state,
        JobState::Succeeded {
            text: Some("extra finished".into())
        }
    );
    executor.shutdown().await;
    slot.clear();
    client.shutdown().await;
    drop(shutdown);
    service_task.await.unwrap().unwrap();
}

struct StoppableWait {
    entered: Arc<tokio::sync::Notify>,
    finish: Arc<tokio::sync::Notify>,
}

impl crate::tool::Tool for StoppableWait {
    fn descriptor(&self) -> crate::tool::ToolDescriptor {
        crate::tool::ToolDescriptor {
            name: "job_wait".into(),
            description: "test observation".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }
    }

    fn execute<'a>(
        &'a self,
        _: serde_json::Value,
        _: &'a ToolContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.entered.notify_one();
            self.finish.notified().await;
            Ok("observed".into())
        })
    }
}

#[tokio::test]
async fn job_wait_executor_shutdown_and_observed_yield_stop_observation_or_reacquisition() {
    use std::time::Duration;
    for claim_loss in [false, true] {
        for reacquiring in [false, true] {
            let (_instance, server, registry) = server_fixture().await;
            let (sid, db) = registry
                .create_session(Some("stoppable-wait"))
                .await
                .unwrap();
            server.extensions.record_active(&db).await.unwrap();
            let entered = Arc::new(tokio::sync::Notify::new());
            let finish = Arc::new(tokio::sync::Notify::new());
            server.tools.register(StoppableWait {
                entered: entered.clone(),
                finish: finish.clone(),
            });
            let effects = Arc::new(AtomicUsize::new(0));
            server.tools.register(PermitProbe {
                semaphore: server.semaphore.clone(),
                calls: effects.clone(),
            });
            let mock = Arc::new(crate::test_support::MockBackend::new());
            mock.push_tool_calls([
                ("wait".into(), "job_wait".into(), "{}".into()),
                ("effect".into(), "permit_probe".into(), "{}".into()),
            ]);
            mock.push_text("must not continue");
            let backend = crate::backends::BackendManager::with_mock(
                mock.clone(),
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            );
            crate::session::execution::activate_fresh(&db)
                .await
                .unwrap();
            let mut session = Session::new(sid.clone(), db.clone()).await;
            let request_id = session
                .add_entry(SessionEntry {
                    sender: "user".into(),
                    content: "observe".into(),
                    timestamp: Utc::now(),
                    entry_type: EntryType::Directive,
                    metadata: None,
                    routing: None,
                })
                .await
                .unwrap();
            let attempt = session
                .start_turn_attempt(request_id.clone())
                .await
                .unwrap();
            server
                .live_attempts
                .lock()
                .await
                .insert(attempt.attempt_id.clone());
            server.processing.lock().await.insert(sid.0.clone());
            let token = claim_loss.then(|| "owner".to_string());
            let (completion_tx, mut completion_rx) = mpsc::channel(1);
            let permit = server.semaphore.clone().acquire_owned().await.unwrap();
            server
                .spawn_agent_task(
                    sid.0.clone(),
                    session,
                    server.agents.default_agent().unwrap(),
                    None,
                    backend,
                    attempt.clone(),
                    SpawnContext {
                        worker_prompt: None,
                        worker_model: None,
                        worker_role_suffix: None,
                        // Identity only: without job authority no queue
                        // projection is reconciled.
                        job_projection: claim_loss
                            .then(|| (db.clone(), "agent".to_string(), "peer".to_string())),
                        job_retry: None,
                        job_incarnation: token,
                        job_authority: None,
                        call_depth: 0,
                        max_call_depth: 10,
                        parent_tools: None,
                        completion_tx: Some(completion_tx),
                        processing: server.processing.clone(),
                        turns: server.turns.clone(),
                    },
                    Some(permit),
                    None,
                )
                .await;
            tokio::time::timeout(Duration::from_secs(5), entered.notified())
                .await
                .unwrap();
            let all = tokio::time::timeout(
                Duration::from_secs(5),
                server
                    .semaphore
                    .clone()
                    .acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32),
            )
            .await
            .expect("observer must release capacity")
            .unwrap();
            if reacquiring {
                finish.notify_one();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(mock.recorded_calls().len(), 1);
            assert_eq!(effects.load(Ordering::SeqCst), 0);
            if claim_loss {
                let successor = crate::session::execution::test_supersede(&db)
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(5), completion_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let yields = crate::session::execution::yields(&db).await.unwrap();
                assert_eq!(yields.len(), 1);
                assert_eq!(yields[0].earlier_execution, successor);
                assert!(
                    !server
                        .live_attempts
                        .lock()
                        .await
                        .contains(&attempt.attempt_id)
                );
            }
            tokio::time::timeout(Duration::from_secs(5), server.shutdown())
                .await
                .unwrap();
            drop(all);
            assert_eq!(
                server.semaphore.available_permits(),
                MAX_CONCURRENT_LLM_CALLS
            );
            assert_eq!(
                mock.recorded_calls().len(),
                1,
                "stopped wait cannot reach a new model call"
            );
            assert_eq!(
                effects.load(Ordering::SeqCst),
                0,
                "stopped wait cannot reach a same-batch effect"
            );
            assert!(
                matches!(
                    Session::new(sid, db)
                        .await
                        .turn_request(&request_id, |_| false, &Default::default())
                        .await
                        .unwrap()
                        .unwrap()
                        .state,
                    TurnRequestState::Interrupted { .. }
                ),
                "stopped parent must not settle or auto-replay"
            );
        }
    }
}

#[tokio::test]
async fn durable_context_server_commits_before_dispatch_and_preserves_native_exchanges() {
    use crate::extension::{
        Extension, ExtensionInstance, HookKind, ScopeCtx,
        caps::{CapFuture, CapabilityKind},
        durable_context::*,
        manifest::ExtensionManifest,
    };
    use crate::test_support::MockBackend;
    use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
    use serde_json::{Value, json};
    use std::pin::Pin;
    struct Contribution;
    impl DurableContextContributor for Contribution {
        fn contribute<'a>(
            &'a self,
            call: &'a DurableContextCall<'a>,
        ) -> CapFuture<'a, ContextContribution> {
            Box::pin(async move {
                Ok(ContextContribution {
                    messages: vec![format!("SERVER-DURABLE:{}", call.request_id.as_str())],
                    state: Some(json!({"committed": true})),
                })
            })
        }
    }
    struct Ext;
    impl Extension for Ext {
        fn name(&self) -> &'static str {
            "durable-test"
        }
        fn supported_hooks(&self) -> &[HookKind] {
            &[]
        }
        fn manifest(&self) -> ExtensionManifest {
            ExtensionManifest {
                name: self.name().into(),
                extension_ref: crate::extension::ExtensionRef::builtin(self.name()),
                supported_hooks: vec![],
                required_capabilities: vec![],
                requested_capabilities: vec![],
                provides_capabilities: vec![CapabilityKind::DurableContext],
            }
        }
        fn instantiate<'a>(
            &'a self,
            _: ScopeCtx<'a>,
        ) -> crate::extension::instance::InstantiateFuture<'a> {
            struct Inst(ExtensionManifest);
            impl ExtensionInstance for Inst {
                fn manifest(&self) -> &ExtensionManifest {
                    &self.0
                }
                fn durable_context_contributor(
                    &self,
                ) -> Option<Arc<dyn DurableContextContributor>> {
                    Some(Arc::new(Contribution))
                }
            }
            Box::pin(
                async move { Ok(Arc::new(Inst(self.manifest())) as Arc<dyn ExtensionInstance>) },
            )
        }
    }
    struct Search;
    impl Tool for Search {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "search".into(),
                description: "inert test".into(),
                parameters: json!({"type":"object"}),
            }
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a ToolContext,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + 'a>>
        {
            Box::pin(async { Ok("ORIGINAL TOOL BODY".into()) })
        }
    }
    let (_peer_instance, peer_registry) = crate::test_support::fresh_session_registry().await;
    let mut hub = crate::extension::ExtensionHub::new();
    hub.set_context_strategy_grant(&Default::default()).unwrap();
    hub.set_peer_handles(Arc::new(crate::extension::PeerHandles {
        registry: peer_registry,
        agent_index: HostedIndex::empty("agent"),
        memory_bank_index: HostedIndex::empty("bank"),
        skill_bank_index: HostedIndex::empty("skill_bank"),
        embedder: None,
        secrets: None,
        server_slot: Default::default(),
        mcp_registry: Arc::new(crate::mcp::McpRegistry::new()),
        agent_state_allowlist: Default::default(),
        tool_registry: Arc::new(ToolRegistry::new()),
    }));
    hub.set_durable_context_grants(&[DurableContextGrant {
        extension: "durable-test".into(),
        required: true,
    }])
    .unwrap();
    hub.install_all(vec![
        Arc::new(crate::extensions::context::BaselineContext),
        Arc::new(Ext),
    ])
    .await
    .unwrap();
    let hub = Arc::new(hub);
    let (_instance, server, registry) = server_fixture_with_host_and_hub(
        Arc::new(crate::tool_host::NativeToolHost::new()),
        hub.clone(),
    )
    .await;
    server.tools.register(Search);
    let (agent, _) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_, db) = registry.create_session(Some("durable-test")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &agent)
        .await
        .unwrap();
    hub.record_active(&db).await.unwrap();
    let first = write_user_message_with_content(&db, &sid, "first request").await;
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls(vec![("call-id".into(), "search".into(), "{}".into())]);
    mock.push_text("first reply");
    mock.push_text("second reply");
    let gate = mock.block_next_call();
    server
        .register_session(
            &db,
            BackendManager::with_mock(
                mock.clone(),
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            ),
            Some("alpha".into()),
            None,
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.wait_started())
        .await
        .unwrap();
    let s = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let at_dispatch = s
        .context_view_at(db.snapshot().await.unwrap())
        .await
        .unwrap();
    assert_eq!(
        at_dispatch.contributions.len(),
        1,
        "model called before durable commit"
    );
    assert_eq!(at_dispatch.contributions[0].identity.request_id, first);
    gate.release();
    await_call_count(&mock, 2).await;
    await_no_processing(&server, &sid).await;
    let s = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let attempt = s
        .attempts_for_test()
        .await
        .into_iter()
        .find(|a| a.request_id == first)
        .unwrap();
    let originals =
        serde_json::to_vec(&s.turn_transcript(&attempt.attempt_id).await.unwrap()).unwrap();
    write_user_message_with_content(&db, &sid, "second request").await;
    await_call_count(&mock, 3).await;
    await_no_processing(&server, &sid).await;
    let s = Session::new(ConversationId(sid.clone()), db.clone()).await;
    assert_eq!(
        serde_json::to_vec(&s.turn_transcript(&attempt.attempt_id).await.unwrap()).unwrap(),
        originals
    );
    let calls = mock.recorded_calls();
    assert!(calls.iter().all(|call| call.messages.iter().any(
        |m| matches!(m, crate::runtime::RuntimeMessage::User(t) if t.contains("SERVER-DURABLE:"))
    )));
    for call in &calls[1..] {
        let exchange: Vec<_> = call
            .messages
            .iter()
            .filter(|m| {
                matches!(
                    m,
                    crate::runtime::RuntimeMessage::AssistantToolCalls { .. }
                        | crate::runtime::RuntimeMessage::ToolResult { .. }
                )
            })
            .collect();
        assert_eq!(exchange.len(), 2);
        assert!(
            matches!(exchange[0], crate::runtime::RuntimeMessage::AssistantToolCalls { tool_calls, .. } if tool_calls[0].id == "call-id")
        );
        assert!(
            matches!(exchange[1], crate::runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == "call-id" && content.contains("ORIGINAL TOOL BODY"))
        );
    }
    assert_eq!(
        s.context_view_at(db.snapshot().await.unwrap())
            .await
            .unwrap()
            .contributions
            .len(),
        2,
        "logical rounds duplicated contributions"
    );
}

#[tokio::test]
async fn required_context_strategy_refuses_and_recovers_on_the_executor() {
    use crate::commands::{CommandContext, CommandOutcome, Parsed, dispatch, parse};
    use crate::session::TurnAttemptStatus;

    let (_instance, server, registry) = server_fixture().await;
    let (agent, _adb) = seed_agent(&server, &registry, "alpha").await;
    register_alpha_agent_runtime(&server);
    let (_, db) = registry
        .create_session(Some("required-context"))
        .await
        .unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &agent)
        .await
        .unwrap();
    server.extensions.record_active(&db).await.unwrap();
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_text("recovered reply");
    let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
    let backend = BackendManager::with_mock(mock.clone(), secrets.clone());
    let command_context = CommandContext {
        server: &server,
        secrets: &secrets,
        backend: &backend,
        session_db_id: &sid,
        session_db: &db,
        current_agent: "alpha",
        session_name: None,
    };
    let Parsed::Command(remove) = parse("/extensions remove baseline_context") else {
        panic!("remove command");
    };
    assert!(
        matches!(dispatch(remove, &command_context).await, CommandOutcome::Text(text) if text.contains("Deactivated"))
    );
    let refused = write_user_message_with_content(&db, &sid, "refused input").await;
    server
        .register_session(
            &db,
            BackendManager::with_mock(
                mock.clone(),
                crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
            ),
            Some("alpha".into()),
            None,
        )
        .await
        .unwrap();
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if session.attempts_for_test().await.iter().any(|attempt| {
                attempt.request_id == refused && attempt.status == TurnAttemptStatus::Completed
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("context refusal was not recorded");
    await_no_processing(&server, &sid).await;
    assert!(mock.recorded_calls().is_empty());
    let reloaded = Session::new(ConversationId(sid.clone()), db.clone()).await;
    assert!(reloaded.entries().iter().any(|entry| {
        entry.entry_type == EntryType::Error
            && entry
                .content
                .contains("required context strategy 'baseline_context' is unavailable or inactive")
    }));
    assert!(server.interrupted_turns(&sid).await.unwrap().is_empty());

    let Parsed::Command(add) = parse("/extensions add baseline_context") else {
        panic!("add command");
    };
    assert!(
        matches!(dispatch(add, &command_context).await, CommandOutcome::Text(text) if text.contains("Activated"))
    );
    write_user_message_with_content(&db, &sid, "new input after recovery").await;
    await_call_count(&mock, 1).await;
    await_no_processing(&server, &sid).await;
    let calls = mock.recorded_calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].messages.iter().any(|message| matches!(message,
        crate::runtime::RuntimeMessage::User(text) if text == "new input after recovery"
    )));
    server.shutdown().await;
}

#[path = "wait_resume_tests.rs"]
mod wait_resume;
#[path = "worker_capacity_tests.rs"]
mod worker_capacity_tests;
#[path = "worker_model_tests.rs"]
mod worker_model_tests;

#[tokio::test]
async fn chat_steering_same_attempt_fifo_promotes_before_response_and_replays() {
    use crate::runtime::RuntimeMessage;
    use crate::session::steering::{JobInputRequest, JobInputState};
    let (_instance, server, registry) = server_fixture().await;
    let (sid, db) = registry.create_session(Some("tui")).await.unwrap();
    let mock = Arc::new(crate::test_support::MockBackend::new().with_supports_tools(false));
    mock.push_text("provisional");
    mock.push_text("continued");
    mock.push_text("later reply");
    let first = mock.block_next_call();
    let next = mock.block_next_call();
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("agent".into()), None)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid.0, "original").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), first.wait_started())
        .await
        .unwrap();
    let attempt = Session::active_turn_attempts(&db)
        .await
        .unwrap()
        .pop()
        .unwrap();
    // Reverse UUID order deliberately: commit/publication order is FIFO.
    for (id, text) in [
        ("ffffffff-ffff-4fff-8fff-ffffffffffff", "first steer"),
        ("00000000-0000-4000-8000-000000000000", "second steer"),
    ] {
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<eidetica::store::Table<JobInputRequest>>("job_inputs")
            .await
            .unwrap()
            .set(
                id,
                JobInputRequest {
                    id: id.into(),
                    attempt_id: attempt.clone(),
                    text: text.into(),
                },
            )
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }
    assert_eq!(mock.recorded_calls().len(), 1);
    first.release();
    tokio::time::timeout(std::time::Duration::from_secs(5), next.wait_started())
        .await
        .expect("busy Chat must continue the SAME attempt, not finish or queue a turn");
    let calls = mock.recorded_calls();
    assert!(
        !calls[0]
            .messages
            .iter()
            .any(|m| matches!(m, RuntimeMessage::User(t) if t.contains("steer")))
    );
    assert_eq!(
        &calls[1].messages[calls[1].messages.len() - 3..],
        &[
            RuntimeMessage::Assistant("provisional".into()),
            RuntimeMessage::User("first steer".into()),
            RuntimeMessage::User("second steer".into())
        ]
    );
    let observed = Session::new(sid.clone(), db.clone()).await;
    let visible: Vec<_> = observed
        .entries()
        .iter()
        .filter(|e| ["provisional", "first steer", "second steer"].contains(&e.content.as_str()))
        .map(|e| e.content.as_str())
        .collect();
    assert_eq!(
        visible,
        ["provisional", "first steer", "second steer"],
        "promotion must precede next response"
    );
    let txn = db.new_transaction().await.unwrap();
    let receipts = txn
        .get_store::<eidetica::store::Table<JobInputState>>("job_input_receipts")
        .await
        .unwrap()
        .search(|_| true)
        .await
        .unwrap();
    assert!(
        receipts
            .iter()
            .all(|(_, s)| matches!(s, JobInputState::Dispatching { model_sequence: 1 }))
    );
    next.release();
    await_no_processing(&server, &sid.0).await;
    let reopened = Session::new(sid.clone(), db.clone()).await;
    assert_eq!(
        reopened.attempts_for_test().await.len(),
        1,
        "one completed attempt, no extra turn"
    );
    write_user_message_with_content(&db, &sid.0, "later question").await;
    await_call_count(&mock, 3).await;
    await_no_processing(&server, &sid.0).await;
    let later = &mock.recorded_calls()[2].messages;
    for text in ["provisional", "first steer", "second steer"] {
        assert_eq!(later.iter().filter(|m| matches!(m, RuntimeMessage::User(t) | RuntimeMessage::Assistant(t) if t == text)).count(), 1, "reopened context must retain {text} once: {later:?}");
    }
    assert_eq!(mock.recorded_calls().len(), 3);
    server.shutdown().await;
}

#[tokio::test]
async fn steering_boundary_uses_publication_fifo_not_uuid_order() {
    use crate::session::steering::JobInputRequest;
    let (_instance, _server, registry) = server_fixture().await;
    let (_, db) = registry.create_session(Some("tui")).await.unwrap();
    for (id, text) in [
        ("ffffffff-ffff-4fff-8fff-ffffffffffff", "first"),
        ("00000000-0000-4000-8000-000000000000", "second"),
    ] {
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<eidetica::store::Table<JobInputRequest>>("job_inputs")
            .await
            .unwrap()
            .set(
                id,
                JobInputRequest {
                    id: id.into(),
                    attempt_id: "attempt".into(),
                    text: text.into(),
                },
            )
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }
    assert_eq!(
        crate::session::steering::input_boundary(&db, "attempt", 1, false)
            .await
            .unwrap(),
        ["first", "second"]
    );
}

struct SteeringEffect {
    calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
impl crate::tool::Tool for SteeringEffect {
    fn descriptor(&self) -> crate::tool::ToolDescriptor {
        crate::tool::ToolDescriptor {
            name: "steering_effect".into(),
            description: "offline counted effect".into(),
            parameters: serde_json::json!({"type":"object","properties":{}}),
        }
    }
    fn execute<'a>(
        &'a self,
        _: serde_json::Value,
        _: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            if index == 0 {
                self.started.notify_one();
                self.release.notified().await;
            }
            Ok(format!("effect {index}"))
        })
    }
}

#[tokio::test]
async fn chat_steering_blocked_full_batch_preserves_pairing_effects_and_prefix() {
    use crate::{
        runtime::{LLMResponse, RuntimeMessage, ToolCallRequest},
        session::steering::JobInputRequest,
    };
    let (_instance, server, registry) = server_fixture().await;
    let effects = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    server.tools.register(SteeringEffect {
        calls: effects.clone(),
        started: started.clone(),
        release: release.clone(),
    });
    let (sid, db) = registry.create_session(Some("tui")).await.unwrap();
    let mock = Arc::new(crate::test_support::MockBackend::new());
    mock.push_response(Ok(LLMResponse::ToolCalls {
        content: Some("tool plan".into()),
        tool_calls: ["a", "b"]
            .into_iter()
            .map(|id| ToolCallRequest {
                id: id.into(),
                name: "steering_effect".into(),
                arguments: "{}".into(),
            })
            .collect(),
        provider_extra: Default::default(),
        metadata: None,
    }));
    mock.push_text("batch complete");
    let model_gate = mock.block_next_call();
    let next_gate = mock.block_next_call();
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("agent".into()), None)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid.0, "original task").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), model_gate.wait_started())
        .await
        .unwrap();
    let session = Session::new(sid.clone(), db.clone()).await;
    let attempt = Session::steering_attempts(&db)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let first = JobInputRequest {
        id: "ffffffff-ffff-4fff-8fff-ffffffffffff".into(),
        attempt_id: attempt.clone(),
        text: "during model".into(),
    };
    session.submit_turn_input(first.clone()).await.unwrap();
    session.submit_turn_input(first).await.unwrap();
    model_gate.release();
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let second = JobInputRequest {
        id: "00000000-0000-4000-8000-000000000000".into(),
        attempt_id: attempt,
        text: "during tools".into(),
    };
    session.submit_turn_input(second).await.unwrap();
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(mock.recorded_calls().len(), 1, "no call between tools");
    assert!(
        session
            .turn_inputs()
            .await
            .unwrap()
            .iter()
            .all(|i| !i.incorporated)
    );
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), next_gate.wait_started())
        .await
        .unwrap();
    assert_eq!(
        effects.load(Ordering::SeqCst),
        2,
        "full batch executes exactly once"
    );
    let calls = mock.recorded_calls();
    assert_eq!(calls[0].tools, calls[1].tools);
    assert_eq!(calls[0].cache, calls[1].cache);
    assert_eq!(
        calls[0].messages[0], calls[1].messages[0],
        "stable prompt prefix"
    );
    let end = &calls[1].messages[calls[1].messages.len() - 5..];
    assert!(
        matches!(&end[0], RuntimeMessage::AssistantToolCalls {content: Some(t), tool_calls, ..} if t == "tool plan" && tool_calls.len() == 2)
    );
    assert!(matches!(&end[1], RuntimeMessage::ToolResult {call_id, ..} if call_id == "a"));
    assert!(matches!(&end[2], RuntimeMessage::ToolResult {call_id, ..} if call_id == "b"));
    assert_eq!(
        &end[3..],
        &[
            RuntimeMessage::User("during model".into()),
            RuntimeMessage::User("during tools".into())
        ]
    );
    assert!(
        session
            .turn_inputs()
            .await
            .unwrap()
            .iter()
            .all(|i| i.incorporated)
    );
    next_gate.release();
    await_no_processing(&server, &sid.0).await;
    let reopened = Session::new(sid.clone(), db).await;
    assert_eq!(reopened.attempts_for_test().await.len(), 1);
    assert_eq!(mock.recorded_calls().len(), 2);
    server.shutdown().await;
}

#[tokio::test]
async fn chat_steering_budget_refusal_and_backend_uncertainty_do_not_replay() {
    use crate::{
        runtime::RuntimeMessage,
        session::steering::{JobInputRequest, JobInputState},
    };
    for oversize in [true, false] {
        let (_instance, server, registry) = server_fixture().await;
        let (sid, db) = registry.create_session(Some("tui")).await.unwrap();
        let mock = Arc::new(crate::test_support::MockBackend::new().with_supports_tools(false));
        mock.push_text("provisional");
        mock.push_err(crate::error::LlmError::Configuration {
            message: "offline backend dispatch uncertain".into(),
        });
        let gate = mock.block_next_call();
        let backend = BackendManager::with_mock(
            mock.clone(),
            crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
        );
        server
            .register_session(&db, backend, Some("agent".into()), None)
            .await
            .unwrap();
        write_user_message_with_content(&db, &sid.0, "original").await;
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_started())
            .await
            .unwrap();
        let attempt = Session::steering_attempts(&db)
            .await
            .unwrap()
            .pop()
            .unwrap();
        let text = if oversize {
            "over budget ".repeat(100_000)
        } else {
            "uncertain input".into()
        };
        let session = Session::new(sid.clone(), db.clone()).await;
        session
            .submit_turn_input(JobInputRequest::new(attempt, text.clone()))
            .await
            .unwrap();
        gate.release();
        await_no_processing(&server, &sid.0).await;
        let input = session.turn_inputs().await.unwrap().pop().unwrap();
        assert_eq!(mock.recorded_calls().len(), if oversize { 1 } else { 2 });
        assert_eq!(
            input.incorporated, !oversize,
            "only actual post-gate incorporation promotes"
        );
        assert!(if oversize {
            matches!(input.state, JobInputState::NotApplied { .. })
        } else {
            matches!(input.state, JobInputState::Uncertain { .. })
        });
        if !oversize {
            mock.push_text("later");
            write_user_message_with_content(&db, &sid.0, "next turn").await;
            await_call_count(&mock, 3).await;
            await_no_processing(&server, &sid.0).await;
            assert!(
                !mock.recorded_calls()[2]
                    .messages
                    .iter()
                    .any(|m| matches!(m, RuntimeMessage::User(t) if t == &text)),
                "unconfirmed inputs cannot leak through display rows into later context"
            );
        }
        server.shutdown().await;
    }
}

#[tokio::test]
async fn chat_steering_stop_preserves_unapplied_text_without_an_extra_turn() {
    use crate::session::steering::{JobInputRequest, JobInputState};
    let (_instance, server, registry) = server_fixture().await;
    let (sid, db) = registry.create_session(Some("tui")).await.unwrap();
    let mock = Arc::new(crate::test_support::MockBackend::new().with_supports_tools(false));
    mock.push_text("must not return");
    let gate = mock.block_next_call();
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("agent".into()), None)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid.0, "original").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_started())
        .await
        .unwrap();
    let mut session = Session::new(sid.clone(), db.clone()).await;
    let attempt = Session::steering_attempts(&db)
        .await
        .unwrap()
        .pop()
        .unwrap();
    session
        .submit_turn_input(JobInputRequest::new(attempt, "recoverable text".into()))
        .await
        .unwrap();
    assert!(session.request_stop("user").await.unwrap());
    await_no_processing(&server, &sid.0).await;
    let input = session.turn_inputs().await.unwrap().pop().unwrap();
    assert_eq!(input.request.text, "recoverable text");
    assert!(!input.incorporated);
    assert!(matches!(input.state, JobInputState::NotApplied { .. }));
    assert_eq!(mock.recorded_calls().len(), 1);
    assert_eq!(
        Session::new(sid, db).await.attempts_for_test().await.len(),
        1
    );
    server.shutdown().await;
}

#[tokio::test]
async fn steering_dispatch_refuses_an_older_identical_match_after_projection() {
    use crate::{runtime::RuntimeMessage, session::steering::JobInputRequest};
    let (_instance, _server, registry) = server_fixture().await;
    let (_, db) = registry.create_session(Some("tui")).await.unwrap();
    let input = JobInputRequest::new("attempt".into(), "same text".into());
    let txn = db.new_transaction().await.unwrap();
    txn.get_store::<eidetica::store::Table<JobInputRequest>>("job_inputs")
        .await
        .unwrap()
        .set(input.id.clone(), input)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    crate::session::steering::input_boundary(&db, "attempt", 1, false)
        .await
        .unwrap();
    let baseline = vec![
        RuntimeMessage::User("same text".into()),
        RuntimeMessage::Assistant("prior exchange".into()),
        RuntimeMessage::User("same text".into()),
    ];
    assert!(
        crate::session::steering::dispatch_inputs(&db, "attempt", 1, &baseline[..2], &baseline)
            .await
            .is_err(),
        "an old identical message is not incorporation of the new input"
    );
    assert_eq!(
        crate::session::steering::dispatch_inputs(&db, "attempt", 1, &baseline, &baseline)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn steering_superseded_heartbeat_cannot_authorize_an_expired_latest_attempt() {
    let (_instance, _server, registry) = server_fixture().await;
    let (sid, db) = registry.create_session(Some("tui")).await.unwrap();
    let mut session = Session::new(sid, db.clone()).await;
    let request = session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "original".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let old = session.start_turn_attempt(request.clone()).await.unwrap();
    let mut latest = session.start_turn_attempt(request).await.unwrap();
    latest.started_at = Utc::now() - crate::session::TURN_ACTIVITY_TIMEOUT * 2;
    let txn = db.new_transaction().await.unwrap();
    txn.get_store::<eidetica::store::Table<TurnAttempt>>("turn_attempts")
        .await
        .unwrap()
        .set(&latest.attempt_id, latest.clone())
        .await
        .unwrap();
    txn.commit().await.unwrap();
    Session::renew_turn_activity(&db, &old.attempt_id)
        .await
        .unwrap();
    assert!(
        Session::steering_attempts(&db).await.unwrap().is_empty(),
        "old heartbeat must not revive superseded input authority"
    );
    for attempt in [&old, &latest] {
        assert!(
            session
                .submit_turn_input(crate::session::steering::JobInputRequest::new(
                    attempt.attempt_id.clone(),
                    "stale input".into()
                ))
                .await
                .is_err()
        );
    }
    assert!(session.turn_inputs().await.unwrap().is_empty());
    Session::renew_turn_activity(&db, &latest.attempt_id)
        .await
        .unwrap();
    assert_eq!(
        Session::steering_attempts(&db).await.unwrap(),
        [latest.attempt_id]
    );
}

#[tokio::test]
async fn steering_cancelled_after_dispatch_never_enters_later_context() {
    use crate::{
        runtime::RuntimeMessage,
        session::steering::{JobInputRequest, JobInputState},
    };
    let (_instance, server, registry) = server_fixture().await;
    let (sid, db) = registry.create_session(Some("tui")).await.unwrap();
    let mock = Arc::new(crate::test_support::MockBackend::new().with_supports_tools(false));
    mock.push_text("provisional");
    mock.push_text("not observed");
    let first = mock.block_next_call();
    let next = mock.block_next_call();
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    server
        .register_session(&db, backend, Some("agent".into()), None)
        .await
        .unwrap();
    write_user_message_with_content(&db, &sid.0, "original").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), first.wait_started())
        .await
        .unwrap();
    let mut session = Session::new(sid.clone(), db.clone()).await;
    let attempt = Session::steering_attempts(&db)
        .await
        .unwrap()
        .pop()
        .unwrap();
    session
        .submit_turn_input(JobInputRequest::new(attempt, "unconfirmed steering".into()))
        .await
        .unwrap();
    first.release();
    tokio::time::timeout(std::time::Duration::from_secs(5), next.wait_started())
        .await
        .unwrap();
    assert!(
        mock.recorded_calls()[1]
            .messages
            .iter()
            .any(|m| matches!(m, RuntimeMessage::User(t) if t == "unconfirmed steering"))
    );
    assert!(session.request_stop("user").await.unwrap());
    await_no_processing(&server, &sid.0).await;
    let input = session.turn_inputs().await.unwrap().pop().unwrap();
    assert!(input.incorporated && matches!(input.state, JobInputState::Uncertain { .. }));
    mock.push_text("later answer");
    write_user_message_with_content(&db, &sid.0, "later question").await;
    await_call_count(&mock, 3).await;
    await_no_processing(&server, &sid.0).await;
    assert!(
        !mock.recorded_calls()[2]
            .messages
            .iter()
            .any(|m| matches!(m, RuntimeMessage::User(t) if t == "unconfirmed steering")),
        "cancellation is not an observation of the dispatched request"
    );
    assert_eq!(
        mock.recorded_calls()[2]
            .messages
            .iter()
            .filter(|m| matches!(m, RuntimeMessage::Assistant(t) if t == "provisional"))
            .count(),
        1,
        "an uncertain suffix must not erase earlier observed text"
    );
    assert_eq!(mock.recorded_calls().len(), 3);
    server.shutdown().await;
}

#[tokio::test]
async fn steering_dispatch_rejects_reordering_hidden_by_older_equal_text() {
    use crate::{runtime::RuntimeMessage, session::steering::JobInputRequest};
    let (_instance, _server, registry) = server_fixture().await;
    let (_, db) = registry.create_session(Some("tui")).await.unwrap();
    for text in ["first", "second"] {
        let input = JobInputRequest::new("attempt".into(), text.into());
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<eidetica::store::Table<JobInputRequest>>("job_inputs")
            .await
            .unwrap()
            .set(&input.id, input.clone())
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }
    crate::session::steering::input_boundary(&db, "attempt", 1, false)
        .await
        .unwrap();
    let baseline = vec![
        RuntimeMessage::User("first".into()),
        RuntimeMessage::Assistant("provisional".into()),
        RuntimeMessage::User("first".into()),
        RuntimeMessage::User("second".into()),
    ];
    for candidate in [
        vec![
            baseline[0].clone(),
            baseline[1].clone(),
            baseline[3].clone(),
            baseline[2].clone(),
        ],
        vec![
            baseline[0].clone(),
            baseline[2].clone(),
            baseline[3].clone(),
            baseline[1].clone(),
        ],
    ] {
        assert!(
            crate::session::steering::dispatch_inputs(&db, "attempt", 1, &candidate, &baseline)
                .await
                .is_err(),
            "old equal text cannot mask a reordered current boundary: {candidate:?}"
        );
    }
    let mut appended = baseline.clone();
    appended.push(RuntimeMessage::User("ephemeral projector tail".into()));
    assert_eq!(
        crate::session::steering::dispatch_inputs(&db, "attempt", 1, &appended, &baseline)
            .await
            .unwrap()
            .len(),
        2,
        "distinct ephemeral tails remain supported"
    );
}

#[tokio::test]
async fn api_override_preserves_default_and_actual_compact_target_after_discovery_failure() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    let http = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&http)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"compact", "choices":[{"message":{"role":"assistant","content":"compact summary"}}]
        })))
        .expect(1)
        .mount(&http)
        .await;
    let (_instance, executor, registry) = server_fixture().await;
    let (_, db) = registry.create_session(Some("compact-api")).await.unwrap();
    let sid = db.root_id().to_string();
    let mut config: crate::config::Backend = serde_yaml::from_str("type: openaicompatible\nmodels:\n  - name: chat-default\n  - name: favorite\n  - name: reasoner\n    api: responses\n").unwrap();
    config.api_base = Some(http.uri());
    config.api_key = Some("test-only-token".into());
    let manager = BackendManager::new(
        &Some(vec![config.clone()]),
        crate::test_support::empty_secrets().await,
    );
    assert_eq!(manager.resolve_model_name(None), "chat-default");
    assert!(manager.fetch_models_with_info().await.is_err());
    assert_eq!(
        manager.list_known_models(),
        vec!["chat-default", "favorite", "reasoner"]
    );
    assert_eq!(manager.resolve_model_name(None), "chat-default");
    executor
        .register_session(&db, manager, Some("default".into()), None)
        .await
        .unwrap();
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    session
        .update_meta(|meta| meta.model = Some("reasoner".into()))
        .await
        .unwrap();
    for content in ["one", "two", "three"] {
        session
            .add_entry(SessionEntry {
                sender: "default".into(),
                content: content.into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
    }
    let observer = executor.observe_session_command(&sid).await.unwrap();
    let command_id = TurnRequestId::parse("compact-api-target");
    session
        .submit_command(crate::session::SessionCommandRequest {
            command_id: command_id.clone(),
            sender: "user".into(),
            created_at: Utc::now(),
            command: crate::session::SessionCommand::Compact {
                source_snapshot: db.snapshot().await.unwrap(),
            },
        })
        .await
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        observer.wait(&command_id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(
            result.outcome,
            crate::session::SessionCommandOutcome::Compact { .. }
        ),
        "{result:?}"
    );
    let requests = http.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "{:?}",
        requests.iter().map(|r| r.url.path()).collect::<Vec<_>>()
    );
    let body: serde_json::Value = requests[1].body_json().unwrap();
    assert_eq!(requests[1].url.path(), "/chat/completions");
    assert_eq!(
        body["model"], "chat-default",
        "compact does not inherit the Responses session pin"
    );
    let reopened = Session::new(ConversationId(sid), db).await;
    assert!(
        reopened
            .context_entries()
            .await
            .unwrap()
            .iter()
            .any(|e| e.entry_type == EntryType::Summary && e.content == "compact summary")
    );
    executor.shutdown().await;
    // Sparse replacement/reordering intentionally changes the pre-existing default rule.
    config.models.as_mut().unwrap().remove(0);
    let manager = BackendManager::new(
        &Some(vec![config.clone()]),
        crate::test_support::empty_secrets().await,
    );
    assert_eq!(manager.resolve_model_name(None), "favorite");
    config.models.as_mut().unwrap().remove(0);
    let manager = BackendManager::new(
        &Some(vec![config]),
        crate::test_support::empty_secrets().await,
    );
    assert_eq!(manager.resolve_model_name(None), "reasoner");
}

#[path = "context_tests.rs"]
mod context_tests;
