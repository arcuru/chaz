//! Disposable, single-connection installation. The caller controls the local
//! parent directory and supplies both passwords out of band. Never hand this
//! instance to sync, a service or an application login. No replacement, path
//! discovery, migration, or recovery of orphaned imports here.

use super::{Database, DatabaseKey, ID, Instance, PrivateKey, PublicKey, require_enrollment};
use anyhow::{Result, ensure};
use eidetica::{
    NewAccount, Transaction,
    backend::database::Sqlite,
    crdt::Doc,
    store::{DocStore, PasswordStore},
};
use route::{Request, Route};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

#[cfg(any(test, feature = "tui-inference-fixture"))]
pub(in crate::session) mod fixture;
pub(crate) mod route;

const LOGIN: &str = "executor";
const BINDING: &str = "binding_v1";
const SLOT: &str = "slot_v1";

pub(crate) struct Unlock<'a> {
    pub login: &'a str,
    pub store: &'a str,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Binding {
    agent: String,
    executor: String,
    route: Route,
}

/// Local custody receipt, not a shared descriptor. Only issued after reading
/// back both stores and the dedicated signer from a new embedded instance.
pub(crate) struct Installation {
    location: Location,
    #[cfg(test)]
    stub: tests::Recorder,
}

struct Location {
    dir: PathBuf,
    root: ID,
    executor: PublicKey,
}

// Don't propagate backend errors (paths, serialized values) to callers.
#[derive(Debug, thiserror::Error)]
#[error("executor custody unavailable")]
pub(crate) struct Unavailable;

fn sqlite_url(dir: &Path, mode: &str) -> Result<String> {
    // Avoid URL interpretation of local paths, including SQLite options.
    let path = dir.to_str().ok_or(Unavailable)?;
    ensure!(
        dir.is_absolute()
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b)),
        Unavailable
    );
    Ok(format!("sqlite://{path}/private.db?mode={mode}"))
}

async fn read(tx: &Transaction, name: &str, password: &str) -> Result<String> {
    let mut store = tx.get_store::<PasswordStore<DocStore>>(name).await?;
    store.open(password)?;
    Ok(store.inner().await?.get_string("value").await?)
}

impl Installation {
    pub(crate) fn executor(&self) -> &PublicKey {
        &self.location.executor
    }

    #[cfg(test)]
    pub(crate) fn lookups(&self) -> usize {
        self.stub.lookups()
    }

    /// One fresh signer, one immutable local approval. A failed import leaves
    /// the directory reserved for inspection, never a usable receipt.
    pub(crate) async fn provision(
        dir: &Path,
        unlock: &Unlock<'_>,
        agent: &ID,
        route: Route,
        token: &str,
    ) -> Result<Self, Unavailable> {
        let (location, binding) = Location::persist(dir, unlock, agent, route, token)
            .await
            .map_err(|_| Unavailable)?;
        location
            .confirm(unlock, binding, token)
            .await
            .map_err(|_| Unavailable)
    }
}

impl Location {
    async fn persist(
        dir: &Path,
        unlock: &Unlock<'_>,
        agent: &ID,
        route: Route,
        token: &str,
    ) -> Result<(Self, Binding)> {
        ensure!(
            route.valid() && !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
            Unavailable
        );
        ensure!(
            !unlock.login.is_empty() && !unlock.store.is_empty() && unlock.login != unlock.store,
            Unavailable
        );
        let url = sqlite_url(dir, "rwc")?;
        fs::DirBuilder::new().mode(0o700).create(dir)?;
        let (instance, mut local) = Instance::create_backend_with_device_key_dir(
            Box::new(Sqlite::connect(&url).await?),
            NewAccount::with_password(LOGIN, unlock.login),
            dir,
        )
        .await?;
        let executor = local.add_private_key(None).await?;
        let binding = Binding {
            agent: agent.to_string(),
            executor: executor.to_string(),
            route,
        };
        let json = serde_json::to_string(&binding)?;
        // Bypass Account DB registration. The installation's local owner,
        // not the shared executor signer, administers the private root.
        let owner = local.get_signing_key(&local.get_default_key()?)?;
        let db = Database::create_with_init(
            &instance,
            DatabaseKey::new(owner),
            Doc::new(),
            async |tx| {
                for (name, value) in [(BINDING, json.as_str()), (SLOT, token)] {
                    let mut store = tx.get_store::<PasswordStore<DocStore>>(name).await?;
                    store.initialize(unlock.store, Doc::new()).await?;
                    store.inner().await?.set_string("value", value).await?;
                }
                Ok(())
            },
        )
        .await?;
        Ok((
            Self {
                dir: dir.to_owned(),
                root: db.root_id().clone(),
                executor,
            },
            binding,
        ))
    }

    async fn confirm(
        self,
        unlock: &Unlock<'_>,
        binding: Binding,
        token: &str,
    ) -> Result<Installation> {
        let (_, tx, restored) = self.reopen(unlock).await?;
        ensure!(
            restored == binding && read(&tx, SLOT, unlock.store).await? == token,
            Unavailable
        );
        Ok(Installation {
            location: self,
            #[cfg(test)]
            stub: Default::default(),
        })
    }

    async fn reopen(&self, unlock: &Unlock<'_>) -> Result<(PrivateKey, Transaction, Binding)> {
        let backend = Sqlite::connect(&sqlite_url(&self.dir, "rw")?).await?;
        let instance =
            Instance::open_backend_with_device_key_dir(Box::new(backend), &self.dir).await?;
        let local = instance.login_account(LOGIN, unlock.login).await?;
        let signer = local.get_signing_key(&self.executor)?;
        let owner = local.get_signing_key(&local.get_default_key()?)?;
        let db = Database::open(&instance, &self.root)
            .await?
            .with_key(DatabaseKey::new(owner));
        // Both encrypted subtrees belong to this exact genesis. No later
        // writes, even by the local owner, can redirect an existing slot.
        let at = db.snapshot().await?;
        ensure!(
            at.tips() == std::slice::from_ref(&self.root)
                && db.verify_entry_signature(&self.root).await?,
            Unavailable
        );
        let tx = db.new_transaction_at(&at).await?;
        let binding: Binding = serde_json::from_str(&read(&tx, BINDING, unlock.store).await?)?;
        ensure!(
            binding.executor == self.executor.to_string() && signer.public_key() == self.executor,
            Unavailable
        );
        Ok((signer, tx, binding))
    }
}

impl Installation {
    /// A positive observation is not permission to dispatch. No transport,
    /// credential export, fallback or cache. Re-evaluate on every attempt.
    pub(crate) async fn check(
        &self,
        unlock: &Unlock<'_>,
        shared: &Instance,
        agent: &ID,
        session: &ID,
        request: &Request<'_>,
    ) -> Result<(), Unavailable> {
        self.observe(unlock, shared, agent, session, request)
            .await
            .map_err(|_| Unavailable)
    }

    async fn observe(
        &self,
        unlock: &Unlock<'_>,
        shared: &Instance,
        agent: &ID,
        session: &ID,
        request: &Request<'_>,
    ) -> Result<()> {
        let (signer, tx, binding) = self.location.reopen(unlock).await?;
        ensure!(
            binding.agent == agent.to_string() && binding.route.allows(request),
            Unavailable
        );
        require_enrollment(shared, agent, session, self.executor(), &signer).await?;
        let token = self.read_slot(&tx, unlock).await?;
        ensure!(!token.is_empty(), Unavailable);
        #[cfg(test)]
        self.stub.record(&token);
        Ok(())
    }

    async fn read_slot(&self, tx: &Transaction, unlock: &Unlock<'_>) -> Result<String> {
        #[cfg(test)]
        self.stub.lookup();
        read(tx, SLOT, unlock.store).await
    }
}

#[cfg(test)]
pub(in crate::session) mod tests;
