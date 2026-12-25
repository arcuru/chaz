//! Local enrollment observation only. Not dispatch authority: these two views
//! aren't atomic, don't prove freshness across peers, and say nothing about
//! endpoint custody, pinned inputs, attempt ownership or cancellation.

use crate::db_kind::{KIND_AGENT, KIND_SESSION, read_marker_at};
use anyhow::{Context, Result, ensure};
use eidetica::{
    Database, Instance,
    auth::{
        Permission, SigKey,
        crypto::{PrivateKey, PublicKey},
    },
    database::DatabaseKey,
    entry::ID,
};

pub(crate) mod custody;

const PURPOSE: &str = "chaz-executor-v1";

#[cfg(test)]
pub(crate) async fn enroll_fixture(
    agent: &Database,
    session: &Database,
    installation: &custody::Installation,
) -> Result<()> {
    let key = installation.executor();
    tests::grant(agent, key, Some(PURPOSE), Permission::Read).await?;
    tests::grant(session, key, None, Permission::Write(10)).await
}

/// Roots and expected key come from trusted local selection, never a job or
/// roster label. The installation must provision a fresh, exclusive signer;
/// public grants alone cannot attest to key isolation.
pub(crate) async fn require_enrollment(
    instance: &Instance,
    agent_root: &ID,
    session_root: &ID,
    expected: &PublicKey,
    signer: &PrivateKey,
) -> Result<()> {
    ensure!(
        instance.remote_connection().is_none(),
        "embedded instance required"
    );
    ensure!(&signer.public_key() == expected, "wrong executor signer");
    let agent = Database::open(instance, agent_root)
        .await?
        .with_key(DatabaseKey::new(signer.clone()));
    let at = agent.snapshot().await?;
    ensure!(
        read_marker_at(&agent, &at).await?.0 == KIND_AGENT,
        "not an Agent"
    );
    let grant = agent
        .new_transaction_at(&at)
        .await?
        .get_settings()?
        .get_auth_key(expected)
        .await?;
    ensure!(
        grant.is_active()
            && grant.permissions() == &Permission::Read
            && grant.name() == Some(PURPOSE),
        "missing direct executor enrollment"
    );

    // create_agent_db uses the Agent's own key at genesis. Don't substitute
    // a local reader key from the hosted index for that membership identity.
    let root = agent.get_entry(agent_root).await?;
    let member = root
        .auth()
        .key
        .hint()
        .pubkey
        .as_ref()
        .context("missing Agent identity")?;
    ensure!(
        member != expected
            && root.auth().key == SigKey::from_pubkey(member)
            && agent.verify_entry_signature(agent_root).await?,
        "invalid Agent identity"
    );

    let session = Database::open(instance, session_root)
        .await?
        .with_key(DatabaseKey::new(signer.clone()));
    let at = session.snapshot().await?;
    ensure!(
        read_marker_at(&session, &at).await?.0 == KIND_SESSION,
        "not a Session"
    );
    let auth = session
        .new_transaction_at(&at)
        .await?
        .get_settings()?
        .auth_snapshot()
        .await?;
    for key in [member, expected] {
        let grant = auth.get_key_by_pubkey(key)?;
        ensure!(
            grant.is_active() && matches!(grant.permissions(), Permission::Write(_)),
            "missing direct Session Write"
        );
    }
    let roster = super::try_read_meta_at(&session, &at).await?.agents;
    let id = agent_root.to_string();
    ensure!(
        roster.iter().any(|entry| entry.db_id == id),
        "Agent not attached"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_db::AgentDb,
        executor_db::{self, ExecutorJob},
        session::{
            jobs::JobState,
            test_helpers::{make_agent_entry, make_registry},
        },
    };
    use eidetica::auth::{AuthKey, crypto::generate_keypair};

    pub(super) async fn grant(
        db: &Database,
        key: &PublicKey,
        name: Option<&str>,
        permission: Permission,
    ) -> Result<()> {
        let txn = db.new_transaction().await?;
        txn.get_settings()?
            .set_auth_key(key, AuthKey::active(name, permission))
            .await?;
        txn.commit().await?;
        Ok(())
    }

    #[tokio::test]
    async fn revocation_survives_reopen_without_revoking_other_executor_or_session_write()
    -> Result<()> {
        let (instance, registry) = make_registry().await;
        let (_, session) = registry.create_session(Some("room")).await?;
        let entry = make_agent_entry(&registry, "alpha").await;
        let agent = registry
            .user
            .lock()
            .await
            .open_database(&entry.db_id)
            .await?;
        let (x, px) = generate_keypair();
        let (y, py) = generate_keypair();
        let check = |key, signer| {
            require_enrollment(&instance, agent.root_id(), session.root_id(), key, signer)
        };
        for key in [&px, &py] {
            grant(&agent, key, Some(PURPOSE), Permission::Read).await?;
            grant(&session, key, None, Permission::Write(10)).await?;
        }
        assert!(check(&px, &x).await.is_err());
        registry
            .attach_agent_to_session(&session.root_id().to_string(), &entry)
            .await?;
        let before = session.snapshot().await?;
        check(&px, &x).await?;
        check(&py, &y).await?;
        assert!(check(&px, &y).await.is_err());
        let txn = agent.new_transaction().await?;
        txn.get_settings()?.revoke_auth_key(&px).await?;
        txn.commit().await?;
        // Each observation reopens both roots, even with the same signer.
        assert!(check(&px, &x).await.is_err());
        check(&py, &y).await?;
        assert_eq!(session.snapshot().await?, before);
        assert!(
            session
                .get_settings()
                .await?
                .get_auth_key(&px)
                .await?
                .is_active()
        );
        let txn = session.new_transaction().await?;
        txn.get_settings()?.revoke_auth_key(&entry.pubkey).await?;
        txn.commit().await?;
        assert!(check(&py, &y).await.is_err(), "stale roster");
        Ok(())
    }

    #[tokio::test]
    async fn purpose_pointer_and_delegation_cannot_replace_direct_grants() -> Result<()> {
        let (instance, registry) = make_registry().await;
        let (_, session) = registry.create_session(Some("room")).await?;
        let entry = make_agent_entry(&registry, "alpha").await;
        registry
            .attach_agent_to_session(&session.root_id().to_string(), &entry)
            .await?;
        let agent = registry
            .user
            .lock()
            .await
            .open_database(&entry.db_id)
            .await?;
        let (x, px) = generate_keypair();
        let check = || require_enrollment(&instance, agent.root_id(), session.root_id(), &px, &x);
        grant(&agent, &px, Some(PURPOSE), Permission::Read).await?;
        assert!(check().await.is_err(), "delegation alone");
        grant(&session, &px, None, Permission::Admin(10)).await?;
        assert!(check().await.is_err(), "no Session Admin substitution");
        grant(&session, &px, None, Permission::Write(10)).await?;
        check().await?;
        let other = make_agent_entry(&registry, "beta").await;
        let other_db = registry
            .user
            .lock()
            .await
            .open_database(&other.db_id)
            .await?;
        grant(&other_db, &px, Some(PURPOSE), Permission::Read).await?;
        assert!(
            require_enrollment(&instance, &other.db_id, session.root_id(), &px, &x)
                .await
                .is_err()
        );
        grant(&agent, &px, Some("client"), Permission::Read).await?;
        assert!(check().await.is_err(), "ordinary client");
        // Even a persisted queue row claiming this key isn't enrollment.
        let (queue, _) = executor_db::ensure(
            &mut *registry.user.lock().await,
            &AgentDb::from_database(agent.clone()),
            &entry.pubkey,
        )
        .await?;
        executor_db::record(
            &queue,
            ExecutorJob {
                session_db_id: session.root_id().to_string(),
                parent_session_db_id: "parent".into(),
                agent_db_id: entry.db_id.to_string(),
                executor_pubkey: px.to_string(),
                last_recorded: JobState::Queued,
            },
        )
        .await?;
        assert!(
            check().await.is_err(),
            "ordinary client with executor pointer"
        );
        for permission in [Permission::Write(10), Permission::Admin(10)] {
            grant(&agent, &px, Some(PURPOSE), permission).await?;
            assert!(check().await.is_err(), "label alone");
        }
        Ok(())
    }
}
