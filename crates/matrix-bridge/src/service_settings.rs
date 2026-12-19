//! Pre-login settings for Matrix service clients. Only the designated
//! initializer writes; ordinary startup never falls back to discovery.

use std::fmt::Write as _;

use anyhow::{Context, Result, bail, ensure};
use chaz_core::bridge_db::{BridgeDb, bridge_db_name, create_bridge_db};
use chaz_core::bridge_identity::{BRIDGE_KEY_NAME, ensure_bridge_key};
use chaz_core::{db_kind, session::roots::REFERENCE_NAMESPACE};
use eidetica::auth::{Permission, crypto::PublicKey};
use eidetica::entry::ID;
use eidetica::{AccountSession, Database};

use crate::{MatrixBridgeConfig, MatrixCredentials};

#[cfg(test)]
mod tests;

fn alias(label: &str) -> String {
    // Preserve the exact label, including dots and Unicode. Reference names
    // cannot contain dots; hex of the raw UTF-8 bytes is injective.
    let mut alias = String::from("matrix-settings-");
    for byte in label.bytes() {
        write!(alias, "{byte:02x}").expect("writing to a String cannot fail");
    }
    alias
}

async fn validate(user: &AccountSession, label: &str, db: Database) -> Result<BridgeDb> {
    ensure!(
        user.find_key(db.root_id())?.is_some(),
        "no account key for settings database"
    );
    db.current_permission().await?;
    let at = db.snapshot().await?;
    let name = db
        .new_transaction_at(&at)
        .await?
        .get_settings()?
        .get_name()
        .await?;
    ensure!(
        name == bridge_db_name(label),
        "settings database name does not match the Matrix label"
    );
    let (kind, name) = db_kind::read_marker_at(&db, &at).await?;
    ensure!(
        kind == db_kind::KIND_BRIDGE && name == label,
        "settings database marker does not match the Matrix bridge and label"
    );
    Ok(BridgeDb::from_database(db))
}

fn service_io(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<eidetica::Error>()
        .is_some_and(eidetica::Error::is_io_error)
}

async fn referenced(user: &AccountSession, label: &str) -> Result<Option<BridgeDb>> {
    async {
        match user.open_reference(REFERENCE_NAMESPACE, &alias(label)).await? {
            Some(db) => Ok(Some(validate(user, label, db).await?)),
            None => Ok::<_, anyhow::Error>(None),
        }
    }
    .await
    .map_err(|error| if service_io(&error) {
        anyhow::anyhow!("Matrix settings service I/O failure; check the service and retry")
    } else {
        error.context(format!("Matrix service settings for label {label:?} are unavailable or invalid; restore access or use `settings repair FULL_ID` with the verified original root"))
    })
}

async fn discover(user: &AccountSession, label: &str) -> Result<Option<Database>> {
    let name = bridge_db_name(label);
    let mut found: Option<Database> = None;
    for tracked in user.databases().await? {
        // The SDK's name search skips failed opens and reads. Setup must
        // finish inspection (or refuse) before it can prove absence.
        let db = async {
            let db = user.open_database(&tracked.database_id).await?;
            match db.get_name().await {
                Ok(actual) if actual == name => Ok(Some(db)),
                Ok(_) => Ok(None),
                Err(eidetica::Error::Store(error))
                    if matches!(error.as_ref(), eidetica::store::StoreError::KeyNotFound { store, key }
                        if store == "_settings" && key == "name") => Ok(None),
                Err(error) => Err(error),
            }
        }
        .await
        .with_context(|| format!("cannot inspect tracked database {}; refusing Matrix settings initialization", tracked.database_id))?;
        if let Some(db) = db {
            if let Some(prior) = found {
                bail!(
                    "multiple settings databases for Matrix label {label:?} ({} and {}); use `settings repair FULL_ID` with the verified original root",
                    prior.root_id(),
                    db.root_id()
                );
            }
            found = Some(db);
        }
    }
    Ok(found)
}

fn bridge_identity(user: &AccountSession, cfg: &MatrixBridgeConfig) -> Result<Option<PublicKey>> {
    let keys = user.find_keys_by_display_name(BRIDGE_KEY_NAME);
    if let Some(pin) = &cfg.matrix_bridge_key {
        let key = keys
            .into_iter()
            .find(|key| key.to_string() == *pin)
            .context("matrix_bridge_key does not match a bridge identity in this account")?;
        return Ok(Some(key));
    }
    ensure!(
        keys.len() <= 1,
        "multiple Matrix bridge identity keys; set matrix_bridge_key to the verified original public key"
    );
    Ok(keys.into_iter().next())
}

/// Read the existing bridge identity without provisioning a key.
pub fn existing_identity(user: &AccountSession, cfg: &MatrixBridgeConfig) -> Result<PublicKey> {
    bridge_identity(user, cfg)?.context("Matrix bridge identity is missing; check the Eidetica account or run `settings init` with the bridge stopped")
}

fn resolve_logins(cfg: &MatrixBridgeConfig) -> Result<Vec<(String, MatrixCredentials)>> {
    crate::config::validate_login_ids(&cfg.logins)?;
    cfg.logins
        .iter()
        .map(|entry| {
            ensure!(
                entry.ticket.is_none(),
                "login {} sets `ticket`, an owner-only control; omit it on a service client",
                entry.login.login_id()
            );
            entry.to_credentials()
        })
        .collect()
}

async fn read_credentials(
    db: &BridgeDb,
    id: &str,
    unlock: &str,
) -> Result<Option<MatrixCredentials>> {
    // Decode errors can include values from the decrypted blob. Do not print
    // the underlying error or a diff between stored and configured values.
    db.read_credentials(id, unlock).await.map_err(|error| if service_io(&error) {
        anyhow::anyhow!("Matrix credential service I/O failure; check the service and retry")
    } else { anyhow::anyhow!(
        "cannot read Matrix settings credentials for login {id:?}; check the original unlock password and settings database access"
    ) })
}

/// Run once with an exclusive initializer per service account and label.
/// Adopt a unique legacy root or create only after confirmed absence. Never
/// replace a reference here, and publish a new one only after seeding.
pub async fn initialize(user: &mut AccountSession, cfg: &MatrixBridgeConfig) -> Result<ID> {
    let unlock = cfg.resolve_unlock_password()?;
    let logins = resolve_logins(cfg)?;
    let identity = bridge_identity(user, cfg)?;
    let existing = referenced(user, &cfg.label).await?;
    let publish = existing.is_none();
    let db = match existing {
        Some(db) => db,
        None => match discover(user, &cfg.label).await? {
            Some(db) => validate(user, &cfg.label, db)
                .await
                .context("invalid legacy Matrix settings database; for interrupted creation verify the original log before using `settings finish-creation FULL_ID OWNER_KEY`")?,
            None => {
                let (db, _) = create_bridge_db(user, &cfg.label).await?;
                validate(user, &cfg.label, user.open_database(&db.id()).await?).await?
            }
        },
    };

    let mut changed = Vec::new();
    for (id, creds) in logins {
        if read_credentials(&db, &id, &unlock).await?.as_ref() != Some(&creds) {
            changed.push((id, creds));
        }
    }
    if !changed.is_empty() {
        ensure!(
            db.database().current_permission().await? >= Permission::Write(u32::MAX),
            "Matrix settings initialization requires write access to {}",
            db.id()
        );
    }
    if identity.is_none() {
        ensure_bridge_key(user, BRIDGE_KEY_NAME).await?;
    }
    db.seed_credentials_batch(&changed, &unlock).await?;
    let id = db.id();
    if publish {
        user.set_reference(REFERENCE_NAMESPACE, &alias(&cfg.label), &id)
            .await
            .with_context(|| {
                format!(
                    "could not record Matrix settings root {id}; retry exclusive `settings init`"
                )
            })?;
    }
    Ok(id)
}

/// Complete the old two-commit creation protocol under exclusive setup.
/// The operator must verify both values against the original creation log.
/// Never overwrite metadata or touch an already-used root or its reference.
pub async fn finish_creation(
    user: &AccountSession,
    label: &str,
    id: &ID,
    owner: &str,
) -> Result<()> {
    let key = user
        .find_key(id)?
        .context("no account key for the supplied root")?;
    let name = bridge_db_name(label);
    ensure!(
        key.to_string() == owner && user.key_display_name(&key) == Some(name.as_str()),
        "expected the original bridge database owner key"
    );
    let db = user.open_database(id).await?;
    let at = db.snapshot().await?;
    ensure!(
        at.tips() == std::slice::from_ref(id) && db.current_permission().await?.can_admin(),
        "expected an admin-owned root with only the genesis entry"
    );
    let txn = db.new_transaction_at(&at).await?;
    let meta = txn
        .get_store::<eidetica::store::DocStore>(db_kind::META_STORE)
        .await?;
    ensure!(
        txn.get_settings()?.get_name().await? == name && meta.get_all().await?.is_empty(),
        "expected an unmarked settings root for this label"
    );
    db_kind::stage_marker(&txn, db_kind::KIND_BRIDGE, label).await?;
    txn.commit().await?;
    Ok(())
}

/// Explicitly bind the verified original root. No discovery, provisioning,
/// key generation or credential changes. Requires the same writer exclusion
/// as initialization.
pub async fn repair(user: &AccountSession, label: &str, id: &ID) -> Result<()> {
    ensure!(
        !id.is_empty(),
        "settings repair requires a full database ID"
    );
    validate(user, label, user.open_database(id).await?)
        .await
        .with_context(|| {
            format!("invalid Matrix settings repair target {id} for label {label:?}")
        })?;
    user.set_reference(REFERENCE_NAMESPACE, &alias(label), id)
        .await?;
    Ok(())
}

/// Read-only pre-login path for normal service startup. Credentials are
/// returned in config order, even when several logins share the same root.
pub async fn load(
    user: &AccountSession,
    cfg: &MatrixBridgeConfig,
) -> Result<(ID, PublicKey, Vec<MatrixCredentials>)> {
    let db = referenced(user, &cfg.label).await?.with_context(|| {
        format!("Matrix service settings for label {:?} are not initialized; run `settings init` with the bridge stopped", cfg.label)
    })?;
    let key = existing_identity(user, cfg)?;
    let unlock = cfg.resolve_unlock_password()?;
    let mut credentials = Vec::new();
    for (id, expected) in resolve_logins(cfg)? {
        match read_credentials(&db, &id, &unlock).await? {
            Some(stored) if stored == expected => credentials.push(stored),
            _ => bail!(
                "Matrix settings credentials for login {id:?} are missing or differ from config; run `settings init` with the bridge stopped"
            ),
        }
    }
    Ok((db.id(), key, credentials))
}
