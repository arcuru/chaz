use super::*;
use crate::{
    cache::CacheOptions,
    config::{ReasoningControl, ReasoningEffort},
    runtime::{ResponseMetadata, TokenUsage},
    session::{
        CallId,
        conversation::{
            atom, pins,
            settings::{Output, STORE, Settings},
            staging::{AcceptedInput, stage_settings_descriptor},
        },
    },
};
use eidetica::{
    Transaction,
    auth::{AuthKey, SigKey, crypto::generate_keypair, types::Permission},
    database::DatabaseKey,
};

const PROVENANCE: &str = "conversation_provenance_v1";

async fn accept(db: &Database, agent: &ID, pin: ID) -> AcceptedInput {
    let at = db.snapshot().await.unwrap();
    let txn = db.new_transaction_at(&at).await.unwrap();
    let staged = Staging::at(db, &at, &txn, "").await.unwrap();
    let (_, input, _) = staged
        .accept_pinned_input(message("user", "Record a native result"), agent, pin, None)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    input
}

fn call_id(input: &AcceptedInput, model_sequence: u64) -> CallId {
    CallId {
        request: input.request(),
        branch: input.branch.clone(),
        model_sequence,
    }
}

fn bindings(input: &AcceptedInput) -> Vec<CallMessageBinding> {
    vec![
        CallMessageBinding::PinnedInstructions,
        CallMessageBinding::Representation(input.representation()),
    ]
}

fn accounting(agent: &ID, settings: &Settings) -> Accounting {
    Accounting {
        agent: agent.to_string(),
        timestamp: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        request_budget_tokens: Some(settings.context_ceiling - settings.output_reserve),
        input_tokens: 12,
        output_tokens: 3,
        prices: Some(crate::backends::ModelInfo {
            id: settings.requested_model.clone(),
            price_input: Some(0.25),
            price_output: Some(0.5),
            ..Default::default()
        }),
    }
}

fn metadata(sequence: u64) -> ResponseMetadata {
    ResponseMetadata {
        model: "served-model".into(),
        provider: Some("fixture-provider".into()),
        response_id: Some(format!("response-{sequence}")),
        usage: TokenUsage {
            prompt_tokens: 17,
            completion_tokens: 5,
            total_tokens: 22,
            cached_tokens: Some(4),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn stage_result(
    db: &Database,
    input: &AcceptedInput,
    agent: &ID,
    sequence: u64,
    settings: &Settings,
) -> Transaction {
    let at = db.snapshot().await.unwrap();
    let txn = db.new_transaction_at(&at).await.unwrap();
    let staged = Staging::at(db, &at, &txn, &input.branch).await.unwrap();
    staged
        .stage_model_v2(
            db,
            settings,
            NativeResponse {
                call: call_id(input, sequence),
                attempt: input.attempt.clone(),
                content: Some(BODY.into()),
                tool_calls: Vec::new(),
                provider_extra: Default::default(),
                metadata: Some(metadata(sequence)),
            },
            bindings(input),
            Vec::new(),
            accounting(agent, settings),
        )
        .await
        .unwrap();
    txn
}

pub(super) fn assert_compact_provenance(entry: &Entry) {
    let delta = atom::decode_doc(entry.data(PROVENANCE).unwrap()).unwrap();
    assert_eq!(delta.len(), 1);
    let (_, record) = delta.iter().next().unwrap();
    let json: Value = atom::decode(record.as_text().unwrap()).unwrap();
    assert_eq!(json["version"], 2);
    assert_eq!(json["observation"]["kind"], "ModelExecuted");
    let raw = json.to_string();
    for key in ["requested_model", "cache", "request_budget_tokens"] {
        assert!(
            !raw.contains(&format!("\"{key}\":")),
            "{key} in provenance: {raw}"
        );
    }
}

pub(super) fn assert_delta(entry: &Entry, fields: usize) {
    assert_eq!(entry.in_subtree(STORE), fields != 0, "{}", entry.id());
    if fields != 0 {
        let delta = atom::decode_doc(entry.data(STORE).unwrap()).unwrap();
        assert_eq!(delta.len(), fields, "{}", entry.id());
        // Count the full signed Doc too: len() hides tombstones.
        let raw = serde_json::to_value(delta).unwrap();
        assert_eq!(raw["children"].as_object().unwrap().len(), fields);
    }
}

#[tokio::test]
async fn pinned_fixture_sparse_settings_reopen_preserves_parent_and_signer_scope() {
    let disk = tempfile::tempdir().unwrap();
    let (instance, db) = sqlite_fixture_db(&disk).await;
    let first = agent(&instance, "first", A).await;
    let other = agent(&instance, "other", OTHER).await;
    let (first_id, other_id) = (first.id(), other.id());

    let o = Settings {
        candidate_id: "o".into(),
        requested_model: "o-model".into(),
        reasoning: None,
        output: Some(Output::MaxTokens(4_000)),
        window: Some(1_000_000),
        context_ceiling: 200_000,
        output_reserve: 4_000,
        cache: CacheOptions {
            anchors: vec![crate::cache::CacheAnchor::LatestUser],
            ..Default::default()
        },
    };
    let t = Settings {
        candidate_id: "t".into(),
        requested_model: "t-model".into(),
        reasoning: Some(ReasoningControl::Object(ReasoningEffort::None)),
        window: Some(128_000),
        context_ceiling: 128_000,
        ..o.clone()
    };
    let reset = Settings {
        reasoning: None,
        ..t.clone()
    };

    let mut inference = serde_json::to_value(profile(&o.requested_model)).unwrap();
    inference["candidates"][1]["wire_model"] = json!(t.requested_model);
    inference["candidates"][1]["reasoning_dialect"] = json!("object");
    let inference: crate::inference::AgentInference = serde_json::from_value(inference).unwrap();
    let mut pins = Vec::new();
    for (agent, prompt) in [(&first, A), (&other, OTHER)] {
        agent
            .write_config(&AgentDbConfig {
                inference: Some(inference.clone()),
                ..config(prompt)
            })
            .await
            .unwrap();
        let (_, config) = agent
            .read_config_bound(&agent.database().snapshot().await.unwrap())
            .await
            .unwrap();
        let at = db.snapshot().await.unwrap();
        let txn = db.new_transaction_at(&at).await.unwrap();
        if pins.is_empty() {
            stage_settings_descriptor(&txn, &db, &at).await.unwrap();
        }
        pins::stage(&txn, config, false).await.unwrap();
        pins.push(txn.commit().await.unwrap());
    }
    let [first_pin, other_pin] = pins.try_into().unwrap();
    let first_input = accept(&db, &first_id, first_pin).await;
    let other_input = accept(&db, &other_id, other_pin).await;

    let (x_key, x) = generate_keypair();
    let (y_key, y) = generate_keypair();
    let txn = db.new_transaction().await.unwrap();
    for public in [&x, &y] {
        txn.get_settings()
            .unwrap()
            .set_auth_key(public, AuthKey::active(None, Permission::Write(10)))
            .await
            .unwrap();
    }
    txn.commit().await.unwrap();
    let x_db = db
        .clone()
        .with_key(DatabaseKey::with_identity(x_key, SigKey::from_pubkey(&x)));
    let y_db = db
        .clone()
        .with_key(DatabaseKey::with_identity(y_key, SigKey::from_pubkey(&y)));
    assert_eq!(x_db.auth_identity(), Some(&SigKey::from_pubkey(&x)));
    assert_eq!(y_db.auth_identity(), Some(&SigKey::from_pubkey(&y)));
    assert_ne!(x, y);

    let x_o = stage_result(&x_db, &first_input, &first_id, 0, &o)
        .await
        .commit()
        .await
        .unwrap();
    // Stage O first but commit it second, with both siblings based on x_o.
    let retained = stage_result(&x_db, &first_input, &first_id, 2, &o).await;
    let x_t = stage_result(&x_db, &first_input, &first_id, 1, &t)
        .await
        .commit()
        .await
        .unwrap();
    let x_retained_o = retained.commit().await.unwrap();
    let o_parents = Snapshot::from([x_o.clone()]);
    for id in [&x_t, &x_retained_o] {
        let entry = db.get_entry(id).await.unwrap();
        assert_eq!(Snapshot::from(entry.parents().unwrap()), o_parents);
    }

    // Y observes both siblings but starts its own settings history.
    let y_o = stage_result(&y_db, &first_input, &first_id, 3, &o)
        .await
        .commit()
        .await
        .unwrap();
    assert_eq!(
        Snapshot::from(db.get_entry(&y_o).await.unwrap().parents().unwrap()),
        Snapshot::from([x_t.clone(), x_retained_o.clone()]),
    );
    let x_unchanged_t = stage_result(&x_db, &first_input, &first_id, 4, &t)
        .await
        .commit()
        .await
        .unwrap();
    let x_reset = stage_result(&x_db, &first_input, &first_id, 5, &reset)
        .await
        .commit()
        .await
        .unwrap();
    let x_other_o = stage_result(&x_db, &other_input, &other_id, 6, &o)
        .await
        .commit()
        .await
        .unwrap();

    let before_drop = db.snapshot().await.unwrap();
    let dropped = stage_result(&x_db, &first_input, &first_id, 7, &o).await;
    drop(dropped);
    assert_eq!(db.snapshot().await.unwrap(), before_drop);

    let root = db.root_id().clone();
    drop((first, other, x_db, y_db, db, instance));
    let instance = reopen(&disk).await;
    let account = instance
        .login_account("test", "test-password")
        .await
        .unwrap();
    let reopened = account.open_database(&root).await.unwrap();
    let current = Session::history(&reopened).await.unwrap();
    assert_eq!(current.snapshot(), &before_drop);
    assert!(
        current
            .recorded_call(&call_id(&first_input, 7), &first_input.attempt)
            .await
            .unwrap()
            .is_none()
    );
    let evidence = current.conversation_accounting().await.unwrap();
    let first = (&first_id, &first_input);
    let other = (&other_id, &other_input);
    let results = [
        (x_o, first, &x, &o, 8),
        (x_t, first, &x, &t, 5),
        (x_retained_o, first, &x, &o, 0),
        (y_o, first, &y, &o, 8),
        (x_unchanged_t, first, &x, &t, 0),
        (x_reset, first, &x, &reset, 1),
        (x_other_o, other, &x, &o, 8),
    ];
    assert_eq!(evidence.len(), results.len());
    for (sequence, (id, (agent, input), signer, settings, fields)) in (0..).zip(results) {
        let entry = reopened.get_entry(&id).await.unwrap();
        assert_eq!(entry.auth().key, SigKey::from_pubkey(signer), "{id}");
        assert_delta(&entry, fields);
        assert_compact_provenance(&entry);

        let historical = Session::history_at(&reopened, &Snapshot::from([id.clone()]))
            .await
            .unwrap();
        let key = call_id(input, sequence);
        let call = historical.recorded_call_entry(&id).await.unwrap().unwrap();
        assert_eq!(call.call, key);
        assert_eq!(call.attempt, input.attempt);
        assert_eq!(
            call.observed.frontier,
            Snapshot::from(entry.parents().unwrap())
        );
        assert_eq!(call.messages, bindings(input));
        assert_eq!(call.representations, vec![input.representation()]);
        assert_eq!(call.requested_model, settings.requested_model);
        let mut expected = serde_json::to_value(settings).unwrap();
        expected.as_object_mut().unwrap().remove("requested_model");
        assert_eq!(expected.as_object().unwrap().len(), 7);
        assert_eq!(json!(call.effective_nonsecret_settings), expected, "{id}");
        assert_eq!(
            historical
                .recorded_call(&key, &input.attempt)
                .await
                .unwrap(),
            Some(call)
        );
        assert_eq!(current.recorded_call_entry(&id).await.unwrap(), Some(call));
        assert_eq!(
            current.recorded_call(&key, &input.attempt).await.unwrap(),
            Some(call)
        );

        let found = evidence
            .iter()
            .find(|e| e.call.model_sequence == sequence)
            .unwrap();
        let expected = accounting(agent, settings);
        assert!(found.local_estimate);
        assert_eq!(found.agent, expected.agent);
        assert_eq!(found.invocation, input.attempt);
        assert_eq!(found.branch.as_deref(), Some(input.branch.as_str()));
        assert!(found.call.responded);
        assert_eq!(found.call.timestamp, expected.timestamp);
        assert_eq!(found.call.requested_model, settings.requested_model);
        assert_eq!(
            found.call.request_budget_tokens,
            expected.request_budget_tokens
        );
        assert_eq!(found.call.input_tokens, expected.input_tokens);
        assert_eq!(found.call.output_tokens, Some(expected.output_tokens));
        assert_eq!(found.call.prices, expected.prices);
        assert_eq!(found.call.metadata, Some(metadata(sequence)));
    }
}
