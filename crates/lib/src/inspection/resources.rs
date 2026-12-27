//! Resource configuration and locally observable direct grants, not runtime usage.

use eidetica::auth::{AuthError, crypto::PublicKey};
use eidetica::entry::ID;
use eidetica::store::{DocStore, StoreError, Table};
use eidetica::{AccountSession, Database, Snapshot, Transaction};
use serde::{Serialize, de::DeserializeOwned};

use super::{ReadFailure, open_local};
use crate::agent_db::{
    AgentDbConfig, MEMORY_BANKS_STORE, MemoryBankRef, SKILL_BANKS_STORE, SkillBankRef,
};
use crate::db_kind;

const BANK_REF_LIMIT: usize = 32;

/// Personal skill counts are omitted: the snapshot-bound Table API fetches
/// skill bodies with their metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Resources {
    pub memory_banks: BankRefs,
    pub skill_banks: BankRefs,
    /// Count only: provider defaults are neither attachments nor grants.
    pub configured_provider_defaults: usize,
}

/// Counts for one bounded page of configured references, not unique databases.
/// Each counted ref lands in exactly one outcome bucket; write includes read
/// access and is counted only in `verified_direct_write`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BankRefs {
    pub configured: usize,
    pub verified_direct_read: usize,
    pub verified_direct_write: usize,
    pub denied: usize,
    pub unavailable: usize,
    pub invalid: usize,
    /// More refs exist, or the ref table could not be scanned.
    pub incomplete: bool,
}

pub(super) async fn resources(
    user: &AccountSession,
    agent: &Database,
    at: &Snapshot,
    cfg: &AgentDbConfig,
) -> Resources {
    let configured_provider_defaults = cfg.default_providers.len();
    let Ok(txn) = agent.new_transaction_at(at).await else {
        let incomplete = BankRefs {
            incomplete: true,
            ..Default::default()
        };
        return Resources {
            memory_banks: incomplete,
            skill_banks: incomplete,
            configured_provider_defaults,
        };
    };
    let key = user
        .tracked_database(agent.root_id())
        .await
        .map_err(ReadFailure::from)
        .and_then(|tracked| {
            tracked
                .map(|row| row.key_id)
                .ok_or(ReadFailure::Unavailable)
        });
    Resources {
        memory_banks: bank_refs::<MemoryBankRef>(
            user,
            &txn,
            key.as_ref(),
            MEMORY_BANKS_STORE,
            // Explicit recall also accepts legacy Agent-as-bank references.
            &[db_kind::KIND_BANK, db_kind::KIND_AGENT],
            |row| &row.db_id,
        )
        .await,
        skill_banks: bank_refs::<SkillBankRef>(
            user,
            &txn,
            key.as_ref(),
            SKILL_BANKS_STORE,
            &[db_kind::KIND_SKILL_BANK],
            |row| &row.db_id,
        )
        .await,
        configured_provider_defaults,
    }
}

async fn bank_refs<T: Serialize + DeserializeOwned + Clone + Send + Sync>(
    user: &AccountSession,
    txn: &Transaction,
    agent_key: Result<&PublicKey, &ReadFailure>,
    store: &str,
    kinds: &[&str],
    root: impl Fn(&T) -> &str,
) -> BankRefs {
    let page = async {
        txn.get_store::<Table<T>>(store)
            .await?
            .scan_page(None, BANK_REF_LIMIT)
            .await
    }
    .await;
    let Ok(page) = page else {
        return BankRefs {
            incomplete: true,
            ..Default::default()
        };
    };
    let mut counts = BankRefs {
        configured: page.rows.len(),
        incomplete: page.next.is_some(),
        ..Default::default()
    };
    for (_, row) in page.rows {
        match direct_write(user, agent_key, root(&row), kinds).await {
            Ok(true) => counts.verified_direct_write += 1,
            Ok(false) => counts.verified_direct_read += 1,
            Err(ReadFailure::Denied) => counts.denied += 1,
            Err(ReadFailure::Unavailable | ReadFailure::Stale) => counts.unavailable += 1,
            Err(ReadFailure::Invalid) => counts.invalid += 1,
        }
    }
    counts
}

/// Returns whether an active direct grant includes write. The independent open
/// is inspection authority only; it does not grant the Agent access.
async fn direct_write(
    user: &AccountSession,
    agent_key: Result<&PublicKey, &ReadFailure>,
    root: &str,
    kinds: &[&str],
) -> Result<bool, ReadFailure> {
    let root = ID::parse(root).map_err(|_| ReadFailure::Invalid)?;
    if root.is_empty() {
        return Err(ReadFailure::Invalid);
    }
    let key = agent_key.map_err(|failure| *failure)?;
    let (bank, at) = open_local(user, &root).await?;
    let txn = bank.new_transaction_at(&at).await?;
    let kind = txn
        .get_store::<DocStore>(db_kind::META_STORE)
        .await?
        .get_string(db_kind::KIND_KEY)
        .await
        .map_err(|error| match error {
            eidetica::Error::Store(ref store)
                if matches!(
                    store.as_ref(),
                    StoreError::KeyNotFound { .. } | StoreError::TypeMismatch { .. }
                ) =>
            {
                ReadFailure::Invalid
            }
            other => other.into(),
        })?;
    if !kinds.contains(&kind.as_str()) {
        return Err(ReadFailure::Invalid);
    }
    // As in check_index_grant, do not resolve fallback or delegated access.
    let grant = txn
        .get_settings()?
        .get_auth_key(key)
        .await
        .map_err(|error| match error {
            eidetica::Error::Auth(auth) => match auth.as_ref() {
                AuthError::KeyNotFound { .. } => ReadFailure::Denied,
                AuthError::InvalidKeyFormat { .. } => ReadFailure::Invalid,
                _ => eidetica::Error::Auth(auth).into(),
            },
            other => other.into(),
        })?;
    if !grant.is_active() {
        return Err(ReadFailure::Denied);
    }
    Ok(grant.permissions().can_write())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_db::{BankPermission, SKILLS_STORE, Skill, create_agent_db};
    use crate::memory_bank_db::create_memory_bank;
    use eidetica::auth::types::{AuthKey, Permission};
    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};

    #[tokio::test]
    async fn resources_report_direct_grants_at_local_bank_frontiers() {
        const SENTINEL: &str = "private-inspection-sentinel";
        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("test", "test-password"),
        )
        .await
        .unwrap();
        let cfg = AgentDbConfig {
            default_providers: vec![SENTINEL.into()],
            ..Default::default()
        };
        let (agent, agent_key) = create_agent_db(&mut user, SENTINEL, &cfg, &Default::default())
            .await
            .unwrap();
        let (bank, _) = create_memory_bank(&mut user, SENTINEL, &Default::default())
            .await
            .unwrap();
        let bank_id = bank.id().to_string();
        agent
            .attach_memory_bank(MemoryBankRef {
                name: SENTINEL.into(),
                db_id: bank_id.clone(),
                permission: BankPermission::Write,
            })
            .await
            .unwrap();
        agent
            .attach_skill_bank(SkillBankRef {
                name: SENTINEL.into(),
                db_id: bank_id.clone(), // The independently readable DB is not a skill bank.
                permission: BankPermission::Write,
            })
            .await
            .unwrap();
        let db = agent.database();
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<Table<Skill>>(SKILLS_STORE)
            .await
            .unwrap()
            .insert(Skill {
                name: SENTINEL.into(),
                description: SENTINEL.into(),
                body: SENTINEL.into(),
                timestamp: chrono::Utc::now(),
                tags: vec![],
            })
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let at = db.snapshot().await.unwrap();
        let (cfg, _) = agent.read_config_bound(&at).await.unwrap();
        // Ref inspection must use the supplied Agent frontier, not today's list.
        assert!(agent.detach_memory_bank(SENTINEL).await.unwrap());
        let denied = BankRefs {
            configured: 1,
            denied: 1,
            ..Default::default()
        };
        assert_eq!(resources(&user, db, &at, &cfg).await.memory_banks, denied);

        let txn = bank.database().new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_auth_key(&agent_key, AuthKey::active(None, Permission::Write(10)))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let written = resources(&user, db, &at, &cfg).await;
        assert_eq!(written.memory_banks.configured, 1);
        assert_eq!(written.memory_banks.verified_direct_write, 1);
        assert_eq!(written.skill_banks.invalid, 1);
        assert_eq!(written.configured_provider_defaults, 1);

        let txn = bank.database().new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_auth_key(&agent_key, AuthKey::active(None, Permission::Read))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let narrowed = resources(&user, db, &at, &cfg).await;
        assert_eq!(
            narrowed.memory_banks,
            BankRefs {
                configured: 1,
                verified_direct_read: 1,
                ..Default::default()
            }
        );

        let txn = bank.database().new_transaction().await.unwrap();
        let settings = txn.get_settings().unwrap();
        settings.revoke_auth_key(&agent_key).await.unwrap();
        settings
            .set_global_auth_key(AuthKey::active(None, Permission::Read))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let revoked = resources(&user, db, &at, &cfg).await;
        assert_eq!(revoked.memory_banks, denied);
        for summary in [written, narrowed, revoked] {
            let debug = format!("{summary:?}");
            assert!(!debug.contains(SENTINEL));
            assert!(!debug.contains(&bank_id));
        }
    }
}
