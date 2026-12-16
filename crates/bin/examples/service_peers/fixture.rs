//! Two independent Eidetica owners with signed Unix clients and loopback HTTP sync.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use eidetica::account::{AccountSession, types::SyncSettings};
use eidetica::auth::{AuthKey, Permission};
use eidetica::backend::{BackendError, database::Sqlite};
use eidetica::service::ServiceServer;
use eidetica::sync::{SyncError, transports::http::HttpTransport};
use eidetica::{Database, Error, Instance, NewAccount};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

const PASSWORD: &str = "test-password";
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_DELAY: Duration = Duration::from_millis(20);

struct Service {
    shutdown: watch::Sender<()>,
    task: JoinHandle<eidetica::Result<()>>,
}

pub struct Peer {
    pub owner: Instance,
    pub socket: PathBuf,
    pub name: String,
    storage: PathBuf,
    service: Option<Service>,
}

impl Peer {
    /// Create a new peer under an existing disposable directory, using `name` as its login.
    pub async fn start(dir: &Path, name: &str) -> Result<Self> {
        let dir = dir.canonicalize()?.join(name);
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let storage = dir.join("peer.sqlite");
        let socket = dir.join("service.sock");
        let (owner, _) = Instance::create_backend(
            Box::new(Sqlite::open(&storage).await?),
            NewAccount::with_password(name, PASSWORD),
        )
        .await?;
        let service = Self::serve(&owner, &socket, "127.0.0.1:0").await?;
        Ok(Self {
            owner,
            socket,
            name: name.to_owned(),
            storage,
            service: Some(service),
        })
    }

    /// Reopen the SQLite backend and rebind both endpoints. Drop local owner,
    /// account and database clones first: they can keep the SQLite claim alive.
    /// Existing Unix clients must reconnect.
    pub async fn restart(mut self) -> Result<Self> {
        let address = self
            .owner
            .sync()
            .context("peer sync is not enabled")?
            .get_server_address_for("http")
            .await?;
        let device = self.owner.id();
        self.shutdown().await?;
        drop(self.owner);
        let deadline = Instant::now() + LIFECYCLE_TIMEOUT;
        let backend = loop {
            match Sqlite::open(&self.storage).await {
                Err(Error::Backend(error))
                    if matches!(*error, BackendError::StorageAlreadyOwned { .. })
                        && Instant::now() < deadline =>
                {
                    sleep(RETRY_DELAY).await;
                }
                result => break result.context("reopen peer SQLite; drop old owner handles")?,
            }
        };
        self.owner = Instance::open_backend(Box::new(backend)).await?;
        ensure!(self.owner.id() == device, "peer device changed on restart");
        self.service = Some(Self::serve(&self.owner, &self.socket, &address).await?);
        Ok(self)
    }

    pub async fn client(&self) -> Result<(Instance, AccountSession)> {
        let instance = Instance::connect(self.url()).await?;
        let user = instance.login_account(&self.name, PASSWORD).await?;
        Ok((instance, user))
    }

    pub async fn stop(mut self) {
        self.shutdown().await.expect("stop fixture peer");
    }

    fn url(&self) -> String {
        format!("unix://{}", self.socket.display())
    }

    async fn serve(owner: &Instance, socket: &Path, address: &str) -> Result<Service> {
        let server = ServiceServer::bind(owner.clone(), socket).await?;
        owner.enable_sync().await?;
        let sync = owner.sync().context("peer sync is not enabled")?;
        sync.register_transport("http", HttpTransport::builder().bind(address))
            .await?;
        // HTTP stop signals graceful shutdown but doesn't join the listener.
        // Reuse the address so the other peer's persisted routes keep working.
        let deadline = Instant::now() + LIFECYCLE_TIMEOUT;
        loop {
            match sync.accept_connections_on("http").await {
                Err(Error::Sync(error))
                    if matches!(*error, SyncError::ServerBind { .. })
                        && address != "127.0.0.1:0"
                        && Instant::now() < deadline =>
                {
                    sleep(RETRY_DELAY).await;
                }
                result => break result.context("bind peer HTTP listener")?,
            }
        }
        let (shutdown, receiver) = watch::channel(());
        let task = tokio::spawn(server.run(receiver));
        Ok(Service { shutdown, task })
    }

    async fn shutdown(&mut self) -> Result<()> {
        if let Some(Service { shutdown, mut task }) = self.service.take() {
            drop(shutdown);
            let unix = timeout(LIFECYCLE_TIMEOUT, &mut task).await;
            if unix.is_err() {
                task.abort();
            }
            let sync = self.owner.sync().context("peer sync is not enabled")?;
            timeout(LIFECYCLE_TIMEOUT, sync.stop_server())
                .await
                .context("stop peer HTTP listener")??;
            unix.context("stop peer Unix service")???;
        }
        Ok(())
    }
}

/// Share an existing database through its source account's local admin handle.
/// Agent discovery looks up the same key label used for a local agent.
pub async fn share(source: &Peer, dest: &Peer, db: &Database, label: Option<&str>) -> Result<()> {
    let source_device = source.owner.id();
    let dest_device = dest.owner.id();
    ensure!(source_device != dest_device, "sharing requires two peers");
    let (connection, mut joiner) = dest.client().await?;
    let join_key = match label {
        Some(name) => joiner.add_private_key(Some(name)).await?,
        None => joiner.get_default_key()?,
    };
    let permission = Permission::Write(10);
    let tx = db.new_transaction().await?;
    let auth = tx.get_settings()?;
    for (key, name, grant) in [
        (&join_key, "destination user", permission),
        (&source_device, "source sync device", Permission::Read),
        (&dest_device, "destination sync device", Permission::Read),
    ] {
        auth.set_auth_key(key, AuthKey::active(Some(name), grant))
            .await?;
    }
    tx.commit().await?;

    let preferences = SyncSettings::on_commit().with_interval(2);
    let mut sharer = source.owner.login_account(&source.name, PASSWORD).await?;
    sharer
        .set_sync_preferences(
            db.root_id(),
            preferences.sync_enabled,
            preferences.sync_on_commit,
            preferences.interval_seconds,
        )
        .await?;
    let ticket = db.ticket().await?;
    joiner
        .join(&ticket, &join_key, permission, preferences, None)
        .await
        .with_context(|| format!("{} joins database {}", dest.name, db.root_id()))?;
    connection.remote_connection().unwrap().retire();
    Ok(())
}
