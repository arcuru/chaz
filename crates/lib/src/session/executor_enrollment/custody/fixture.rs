//! Synthetic enrollment for core tests and the local TUI inference fixture.

use super::{
    Database, DatabaseKey, Installation, PublicKey, Unlock,
    route::{Api, Egress, Route},
};
use crate::session::executor_enrollment::PURPOSE;
use anyhow::Result;
use eidetica::auth::{AuthKey, Permission};
use std::path::Path;

pub(super) const TOKEN: &str = "synthetic-slot-value-only";
pub(in crate::session) const BASE: &str = "https://local.example.invalid:8443/v1";
pub(in crate::session) const UNLOCK: Unlock<'static> = Unlock {
    login: "synthetic-login-password",
    store: "synthetic-store-password",
};

pub(in crate::session) async fn enrolled_models(
    path: &Path,
    agent: &Database,
    session: &Database,
    backend: &str,
    api: Api,
    models: &[&str],
) -> Result<Installation> {
    let route = Route {
        backend: backend.into(),
        base: BASE.into(),
        api,
        models: models.iter().map(|s| s.to_string()).collect(),
        egress: Egress::Direct,
    };
    let local = Installation::provision(path, &UNLOCK, agent.root_id(), route, TOKEN).await?;
    enroll(agent, session, &local).await?;
    Ok(local)
}

impl Installation {
    pub(in crate::session) async fn fixture_writer(&self, session: &Database) -> Result<Database> {
        let (signer, _, _) = self.location.reopen(&UNLOCK).await?;
        Ok(session.clone().with_key(DatabaseKey::new(signer)))
    }
}

pub(in crate::session::executor_enrollment) async fn enroll(
    agent: &Database,
    session: &Database,
    installation: &Installation,
) -> Result<()> {
    let key = installation.executor();
    grant(agent, key, Some(PURPOSE), Permission::Read).await?;
    grant(session, key, None, Permission::Write(10)).await
}

pub(in crate::session::executor_enrollment) async fn grant(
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
