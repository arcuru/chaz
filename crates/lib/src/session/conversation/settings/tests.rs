use super::*;
use crate::{
    agent_db::create_agent_db,
    session::{CallId, EntryType, Session, SessionEntry, test_helpers::test_session_db},
};
use staging::{Staging, View};

#[tokio::test]
async fn native_results_require_their_descriptor_and_signed_lane() -> Result<()> {
    for v2 in [false, true] {
        Box::pin(check_results(v2)).await?;
    }
    Ok(())
}

async fn check_results(v2: bool) -> Result<()> {
    let (_instance, mut user, db) = test_session_db().await;
    let (agent, _) = create_agent_db(
        &mut user,
        "fixture",
        &Default::default(),
        &Default::default(),
    )
    .await?;
    let root = db.snapshot().await?;
    let txn = db.new_transaction_at(&root).await?;
    if v2 {
        staging::stage_settings_descriptor(&txn, &db, &root).await?;
    } else {
        staging::stage_pinned_descriptor(&txn, &db, &root).await?;
    }
    let (_, config) = agent
        .read_config_bound(&agent.database().snapshot().await?)
        .await?;
    super::super::pins::stage(&txn, config, false).await?;
    let pin = txn.commit().await?;
    let at = Snapshot::from([pin.clone()]);
    let txn = db.new_transaction_at(&at).await?;
    let staged = Box::pin(Staging::at(&db, &at, &txn, "fixture")).await?;
    let (_, accepted, _) = staged
        .accept_pinned_input(
            SessionEntry {
                sender: "user".into(),
                content: "hello".into(),
                timestamp: chrono::Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            },
            &agent.id(),
            pin,
            None,
        )
        .await?;
    let cut = Snapshot::from([txn.commit().await?]);
    let response = NativeResponse {
        call: CallId {
            request: accepted.request(),
            branch: accepted.branch.clone(),
            model_sequence: 0,
        },
        attempt: accepted.attempt.clone(),
        content: Some("answer".into()),
        tool_calls: vec![],
        provider_extra: Default::default(),
        metadata: None,
    };
    let messages = vec![CallMessageBinding::Representation(
        accepted.representation(),
    )];
    let used = Settings {
        candidate_id: "o".into(),
        requested_model: "model".into(),
        reasoning: None,
        output: None,
        window: None,
        context_ceiling: 200_000,
        output_reserve: 4000,
        cache: CacheOptions::default(),
    };
    let measured = Accounting {
        agent: "display only".into(),
        timestamp: chrono::Utc::now(),
        request_budget_tokens: Some(used.budget()),
        input_tokens: 12,
        output_tokens: 3,
        prices: None,
    };
    // Even an error after staging the fact and delta must leave no partial Entry.
    let txn = db.new_transaction_at(&cut).await?;
    let staged = Box::pin(Staging::at(&db, &cut, &txn, &accepted.branch)).await?;
    let error = Box::pin(staged.stage_model_v2(
        &db,
        &used,
        response.clone(),
        messages.clone(),
        vec![],
        Accounting {
            request_budget_tokens: None,
            ..measured.clone()
        },
    ))
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains(if v2 { "budget" } else { "descriptor" }),
        "{error:#}"
    );
    drop(staged);
    drop(txn);
    assert_eq!(db.snapshot().await?, cut);

    let key = signer(db.auth_identity().unwrap())?;
    let address = field_key(&format!("{}:{key}:", agent.id()));
    let foreign = field_key(&format!(
        "{}:{}:",
        agent.id(),
        eidetica::auth::crypto::generate_keypair().1
    ));
    // Each case is a signed sibling, not a mutated materialized projection.
    let mut valid = None;
    for (case, reason) in [
        ("v1", "v1 model result"),
        ("v2", "record v2"),
        ("duplicate", "duplicate transport outcome"),
        ("missing", "incomplete"),
        ("foreign", "foreign settings lane"),
        ("malformed", "invalid type"),
        ("standalone", "standalone settings"),
        ("attempt", "wrong accepted call"),
        ("orphan-retry", "retry without receipt"),
        ("mixed", "unknown field"),
    ] {
        if !v2 && !matches!(case, "v1" | "v2") {
            continue;
        }
        let txn = db.new_transaction_at(&cut).await?;
        let staged = Box::pin(Staging::at(&db, &cut, &txn, &accepted.branch)).await?;
        if case != "standalone" {
            let mut native = response.clone();
            if case == "attempt" {
                native.attempt.push('x');
            }
            let op = staged
                .append(vec![(
                    Payload::NativeModelResponse { response: native },
                    View::NativeExchange,
                )])
                .await?;
            if matches!(case, "v1" | "mixed") {
                let record = Record {
                    version: if case == "mixed" { 2 } else { 1 },
                    observation: Observation::ModelExecuted {
                        result: Box::new(ModelExecution {
                            response: op.fact_id(0),
                            requested_model: used.requested_model.clone(),
                            cache: serde_json::to_value(&used.cache)?,
                            messages: messages.clone(),
                            tools: vec![],
                            accounting: Box::new(measured.clone()),
                        }),
                    },
                };
                if v2 && case == "v1" {
                    // The normal v1 recorder must not emit incompatible evidence.
                    assert!(staged.observe(record.observation.clone()).await.is_err());
                }
                // Simulate an incompatible writer bypassing the staging gate.
                staging::atom_in(
                    &txn.get_store::<ProvenanceStore>(provenance::STORE).await?,
                    &record,
                )
                .await?;
            } else {
                stage_result(
                    &txn,
                    op.fact_id(0),
                    messages.clone(),
                    vec![],
                    measured.clone(),
                    &used,
                    case == "orphan-retry",
                )
                .await?;
            }
        }
        if v2 && case != "v1" {
            let store = txn.get_store::<SettingsStore>(STORE).await?;
            let lane = if case == "foreign" {
                &foreign
            } else {
                &address
            };
            for (name, mut text) in used.fields()? {
                if name == "reasoning" {
                    if case == "missing" {
                        continue;
                    }
                    if case == "malformed" {
                        text = "42".into();
                    }
                }
                store.0.set(format!("{lane}{name}"), text).await?;
            }
        }
        let id = txn.commit().await?;
        let mut at = if case == "duplicate" {
            Snapshot::from([id.clone(), valid.clone().context("missing valid sibling")?])
        } else {
            Snapshot::from([id.clone()])
        };
        if matches!(case, "missing" | "foreign" | "malformed" | "standalone") {
            // Inspect through a descendant so inherited damage cannot disappear.
            let txn = db.new_transaction_at(&at).await?;
            txn.get_store::<DocStore>("unrelated")
                .await?
                .set("note", "later")
                .await?;
            at = Snapshot::from([txn.commit().await?]);
        }
        let history = Box::pin(Session::history_at(&db, &at)).await?;
        let call = Box::pin(history.recorded_call_entry(&id)).await;
        if case == (if v2 { "v2" } else { "v1" }) {
            assert_eq!(call?.unwrap().requested_model, used.requested_model);
            valid = Some(id);
        } else {
            let error = call.unwrap_err();
            assert!(error.to_string().contains(reason), "{case}: {error:#}");
            assert!(history.conversation_accounting().await.is_err());
            if v2 {
                let blocked = Box::pin(history.pinned_client_snapshot(&agent))
                    .await
                    .unwrap_err();
                assert!(blocked.to_string().contains(reason), "{case}: {blocked:#}");
            }
        }
    }
    Ok(())
}
