use std::sync::Arc;

use chrono::Utc;
use tokio::sync::Mutex;

use super::super::agent::tests::{cmd_ctx, fixture};
use super::super::{Command, CommandContext, CommandOutcome, dispatch};
use crate::runtime::{ResponseMetadata, RuntimeRecord, RuntimeRecorder, TokenUsage};
use crate::session::{EntryType, Session, SessionEntry, TurnCallIdentity, usage};
use crate::types::ConversationId;

fn message(sender: &str, metadata: Option<ResponseMetadata>) -> SessionEntry {
    SessionEntry {
        sender: sender.into(),
        content: "fixture".into(),
        timestamp: Utc::now(),
        entry_type: EntryType::Message,
        metadata,
        routing: None,
    }
}

async fn info_text(ctx: &CommandContext<'_>) -> String {
    match dispatch(Command::Info, ctx).await {
        CommandOutcome::Text(text) => text,
        CommandOutcome::Error(error) => panic!("/info failed: {error}"),
        _ => panic!("expected /info text"),
    }
}

#[tokio::test]
async fn info_counts_one_summary_for_three_model_requests() {
    let (_i, server, _registry, secrets, backend, sid, db) = fixture().await;
    let ctx = cmd_ctx(&server, &secrets, &backend, &sid, &db);
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let request = session.add_entry(message("user", None)).await.unwrap();
    let attempt = session.start_turn_attempt(request).await.unwrap();
    let session = Arc::new(Mutex::new(session));
    let recorder = Session::turn_recorder(
        session.clone(),
        &attempt,
        TurnCallIdentity {
            agent: "chaz".into(),
            requested_model: "test-model".into(),
            execution_id: None,
        },
        Default::default(),
    );
    let metadata = |prompt, completion, cached, cost| ResponseMetadata {
        model: "test-model".into(),
        usage: TokenUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            cached_tokens: Some(cached),
            cost_usd: Some(cost),
            ..Default::default()
        },
        ..Default::default()
    };
    for (model_sequence, prompt, terminal) in [(0, 1000, false), (1, 2000, false), (2, 3000, true)]
    {
        recorder
            .record(RuntimeRecord::ModelResponse {
                model_sequence,
                content: terminal.then(|| "fixture".into()),
                tool_calls: Vec::new(),
                provider_extra: Default::default(),
                metadata: Some(metadata(prompt, 100, prompt / 2, 0.01)),
                terminal,
            })
            .await
            .unwrap();
    }
    // Settlement publishes one entry with the turn's aggregate metadata.
    let reply = message("chaz", Some(metadata(6000, 300, 3000, 0.03)));
    recorder
        .complete(&mut *session.lock().await, Some(reply), None)
        .await
        .unwrap();

    let snapshot = db.snapshot().await.unwrap();
    let entries = Session::entries_at_snapshot(&db, &snapshot).await.unwrap();
    let telemetry = usage::telemetry_at_snapshot(&db, &snapshot, &entries)
        .await
        .unwrap();
    assert_eq!(telemetry.totals.calls, 3);

    let info = info_text(&ctx).await;
    assert!(
        info.ends_with(
            "\nLLM usage: 1 usage summary | 6000 prompt + 300 completion (3000 cached) | $0.0300\nModels (usage summaries): test-model (1)"
        ),
        "{info}"
    );
}

#[tokio::test]
async fn info_omits_usage_without_metadata() {
    let (_i, server, _registry, secrets, backend, sid, db) = fixture().await;
    let ctx = cmd_ctx(&server, &secrets, &backend, &sid, &db);
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    session.add_entry(message("user", None)).await.unwrap();

    let info = info_text(&ctx).await;
    assert!(!info.contains("LLM usage:"), "{info}");
    assert!(!info.contains("\nModels"), "{info}");
}

#[tokio::test]
async fn info_counts_zero_usage_metadata_and_labels_plural_model_counts() {
    let (_i, server, _registry, secrets, backend, sid, db) = fixture().await;
    let ctx = cmd_ctx(&server, &secrets, &backend, &sid, &db);
    let mut session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    for model in ["other-model", "test-model", "test-model"] {
        let zero = ResponseMetadata {
            model: model.into(),
            usage: TokenUsage {
                cost_usd: Some(0.0),
                ..Default::default()
            },
            ..Default::default()
        };
        session
            .add_entry(message("chaz", Some(zero)))
            .await
            .unwrap();
    }

    let info = info_text(&ctx).await;
    assert!(
        info.ends_with(
            "\nLLM usage: 3 usage summaries | 0 prompt + 0 completion | $0.0000\nModels (usage summaries): test-model (2), other-model (1)"
        ),
        "{info}"
    );
}
