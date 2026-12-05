use anyhow::Result;
use chaz_core::{
    agent_db::{AgentDbConfig, AgentMeta, ProviderRef, create_agent_db, select_providers},
    db_kind::{KIND_PROVIDER, KIND_SESSION, META_STORE, read_marker, write_marker},
    provider_db::{ProviderDb, ProviderMeta},
    session::provider_bootstrap::{self, ProviderBindingIntent, ProviderBootstrapIntent},
};
use eidetica::{
    AccountSession, Database, Instance, NewAccount, PublicKey,
    auth::types::{AuthKey, Permission, SigKey},
    backend::database::{InMemory, Sqlite},
    crdt::{Codec, Doc, doc::Value},
    entry::ID,
    store::DocStore,
};
use serde_json::json;
use uuid::Uuid;

const PASSWORD: &str = "test-password";
const INTENT_PATH: &str = "chaz.provider_bootstrap";

async fn account() -> Result<(Instance, AccountSession)> {
    Ok(Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?)
}

async fn unindexed_session(account: &mut AccountSession) -> Result<Database> {
    let mut settings = Doc::new();
    settings.set("name", "unindexed session");
    settings.set("chaz.unrelated", "preserve me");
    let key = account.get_default_key()?;
    let db = account.create_database(settings, &key).await?;
    write_marker(&db, KIND_SESSION, "unindexed session").await?;
    Ok(db)
}

async fn set_role(admin: &Database, key: &PublicKey, permission: Permission) -> Result<()> {
    let txn = admin.new_transaction().await?;
    txn.get_settings()?
        .set_auth_key(key, AuthKey::active(None, permission))
        .await?;
    txn.commit().await?;
    Ok(())
}

async fn actor(
    account: &mut AccountSession,
    admin: &Database,
    permission: Permission,
) -> Result<(PublicKey, Database)> {
    let key = account.add_private_key(None).await?;
    set_role(admin, &key, permission).await?;
    account
        .map_key(&key, admin.root_id(), SigKey::from_pubkey(&key))
        .await?;
    let db = account
        .open_database_with_key(admin.root_id(), &key)
        .await?;
    assert_eq!(db.current_permission().await?, permission);
    Ok((key, db))
}

async fn set_scalar(db: &Database, value: impl Into<Value>) -> Result<()> {
    let txn = db.new_transaction().await?;
    txn.get_settings()?
        .as_doc_store()
        .set(INTENT_PATH, value)
        .await?;
    txn.commit().await?;
    Ok(())
}

fn intent(session: &Database) -> ProviderBootstrapIntent {
    ProviderBootstrapIntent {
        schema_version: 1,
        bootstrap_id: Uuid::new_v4(),
        agent_db_id: ID::from_dagcbor_bytes(b"agent"),
        session_db_id: session.root_id().clone(),
        source_frontier: vec![ID::from_dagcbor_bytes(b"frontier")],
        providers: vec![ProviderBindingIntent {
            provider_db_id: ID::from_dagcbor_bytes(b"provider"),
            attachment_id: Uuid::new_v4(),
        }],
    }
}

#[tokio::test]
async fn provider_opens_by_root_and_uses_native_metadata_permissions() -> Result<()> {
    let (_instance, mut account) = account().await?;
    let meta = ProviderMeta::new("build-box", Some("test Provider".into()));
    let (provider, key) = ProviderDb::create(&mut account, &meta).await?;
    let (same_name, _) = ProviderDb::create(&mut account, &meta).await?;
    assert_ne!(provider.id(), same_name.id());
    assert_eq!(
        provider.database().current_permission().await?,
        Permission::Admin(0)
    );
    assert_eq!(account.find_key(provider.id())?, Some(key));
    let opened = ProviderDb::open(&account, provider.id()).await?;
    assert_eq!(opened.id(), provider.id());
    assert_eq!(opened.read_meta().await?, meta);
    assert_eq!(
        read_marker(opened.database()).await,
        Some((KIND_PROVIDER.into(), "build-box".into()))
    );
    let txn = opened.database().new_transaction().await?;
    let record = txn
        .get_store::<DocStore>(META_STORE)
        .await?
        .get_string("value")
        .await?;
    assert_eq!(
        record,
        r#"{"schema_version":1,"display_name":"build-box","description":"test Provider"}"#
    );

    let (_, writer) = actor(&mut account, provider.database(), Permission::Write(10)).await?;
    let (_, reader) = actor(&mut account, provider.database(), Permission::Read).await?;
    let writer = ProviderDb::from_database(writer, provider.id()).await?;
    let reader = ProviderDb::from_database(reader, provider.id()).await?;
    assert_eq!(reader.read_meta().await?, meta);
    let renamed = ProviderMeta::new("renamed", None);
    writer.write_meta(&renamed).await?;
    assert!(reader.write_meta(&meta).await.is_err());
    assert_eq!(reader.read_meta().await?, renamed);
    assert_eq!(reader.id(), opened.id());

    let other_kind = unindexed_session(&mut account).await?;
    // Valid metadata is insufficient if the entity marker says session.
    let txn = other_kind.new_transaction().await?;
    txn.get_store::<DocStore>(META_STORE)
        .await?
        .set_string("value", record)
        .await?;
    txn.commit().await?;
    let db_count = account.databases().await?.len();
    let key_count = account.list_keys()?.len();
    let wrong_kind = ProviderDb::open(&account, other_kind.root_id())
        .await
        .unwrap_err();
    assert!(wrong_kind.to_string().contains("not a Provider DB"));
    let wrong_root = ProviderDb::from_database(provider.database().clone(), same_name.id())
        .await
        .unwrap_err();
    assert!(wrong_root.to_string().contains("root mismatch"));
    assert!(
        ProviderDb::open(&account, &ID::from_dagcbor_bytes(b"missing root"))
            .await
            .is_err()
    );

    let txn = same_name.database().new_transaction().await?;
    txn.get_store::<DocStore>(META_STORE)
        .await?
        .set_string(
            "value",
            r#"{"schema_version":2,"display_name":"build-box","description":null}"#,
        )
        .await?;
    txn.commit().await?;
    let unsupported = ProviderDb::open(&account, same_name.id())
        .await
        .unwrap_err();
    assert!(
        unsupported
            .to_string()
            .contains("unsupported Provider metadata version")
    );
    assert!(same_name.write_meta(&meta).await.is_err());
    assert_eq!(account.databases().await?.len(), db_count);
    assert_eq!(account.list_keys()?.len(), key_count);
    Ok(())
}

#[tokio::test]
async fn protected_intent_requires_current_admin_even_on_exact_retry() -> Result<()> {
    let (_instance, mut account) = account().await?;
    let session = unindexed_session(&mut account).await?;
    let (_, writer) = actor(&mut account, &session, Permission::Write(10)).await?;
    let (_, reader) = actor(&mut account, &session, Permission::Read).await?;
    let (admin_key, admin) = actor(&mut account, &session, Permission::Admin(10)).await?;
    let intent = intent(&session);

    // A real non-Admin writer can commit ordinary data in this database.
    let txn = writer.new_transaction().await?;
    txn.get_store::<DocStore>("fixture")
        .await?
        .set_string("proof", "written")
        .await?;
    txn.commit().await?;
    let before = session.snapshot().await?;
    for non_admin in [&writer, &reader] {
        assert_eq!(provider_bootstrap::read(non_admin).await?, None);
        assert!(
            provider_bootstrap::initialize(non_admin, &intent)
                .await
                .is_err()
        );
        assert!(
            set_scalar(non_admin, serde_json::to_string(&intent)?)
                .await
                .is_err()
        );
    }
    assert_eq!(session.snapshot().await?, before);
    assert_eq!(provider_bootstrap::read(&session).await?, None);

    provider_bootstrap::initialize(&admin, &intent).await?;
    provider_bootstrap::initialize(&admin, &intent).await?;
    let installed = session.snapshot().await?;
    assert_ne!(installed, before);
    let mut changed = intent.clone();
    changed.providers.clear();
    for different_id in [false, true] {
        if different_id {
            changed.bootstrap_id = Uuid::new_v4();
        }
        let conflict = provider_bootstrap::initialize(&session, &changed)
            .await
            .unwrap_err();
        assert!(
            conflict
                .to_string()
                .contains("conflicting Provider bootstrap intent")
        );
    }
    for non_admin in [&writer, &reader] {
        assert_eq!(
            provider_bootstrap::read(non_admin).await?,
            Some(intent.clone())
        );
        assert!(
            provider_bootstrap::initialize(non_admin, &intent)
                .await
                .is_err()
        );
        assert!(
            provider_bootstrap::initialize(non_admin, &changed)
                .await
                .is_err()
        );
        assert!(
            set_scalar(non_admin, serde_json::to_string(&changed)?)
                .await
                .is_err()
        );
    }
    assert_eq!(session.snapshot().await?, installed);

    set_role(&session, &admin_key, Permission::Write(10)).await?;
    assert_eq!(admin.current_permission().await?, Permission::Write(10));
    assert!(
        provider_bootstrap::initialize(&admin, &intent)
            .await
            .is_err()
    );
    assert_eq!(provider_bootstrap::read(&admin).await?, Some(intent));
    Ok(())
}

#[tokio::test]
async fn malformed_or_mismatched_intent_is_not_an_empty_slot() -> Result<()> {
    let (_instance, mut account) = account().await?;
    let session = unindexed_session(&mut account).await?;
    let valid = intent(&session);
    let before = session.snapshot().await?;

    let mut bad = valid.clone();
    bad.providers.push(bad.providers[0].clone());
    let err = provider_bootstrap::initialize(&session, &bad)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("duplicate Provider DB root"));
    bad.providers[1].provider_db_id = ID::from_dagcbor_bytes(b"another provider");
    let err = provider_bootstrap::initialize(&session, &bad)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("duplicate Provider attachment ID"));
    let mut bad = valid.clone();
    bad.session_db_id = bad.agent_db_id.clone();
    let err = provider_bootstrap::initialize(&session, &bad)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("session root mismatch"));
    let mut bad = valid.clone();
    bad.source_frontier.push(ID::default());
    let err = provider_bootstrap::initialize(&session, &bad)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("empty source frontier entry ID"));
    assert_eq!(session.snapshot().await?, before);

    for (field, bad) in [
        ("agent_db_id", json!("not a native ID")),
        ("bootstrap_id", json!("not a UUID")),
        ("schema_version", json!(2)),
    ] {
        let mut raw = serde_json::to_value(&valid)?;
        raw[field] = bad;
        set_scalar(&session, raw.to_string()).await?;
        let corrupt = session.snapshot().await?;
        assert!(provider_bootstrap::read(&session).await.is_err(), "{field}");
        assert!(
            provider_bootstrap::initialize(&session, &valid)
                .await
                .is_err(),
            "{field}"
        );
        assert_eq!(session.snapshot().await?, corrupt);
    }

    let txn = session.new_transaction().await?;
    txn.get_settings()?
        .as_doc_store()
        .set_string("chaz", "existing settings")
        .await?;
    txn.commit().await?;
    assert!(
        provider_bootstrap::initialize(&session, &valid)
            .await
            .is_err()
    );
    assert_eq!(
        session.get_settings().await?.get_string("chaz").await?,
        "existing settings"
    );
    Ok(())
}

#[tokio::test]
async fn selected_catalog_roots_round_trip_as_inert_intent_after_sqlite_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("providers.db").display()
    );
    let (instance, mut account) = Instance::create_backend(
        Box::new(Sqlite::connect(&url).await?),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let (agent, _) = create_agent_db(
        &mut account,
        "fixture",
        &AgentDbConfig::default(),
        &AgentMeta::default(),
    )
    .await?;
    let session = unindexed_session(&mut account).await?;
    let meta = ProviderMeta::new("build-box", None);
    let (provider, provider_key) = ProviderDb::create(&mut account, &meta).await?;
    let (second, _) = ProviderDb::create(&mut account, &ProviderMeta::new("other", None)).await?;
    for db in [&provider, &second] {
        agent
            .upsert_provider(ProviderRef {
                db_id: db.id().to_string(),
                display_name: db.read_meta().await?.display_name,
                peer_pubkey: None,
                sync_addresses: vec![],
            })
            .await?;
    }
    agent
        .set_default_providers(&[second.id().to_string(), provider.id().to_string()])
        .await?;
    let agent_before = agent.database().snapshot().await?;
    let refs_before = agent.list_session_refs().await?;
    let selected = select_providers(
        &agent.list_providers().await?,
        &agent.read_config().await?.default_providers,
        None,
    )?;
    assert_eq!(selected.len(), 2);
    let intent = ProviderBootstrapIntent {
        schema_version: 1,
        bootstrap_id: Uuid::from_u128(1),
        agent_db_id: agent.id(),
        session_db_id: session.root_id().clone(),
        source_frontier: agent_before.clone().into_tips(),
        providers: selected
            .iter()
            .enumerate()
            .map(|(i, row)| {
                Ok(ProviderBindingIntent {
                    provider_db_id: ID::parse(&row.db_id)?,
                    attachment_id: Uuid::from_u128(i as u128 + 2),
                })
            })
            .collect::<Result<Vec<_>>>()?,
    };
    let settings_before = session.get_settings().await?.get_all().await?;
    provider_bootstrap::initialize(&session, &intent).await?;
    let scalar = format!(
        concat!(
            r#"{{"schema_version":1,"bootstrap_id":"00000000-0000-0000-0000-000000000001","agent_db_id":"{}","session_db_id":"{}","source_frontier":["{}"],"providers":["#,
            r#"{{"provider_db_id":"{}","attachment_id":"00000000-0000-0000-0000-000000000002"}},"#,
            r#"{{"provider_db_id":"{}","attachment_id":"00000000-0000-0000-0000-000000000003"}}]}}"#
        ),
        agent.id(),
        session.root_id(),
        intent.source_frontier[0],
        selected[0].db_id,
        selected[1].db_id,
    );
    let mut expected = settings_before;
    expected.set(INTENT_PATH, scalar.as_str());
    assert_eq!(session.get_settings().await?.get_all().await?, expected);
    let tips = session.get_tip_entries().await?;
    assert_eq!(tips.len(), 1);
    assert_eq!(tips[0].subtrees(), ["_settings"]);
    let delta = Doc::decode(tips[0].data("_settings")?)?;
    let mut expected_delta = Doc::new();
    expected_delta.set(INTENT_PATH, scalar);
    assert_eq!(delta, expected_delta);
    assert_eq!(agent.database().snapshot().await?, agent_before);
    assert_eq!(agent.list_session_refs().await?, refs_before);
    assert!(
        Database::find_sigkeys(&instance, session.root_id(), &provider_key)
            .await?
            .is_empty()
    );

    let provider_id = provider.id().clone();
    let session_id = session.root_id().clone();
    drop((provider, second, agent, session, account, instance));
    let instance = Instance::open_backend(Box::new(Sqlite::connect(&url).await?)).await?;
    let account = instance.login_account("test", PASSWORD).await?;
    let reopened = ProviderDb::open(&account, &provider_id).await?;
    assert_eq!(reopened.id(), &provider_id);
    assert_eq!(reopened.read_meta().await?, meta);
    let session = account.open_database(&session_id).await?;
    assert_eq!(provider_bootstrap::read(&session).await?, Some(intent));
    assert_eq!(session.get_settings().await?.get_all().await?, expected);
    Ok(())
}
