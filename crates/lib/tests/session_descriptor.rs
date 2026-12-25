//! Link ordinary chaz-core without fixture writer or execution support.
//! Author synthetic data in disposable databases.

#[path = "support/session_descriptor.rs"]
mod wire;

use anyhow::Result;
use chaz_core::{
    agent_db::{AgentDb, AgentDbConfig, AgentMeta, BoundConfigError, create_agent_db},
    inference::{AgentInference, ComposerBinding, Reasoning},
    session::{
        ConversationError, DefaultIntent, EntryType, HistoryRead, RecordRef, RepresentationId,
        Session, try_read_meta_from_db, update_meta_on_db,
    },
};
use eidetica::{
    AccountSession, Database, Instance, NewAccount, Snapshot, Transaction,
    backend::database::{InMemory, Sqlite},
    crdt::Doc,
    entry::ID,
    store::DocStore,
};
use serde_json::json;

const STORE: &str = "conversation_contract_v1";
const PASSWORD: &str = "test-password";

// Register the real wire types so a Store type mismatch cannot stand in for
// an unsupported capability or an invalid binding.
macro_rules! wire_store {
    ($name:ident, $type_id:literal) => {
        struct $name(DocStore);

        impl eidetica::Registered for $name {
            fn type_id() -> &'static str {
                $type_id
            }
        }

        #[async_trait::async_trait]
        impl eidetica::Store for $name {
            type Data = Doc;

            async fn load(txn: &Transaction, name: String) -> eidetica::Result<Self> {
                Ok(Self(DocStore::load(txn, name).await?))
            }

            fn name(&self) -> &str {
                self.0.name()
            }

            fn transaction(&self) -> &Transaction {
                self.0.transaction()
            }
        }
    };
}

wire_store!(DescriptorStore, "chaz/conversation-contract:v1");
wire_store!(ConversationStore, "chaz/conversation:v1");
wire_store!(PinStore, "chaz/conversation-agent-pins:v1");
wire_store!(IntentStore, "chaz/conversation-inference-intent:v1");
wire_store!(SettingsStore, "chaz/fixture-call-settings:v1");

async fn fresh_session(account: &mut AccountSession) -> Result<Database> {
    Ok(account
        .create_database(Doc::new(), &account.get_default_key()?)
        .await?)
}

async fn author(db: &Database, descriptor: &(String, String)) -> Result<Snapshot> {
    let txn = db.new_transaction().await?;
    stage_descriptor(&txn, descriptor).await?;
    Ok(Snapshot::from([txn.commit().await?]))
}

async fn stage_descriptor(txn: &Transaction, descriptor: &(String, String)) -> Result<()> {
    let store = txn.get_store::<DescriptorStore>(STORE).await?;
    store.0.set(&descriptor.0, descriptor.1.as_str()).await?;
    Ok(())
}

fn atom(text: String) -> (String, String) {
    (format!("h{}", blake3::hash(text.as_bytes()).to_hex()), text)
}

async fn author_pinned(
    db: &Database,
    descriptor: &(String, String),
    config: &RecordRef,
) -> Result<ID> {
    let txn = db.new_transaction().await?;
    stage_descriptor(&txn, descriptor).await?;
    let (key, text) = atom(json!({ "version": 1, "update": false, "config": config }).to_string());
    txn.get_store::<PinStore>("conversation_agent_pins_v1")
        .await?
        .0
        .set(&key, text)
        .await?;
    Ok(txn.commit().await?)
}

async fn profiled_agent(account: &mut AccountSession) -> Result<(AgentDb, AgentInference)> {
    let profile: AgentInference = serde_json::from_value(json!({
        "version": 2,
        "default_alias": "main",
        "aliases": [{
            "id": "main", "display_name": "Main",
            "default_reasoning": { "effort": "low" }, "candidates": ["route"]
        }],
        "candidates": [{
            "id": "route", "backend_id": "fixture", "wire_model": "pinned-model",
            "api": "chat-completions", "reasoning_dialect": "object",
            "supported_efforts": ["low"]
        }]
    }))?;
    let config = AgentDbConfig {
        inference: Some(profile.clone()),
        ..Default::default()
    };
    let (agent, _) = create_agent_db(account, "fixture", &config, &AgentMeta::default()).await?;
    Ok((agent, profile))
}

fn unsupported_capabilities() -> ConversationError {
    ConversationError::Unsupported("required conversation operation capabilities".into())
}

async fn assert_refuses(history: &HistoryRead<'_>, agent: &ID) {
    let error = history.context().await.expect_err("accepted v2 context");
    assert_eq!(
        error.downcast_ref::<ConversationError>(),
        Some(&unsupported_capabilities()),
        "{error:#}"
    );
    let error = history
        .has_conversation_paths()
        .await
        .expect_err("accepted v2 through ordinary path inspection");
    assert_eq!(
        error.downcast_ref::<ConversationError>(),
        Some(&unsupported_capabilities()),
        "{error:#}"
    );
    let error = history
        .agent_pin(agent)
        .await
        .expect_err("accepted v2 pin read");
    assert_eq!(
        error.downcast_ref::<ConversationError>(),
        Some(&unsupported_capabilities()),
        "{error:#}"
    );
    let error = history
        .entries()
        .await
        .expect_err("fell back to legacy rows");
    assert!(
        error
            .to_string()
            .contains("requires legacy session history"),
        "{error:#}"
    );
}

#[tokio::test]
async fn ordinary_reader_accepts_pinned_v1_but_refuses_alias_settings() -> Result<()> {
    let (_instance, mut account) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;

    let v1 = fresh_session(&mut account).await?;
    // Before there are any format traces, the raw legacy API is readable.
    assert!(Session::history(&v1).await?.entries().await?.is_empty());
    let cut = author(&v1, &wire::pinned_descriptor(v1.root_id(), false)).await?;
    let history = Session::history(&v1).await?;
    assert_eq!(history.snapshot(), &cut);
    assert!(history.context().await?.groups.is_empty());
    assert!(history.agent_pin(v1.root_id()).await?.is_none());
    assert!(
        history
            .inspect_conversation()
            .await?
            .unwrap()
            .issues
            .is_empty()
    );

    let v2 = fresh_session(&mut account).await?;
    let descriptor = wire::pinned_descriptor(v2.root_id(), true);
    let cut = author(&v2, &descriptor).await?;
    let history = Session::history(&v2).await?;
    assert_eq!(history.snapshot(), &cut);
    let inspection = history.inspect_conversation().await?.unwrap();
    assert_eq!(inspection.issues, [unsupported_capabilities()]);
    assert_eq!(inspection.descriptor.atoms, [descriptor].into());
    assert!(inspection.descriptor.invalid_deltas.is_empty());
    assert_refuses(&history, v2.root_id()).await;
    assert_refuses_legacy_model_edit(&v2, &cut).await?;
    assert_eq!(v2.snapshot().await?, cut);
    Ok(())
}

async fn assert_refuses_legacy_model_edit(db: &Database, cut: &Snapshot) -> Result<()> {
    let error = update_meta_on_db(db, |meta| {
        meta.description = Some("must not commit either".into());
        meta.model = Some("legacy".into());
    })
    .await
    .expect_err("committed a legacy model edit despite alias descriptor history");
    assert_eq!(
        error.downcast_ref::<ConversationError>(),
        Some(&unsupported_capabilities()),
        "{error:#}"
    );
    assert_eq!(&db.snapshot().await?, cut);
    let meta = try_read_meta_from_db(db).await?;
    assert!(meta.model.is_none() && meta.description.is_none());
    Ok(())
}

#[tokio::test]
async fn pinned_client_reads_v2_without_enabling_ordinary_readers_or_writers() -> Result<()> {
    let (instance, mut account) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let (agent, profile) = profiled_agent(&mut account).await?;
    let agent_at_pin = agent.database().snapshot().await?;
    let (_, reference) = agent.read_config_bound(&agent_at_pin).await?;
    let db = fresh_session(&mut account).await?;

    let legacy = Session::history(&db).await?;
    assert!(Box::pin(legacy.pinned_defaults(&agent)).await?.is_none());
    assert!(
        Box::pin(legacy.pinned_client_snapshot(&agent))
            .await?
            .is_none()
    );
    assert_eq!(&db.snapshot().await?, legacy.snapshot());
    assert_eq!(agent.database().snapshot().await?, agent_at_pin);

    let pin = author_pinned(
        &db,
        &wire::pinned_descriptor(db.root_id(), true),
        &reference,
    )
    .await?;
    let operation = "c52f9d5a-b2be-42e1-8123-16c927f621a6";
    let head = {
        let parents = Snapshot::from([pin.clone()]);
        let txn = db.new_transaction_at(&parents).await?;
        let (key, body) = atom(json!({
            "version": 1, "op_id": operation, "branch_id": "fixture", "causal_seq": 1,
            "observed": { "database": db.root_id(), "frontier": parents },
            "kind": "Append", "targets": [],
            "facts": [{ "payload_version": 1,
                "payload": { "kind": "Input", "sender": "user", "text": "signed question" } }],
            "outputs": [{ "fact": {"database": db.root_id(), "operation": operation, "index": 0},
                "view": {"Message": "User"}, "decoder_version": 1 }]
        }).to_string());
        txn.get_store::<ConversationStore>("conversation_v1")
            .await?
            .0
            .set(&key, body)
            .await?;
        txn.get_store::<IntentStore>("conversation_inference_intent_v1")
            .await?
            .0
            .set(
                &agent.id().to_string(),
                r#"{"alias":"main","by_alias":{"main":{"candidate":"route","reasoning":"provider_default"}}}"#,
            )
            .await?;
        txn.commit().await?
    };
    let cut = Snapshot::from([head.clone()]);
    // The current Agent config no longer has a profile; only the pin does.
    agent.write_config(&AgentDbConfig::default()).await?;
    let agent_tips = agent.database().snapshot().await?;
    assert_ne!(agent_tips, agent_at_pin);

    let history = Session::history(&db).await?;
    let defaults = Box::pin(history.pinned_defaults(&agent))
        .await?
        .expect("expected pinned defaults");
    let client = Box::pin(history.pinned_client_snapshot(&agent))
        .await?
        .unwrap();
    assert_eq!(client.defaults, defaults);
    let [row] = client.rows.as_slice() else {
        panic!("expected one native display row: {:?}", client.rows);
    };
    assert_eq!(
        (row.sender.as_str(), row.content.as_str()),
        ("user", "signed question")
    );
    assert_eq!(row.kind, EntryType::Message);
    assert_eq!(
        row.representation_id,
        Some(RepresentationId {
            database: db.root_id().to_string(),
            operation: operation.into(),
            index: 0,
        })
    );
    assert_eq!(row.reply_to, None);
    assert_eq!(defaults.frontier, cut);
    assert_eq!(defaults.profile, profile);
    assert_eq!(
        defaults.binding,
        ComposerBinding {
            session: db.root_id().clone(),
            agent: agent.id(),
            pin,
            intent_heads: [head].into(),
        }
    );
    let DefaultIntent::Agreed(value) = defaults.intent else {
        panic!("one intent head should agree");
    };
    let intent = value.intent();
    assert_eq!(intent.alias, Some("main"));
    assert_eq!(intent.by_alias.len(), 1);
    assert_eq!(intent.by_alias["main"].candidate, Some("route"));
    assert_eq!(
        intent.by_alias["main"].reasoning,
        Some(Reasoning::ProviderDefault)
    );

    assert_refuses(&history, &agent.id()).await;
    assert_refuses_legacy_model_edit(&db, &cut).await?;
    assert_eq!(db.snapshot().await?, cut);
    assert_eq!(agent.database().snapshot().await?, agent_tips);

    // An open handle must not keep granting a now-unverified cut.
    instance
        .demote_to_unverified(db.root_id(), &cut.tips()[0])
        .await?;
    let error = history.pinned_client_snapshot(&agent).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("not in the accepted session history"),
        "{error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn pinned_defaults_rejects_unsupported_descriptors_and_invalid_bindings() -> Result<()> {
    let (_instance, mut account) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let (agent, _) = profiled_agent(&mut account).await?;
    let agent_tips = agent.database().snapshot().await?;
    let (_, reference) = agent.read_config_bound(&agent_tips).await?;

    for mixed in [false, true] {
        let db = fresh_session(&mut account).await?;
        let mut descriptor = wire::pinned_descriptor(db.root_id(), mixed);
        if mixed {
            let mut value: serde_json::Value = serde_json::from_str(&descriptor.1)?;
            let operations = value["required_operations"].as_array_mut().unwrap();
            operations.insert(3, json!("fenced-input-appends-v1"));
            descriptor = atom(value.to_string());
        }
        let pin = author_pinned(&db, &descriptor, &reference).await?;
        let history = Session::history(&db).await?;
        if !mixed {
            // This is a real, readable v1 pin, not a missing membership.
            assert_eq!(
                history.agent_pin(&agent.id()).await?,
                Some((&pin, &reference))
            );
        }
        let error = Box::pin(history.pinned_client_snapshot(&agent))
            .await
            .expect_err("unsupported descriptor must not project a client snapshot");
        assert!(
            matches!(
                error.downcast_ref(),
                Some(ConversationError::Unsupported(_))
            ),
            "mixed={mixed}: {error:#}"
        );
        assert_eq!(db.snapshot().await?, Snapshot::from([pin]));
    }

    let db = fresh_session(&mut account).await?;
    let mut bad = reference.clone();
    // Preserve the pin's wire shape but break its binding to the Agent record.
    bad.record_digest = "0".repeat(64);
    let pin = author_pinned(&db, &wire::pinned_descriptor(db.root_id(), true), &bad).await?;
    let history = Session::history(&db).await?;
    let error = Box::pin(history.pinned_defaults(&agent))
        .await
        .expect_err("invalid Agent config binding must not fall back");
    assert!(
        matches!(error.downcast_ref(), Some(BoundConfigError::Integrity(_))),
        "{error:#}"
    );
    assert_eq!(db.snapshot().await?, Snapshot::from([pin]));

    // Even a valid pin cannot bypass native result validation.
    let db = fresh_session(&mut account).await?;
    author_pinned(
        &db,
        &wire::pinned_descriptor(db.root_id(), true),
        &reference,
    )
    .await?;
    let txn = db.new_transaction().await?;
    txn.get_store::<SettingsStore>("fixture_call_settings")
        .await?
        .0
        .set("orphan", "1")
        .await?;
    let orphan = txn.commit().await?;
    let error = Session::history(&db)
        .await?
        .pinned_client_snapshot(&agent)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("standalone settings"),
        "{error:#}"
    );
    assert_eq!(db.snapshot().await?, Snapshot::from([orphan]));
    assert_eq!(agent.database().snapshot().await?, agent_tips);
    Ok(())
}

#[tokio::test]
async fn legacy_model_edits_and_clears_work_without_alias_settings() -> Result<()> {
    let (_instance, mut account) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    for pinned in [false, true] {
        let db = fresh_session(&mut account).await?;
        if pinned {
            author(&db, &wire::pinned_descriptor(db.root_id(), false)).await?;
        }
        update_meta_on_db(&db, |meta| {
            meta.model = Some("legacy".into());
            meta.agent_models.insert("agent".into(), "override".into());
        })
        .await?;
        let meta = try_read_meta_from_db(&db).await?;
        assert_eq!(meta.model.as_deref(), Some("legacy"));
        assert_eq!(meta.agent_models["agent"], "override");

        update_meta_on_db(&db, |meta| {
            meta.model = None;
            meta.agent_models.clear();
        })
        .await?;
        let meta = try_read_meta_from_db(&db).await?;
        assert!(meta.model.is_none() && meta.agent_models.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn ordinary_reader_refuses_descriptor_rollback_after_reopen() -> Result<()> {
    for replace in [false, true] {
        let dir = tempfile::tempdir()?;
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("session.db").display()
        );
        let (instance, mut account) = Instance::create_backend(
            Box::new(Sqlite::connect(&url).await?),
            NewAccount::with_password("test", PASSWORD),
        )
        .await?;
        let db = fresh_session(&mut account).await?;
        let root = db.root_id().clone();
        let original = wire::pinned_descriptor(&root, true);
        let replacement = wire::pinned_descriptor(&root, false);
        let activated = author(&db, &original).await?;
        let edit = {
            let txn = db.new_transaction_at(&activated).await?;
            let store = txn.get_store::<DescriptorStore>(STORE).await?;
            assert!(store.0.delete(&original.0).await?);
            if replace {
                store.0.set(&replacement.0, replacement.1.as_str()).await?;
            }
            txn.commit().await?
        };
        drop((db, account, instance));

        let instance = Instance::open_backend(Box::new(Sqlite::connect(&url).await?)).await?;
        let account = instance.login_account("test", PASSWORD).await?;
        let db = account.open_database(&root).await?;
        let cut = Snapshot::from([edit.clone()]);
        let history = Session::history(&db).await?;
        assert_eq!(history.snapshot(), &cut);

        // The raw projection no longer has v2. Replacing with v1 would
        // otherwise look like a valid descriptor to a projection-only reader.
        let txn = db.new_transaction_at(&cut).await?;
        let store = txn.get_store::<DescriptorStore>(STORE).await?.0;
        let projected = store.get_all().await?;
        assert!(projected.get(&original.0).is_none());
        assert_eq!(projected.len(), usize::from(replace));
        if replace {
            assert_eq!(
                projected.get(&replacement.0).and_then(|v| v.as_text()),
                Some(replacement.1.as_str())
            );
        }

        let inspection = history.inspect_conversation().await?.unwrap();
        assert_eq!(inspection.descriptor.atoms, [original].into());
        let entry = db.get_entry(&edit).await?;
        assert_eq!(
            inspection
                .descriptor
                .invalid_deltas
                .get(&edit.to_string())
                .map(Vec::as_slice),
            Some(entry.data(STORE)?.as_slice())
        );
        assert_refuses(&history, db.root_id()).await;
        assert_refuses_legacy_model_edit(&db, &cut).await?;
        assert_eq!(db.snapshot().await?, cut);
    }
    Ok(())
}
