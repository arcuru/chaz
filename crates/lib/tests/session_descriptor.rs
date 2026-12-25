//! An integration target links ordinary chaz-core (without its `cfg(test)`
//! alias-settings reader). Author only synthetic data in disposable databases.

#[path = "support/session_descriptor.rs"]
mod wire;

use anyhow::Result;
use chaz_core::session::{
    ConversationError, HistoryRead, Session, try_read_meta_from_db, update_meta_on_db,
};
use eidetica::{
    AccountSession, Database, Instance, NewAccount, Snapshot, Transaction,
    backend::database::{InMemory, Sqlite},
    crdt::Doc,
    entry::ID,
    store::DocStore,
};

const STORE: &str = "conversation_contract_v1";
const PASSWORD: &str = "test-password";

// Register the real wire type; a plain DocStore registration would test a
// Store type mismatch instead of the required capability check.
struct DescriptorStore(DocStore);

impl eidetica::Registered for DescriptorStore {
    fn type_id() -> &'static str {
        "chaz/conversation-contract:v1"
    }
}

#[async_trait::async_trait]
impl eidetica::Store for DescriptorStore {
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

async fn fresh_session(account: &mut AccountSession) -> Result<Database> {
    Ok(account
        .create_database(Doc::new(), &account.get_default_key()?)
        .await?)
}

async fn author(db: &Database, descriptor: &(String, String)) -> Result<Snapshot> {
    let txn = db.new_transaction().await?;
    let store = txn.get_store::<DescriptorStore>(STORE).await?;
    store.0.set(&descriptor.0, descriptor.1.as_str()).await?;
    Ok(Snapshot::from([txn.commit().await?]))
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
