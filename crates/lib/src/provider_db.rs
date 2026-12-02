//! Standalone Provider identity and display metadata. Catalog registration and
//! session access are separate operations.

use crate::db_kind::{DISPLAY_NAME_KEY, KIND_KEY, KIND_PROVIDER, META_STORE};
use anyhow::{Context, Result, ensure};
use eidetica::{AccountSession, Database, PublicKey, crdt::Doc, entry::ID, store::DocStore};
use serde::{Deserialize, Serialize};

const META_KEY: &str = "value";
const SCHEMA_VERSION: u32 = 1;

/// Display metadata, not an operating-key list or a resource grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderMeta {
    pub schema_version: u32,
    pub display_name: String,
    pub description: Option<String>,
}

impl ProviderMeta {
    pub fn new(display_name: impl Into<String>, description: Option<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            display_name: display_name.into(),
            description,
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == SCHEMA_VERSION,
            "unsupported Provider metadata version"
        );
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct ProviderDb {
    database: Database,
}

impl ProviderDb {
    /// Explicitly create a fresh identity with a fresh native Admin key, even
    /// if the account already hosts a Provider with this display name.
    pub async fn create(
        user: &mut AccountSession,
        meta: &ProviderMeta,
    ) -> Result<(Self, PublicKey)> {
        meta.validate()?;
        let json = serde_json::to_string(meta)?;
        let name = format!("provider:{}", meta.display_name);
        let key = user.add_private_key(Some(&name)).await?;
        let mut settings = Doc::new();
        settings.set("name", name);
        let database = user
            .create_database_with_init(settings, &key, async |txn| {
                let store = txn.get_store::<DocStore>(META_STORE).await?;
                store.set_string(KIND_KEY, KIND_PROVIDER).await?;
                stage_meta(&store, &meta.display_name, json).await
            })
            .await?;
        Ok((Self { database }, key))
    }

    /// Open exactly this root using the account's native key mapping. An
    /// absent, inaccessible or invalid Provider is never replaced by a new DB.
    pub async fn open(user: &AccountSession, root: &ID) -> Result<Self> {
        ensure!(!root.is_empty(), "empty Provider DB root");
        Self::from_database(user.open_database(root).await?, root).await
    }

    /// Validate an already-opened handle (e.g. opened with an explicit native key).
    pub async fn from_database(database: Database, expected_root: &ID) -> Result<Self> {
        ensure!(
            !expected_root.is_empty() && database.root_id() == expected_root,
            "Provider DB root mismatch"
        );
        let provider = Self { database };
        provider.read_meta().await?;
        Ok(provider)
    }

    pub fn id(&self) -> &ID {
        self.database.root_id()
    }

    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Read Provider metadata with native Read or higher.
    pub async fn read_meta(&self) -> Result<ProviderMeta> {
        self.database.current_permission().await?;
        let txn = self.database.new_transaction().await?;
        read_meta_in(&txn.get_store::<DocStore>(META_STORE).await?).await
    }

    /// Update display metadata with native Write or higher, preserving kind
    /// and auth. An unreadable or unsupported current record is not replaced.
    pub async fn write_meta(&self, meta: &ProviderMeta) -> Result<()> {
        meta.validate()?;
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<DocStore>(META_STORE).await?;
        read_meta_in(&store).await?;
        stage_meta(&store, &meta.display_name, serde_json::to_string(meta)?).await?;
        txn.commit().await?;
        Ok(())
    }
}

async fn read_meta_in(store: &DocStore) -> Result<ProviderMeta> {
    ensure!(
        store.get_string(KIND_KEY).await? == KIND_PROVIDER,
        "not a Provider DB"
    );
    let meta: ProviderMeta = serde_json::from_str(&store.get_string(META_KEY).await?)
        .context("invalid Provider metadata")?;
    meta.validate()?;
    Ok(meta)
}

async fn stage_meta(store: &DocStore, display_name: &str, json: String) -> eidetica::Result<()> {
    store.set_string(DISPLAY_NAME_KEY, display_name).await?;
    store.set_string(META_KEY, json).await
}
