//! Admin-protected setup intent. No membership, issuance proof or runtime effect.

use anyhow::{Context, Result, ensure};
use eidetica::{Database, crdt::doc::Value, entry::ID, store::SettingsStore};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

const SCHEMA_VERSION: u32 = 1;
const PATH: &str = "chaz.provider_bootstrap";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderBindingIntent {
    pub provider_db_id: ID,
    pub attachment_id: Uuid,
}

/// Records the chosen set in selection order. These IDs are not evidence of
/// AgentDB issuance, resource authority, or authenticated participation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderBootstrapIntent {
    pub schema_version: u32,
    pub bootstrap_id: Uuid,
    pub agent_db_id: ID,
    pub session_db_id: ID,
    pub source_frontier: Vec<ID>,
    pub providers: Vec<ProviderBindingIntent>,
}

impl ProviderBootstrapIntent {
    fn validate(&self, session_root: &ID) -> Result<()> {
        ensure!(
            self.schema_version == SCHEMA_VERSION,
            "unsupported Provider bootstrap intent version"
        );
        ensure!(
            !self.session_db_id.is_empty() && &self.session_db_id == session_root,
            "Provider bootstrap session root mismatch"
        );
        ensure!(!self.agent_db_id.is_empty(), "empty Agent DB root");
        ensure!(
            !self.source_frontier.iter().any(ID::is_empty),
            "empty source frontier entry ID"
        );
        let mut roots = HashSet::new();
        let mut attachments = HashSet::new();
        for provider in &self.providers {
            ensure!(
                !provider.provider_db_id.is_empty(),
                "empty Provider DB root"
            );
            ensure!(
                roots.insert(&provider.provider_db_id),
                "duplicate Provider DB root"
            );
            ensure!(
                attachments.insert(provider.attachment_id),
                "duplicate Provider attachment ID"
            );
        }
        Ok(())
    }
}

/// Read the intent, if present, through a session handle with native Read or higher.
/// Invalid stored data is an error, not an absent intent.
pub async fn read(session: &Database) -> Result<Option<ProviderBootstrapIntent>> {
    session.current_permission().await?;
    read_in(&session.get_settings().await?, session.root_id()).await
}

/// Record an absent intent, or accept an identical retry. Both require current
/// native session Admin. This is a check against the locally observed settings
/// in one transaction, not a distributed compare-and-set: callers must not
/// initialize the same session concurrently.
pub async fn initialize(session: &Database, intent: &ProviderBootstrapIntent) -> Result<()> {
    intent.validate(session.root_id())?;
    let txn = session.new_transaction().await?;
    ensure!(
        session.current_permission().await?.can_admin(),
        "Provider bootstrap intent requires current session Admin"
    );
    let settings = txn.get_settings()?;
    if let Some(existing) = read_in(&settings, session.root_id()).await? {
        ensure!(
            &existing == intent,
            "conflicting Provider bootstrap intent: {} already recorded",
            existing.bootstrap_id
        );
        return Ok(());
    }
    settings
        .as_doc_store()
        .set_string(PATH, serde_json::to_string(intent)?)
        .await?;
    txn.commit().await?;
    Ok(())
}

async fn read_in(
    settings: &SettingsStore,
    session_root: &ID,
) -> Result<Option<ProviderBootstrapIntent>> {
    let doc = settings.as_doc_store().get_all().await?;
    // A dotted-path write would replace a non-document namespace, not add
    // a child. Never turn incompatible existing settings into an empty slot.
    if let Some(chaz) = doc.get("chaz") {
        ensure!(
            matches!(chaz, Value::Doc(doc) if !doc.is_atomic()),
            "invalid chaz settings namespace"
        );
    }
    let Some(value) = doc.get(PATH) else {
        return Ok(None);
    };
    let json = value
        .as_text()
        .context("Provider bootstrap intent is not a JSON string")?;
    let intent: ProviderBootstrapIntent =
        serde_json::from_str(json).context("invalid Provider bootstrap intent")?;
    intent.validate(session_root)?;
    Ok(Some(intent))
}
