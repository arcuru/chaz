//! Shared startup for standalone bridge processes (`chaz-matrix`,
//! `chaz-discord`).
//!
//! A bridge connects through the same connector as every other Chaz process
//! ([`crate::instance::connect`]): its configuration names the Eidetica
//! connection, the existing login, and the execution role explicitly. The
//! binary name grants nothing. A direct owner brings its logins online by
//! ticket-bootstrapping the owning agent's database and publishing its sync
//! identity; a service client shares the daemon's login, already holds the
//! agent database, and only publishes its login pointer.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use eidetica::Instance;
use eidetica::sync::DatabaseTicket;
use tokio::runtime::Handle;
use tokio::sync::{Notify, OwnedRwLockReadGuard, RwLock, watch};
use tracing::{info, warn};

use crate::agent_db::LoginRef;
use crate::bridge_identity::{BridgeIdentity, SyncBootstrap, establish_login};
use crate::config::Config;
use crate::instance::{
    self, CleanupCause, ConnectedInstance, InstanceOwnership, ServiceGeneration,
};
use crate::server::{BuiltServer, Server};
use crate::session::BootstrapOutcome;

/// How long transport tasks get to observe the shutdown signal before they
/// are aborted.
const TRANSPORT_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// What distinguishes one bridge executable from another in startup
/// diagnostics and login pointers.
#[derive(Debug, Clone, Copy)]
pub struct BridgeTransport {
    /// Transport kind used in routing and login pointers (`"matrix"`).
    pub kind: &'static str,
    /// Executable name, for entry-point-specific diagnostics.
    pub binary: &'static str,
    /// Eidetica username earlier releases created implicitly for this bridge.
    /// Migration examples preserve it so the existing store opens as-is.
    pub legacy_username: &'static str,
}

pub const MATRIX: BridgeTransport = BridgeTransport {
    kind: "matrix",
    binary: "chaz-matrix",
    legacy_username: "chaz-matrix",
};

pub const DISCORD: BridgeTransport = BridgeTransport {
    kind: "discord",
    binary: "chaz-discord",
    legacy_username: "chaz-discord",
};

/// The exact configuration a bridge needs when its connector settings are
/// missing: the direct form pointing at the store this bridge's earlier
/// releases created under `state_dir`, and the service form.
pub fn connector_example(transport: BridgeTransport, state_dir: &Path) -> String {
    let store = state_dir.join("eidetica.db");
    format!(
        "{binary} requires explicit Eidetica connection settings and an execution role.\n\
         \n\
         To keep this bridge as its own Eidetica peer on its existing store, add:\n\
         \n\
         execution: client\n\
         eidetica:\n\
         \x20 connection: \"sqlite://{store}\"\n\
         \x20 login:\n\
         \x20   username: {username}\n\
         \x20   password: your-eidetica-password\n\
         \x20 sync:\n\
         \x20   iroh: true\n\
         \n\
         To share the Eidetica daemon's login with the chaz executor instead:\n\
         \n\
         execution: client\n\
         eidetica:\n\
         \x20 connection: \"unix:///run/eidetica/service.sock\"\n\
         \x20 login:\n\
         \x20   username: chaz\n\
         \x20   password: your-eidetica-password\n\
         \n\
         Nothing is created or moved implicitly; a store that does not exist yet \
         is provisioned with the Eidetica CLI first.",
        binary = transport.binary,
        store = store.display(),
        username = transport.legacy_username,
    )
}

/// Connect a bridge process through the shared connector. Missing settings
/// fail before anything is opened, with [`connector_example`] for this
/// executable and state directory.
pub async fn connect(
    startup: &instance::ServiceStartup,
    config: &Config,
    transport: BridgeTransport,
    state_dir: &Path,
) -> anyhow::Result<ConnectedInstance> {
    if config.eidetica.is_none() || config.execution.is_none() {
        anyhow::bail!("{}", connector_example(transport, state_dir));
    }
    startup.connect(config).await
}

/// A configured login before it is brought online.
#[derive(Debug, Clone)]
pub struct LoginSpec {
    pub login_id: String,
    pub agent: String,
    /// Access ticket for the owning agent's database. Required for a direct
    /// owner; owner-only, and therefore rejected, on a service connection.
    pub ticket: Option<String>,
}

/// Result of bringing one login online.
#[derive(Debug)]
pub enum LoginOutcome {
    /// Access is in hand and the pointer is published (direct) or deferred
    /// to [`publish_service_login`] (service).
    Ready,
    /// The owner still has to approve this bridge's key; the login is skipped
    /// until a restart after `/sharing approve`.
    Pending(String),
}

/// The sync identity a direct owner publishes with its logins so the daemon
/// can dial it: device pubkey and every address it is currently serving on.
pub struct SyncIdentity {
    pub peer_pubkey: Option<String>,
    pub sync_addresses: Vec<(String, String)>,
}

impl SyncIdentity {
    /// A service client has no sync identity of its own; the daemon owns
    /// transports, so nothing is published.
    pub fn none() -> Self {
        Self {
            peer_pubkey: None,
            sync_addresses: Vec::new(),
        }
    }

    pub async fn of(connected: &ConnectedInstance) -> Self {
        let Some(sync) = connected.instance.sync() else {
            return Self::none();
        };
        Self {
            peer_pubkey: sync.get_device_pubkey().ok().map(|k| k.to_string()),
            sync_addresses: sync.get_all_server_addresses().await.unwrap_or_default(),
        }
    }
}

/// Bring one login online against its owning agent.
///
/// A direct owner must carry a ticket: it requests `Write` on the agent
/// database through the owner-side bootstrap flow and publishes its sync
/// identity with the pointer. A service client shares the daemon's login and
/// already holds every agent database, so a ticket is an owner-only control
/// and is refused with the exact owner-side redirect; its pointer is
/// published after the server is built, when the agent index can resolve the
/// agent by name.
pub async fn bring_up_login(
    connected: &mut ConnectedInstance,
    transport: BridgeTransport,
    bridge_db_id: &str,
    identity: &BridgeIdentity<'_>,
    sync_identity: &SyncIdentity,
    spec: &LoginSpec,
) -> anyhow::Result<LoginOutcome> {
    match connected.capabilities.ownership() {
        InstanceOwnership::Service => {
            if spec.ticket.is_some() {
                anyhow::bail!(
                    "login {login} sets `ticket`, which is an owner-only control: a service \
                     client shares the Eidetica daemon's login and already holds the agent \
                     database. Omit `ticket` here; share the agent with other peers from the \
                     owner with `/agent share {agent}`.",
                    login = spec.login_id,
                    agent = spec.agent,
                );
            }
            Ok(LoginOutcome::Ready)
        }
        InstanceOwnership::Direct => {
            let Some(raw_ticket) = spec.ticket.as_deref() else {
                anyhow::bail!(
                    "login {login} has no `ticket`: a direct Eidetica owner reaches agent \
                     `{agent}` only through the ticket minted by `/agent share {agent}` on the \
                     executor",
                    login = spec.login_id,
                    agent = spec.agent,
                );
            };
            let sync = connected.instance.sync().ok_or_else(|| {
                anyhow::anyhow!(
                    "login {login} needs `eidetica.sync` on a direct owner: ticket bootstrap \
                     and the daemon's replies both travel over Eidetica sync",
                    login = spec.login_id,
                )
            })?;
            let ticket: DatabaseTicket = raw_ticket
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid ticket for login {}: {e}", spec.login_id))?;
            let login_ref = LoginRef {
                kind: transport.kind.to_string(),
                identifier: spec.login_id.clone(),
                bridge_db_id: bridge_db_id.to_string(),
                peer_pubkey: sync_identity.peer_pubkey.clone(),
                agent_pubkey: None,
                sync_addresses: sync_identity.sync_addresses.clone(),
            };
            let bootstrap = SyncBootstrap::new(sync.clone());
            match establish_login(
                &mut connected.user,
                &bootstrap,
                &sync,
                identity,
                &ticket,
                login_ref,
            )
            .await?
            {
                BootstrapOutcome::Approved => Ok(LoginOutcome::Ready),
                BootstrapOutcome::Pending { message, .. } => {
                    warn!(
                        login = %spec.login_id,
                        "Access pending owner approval ({message}); skipping. \
                         Approve with /sharing approve on the daemon, then restart."
                    );
                    Ok(LoginOutcome::Pending(message))
                }
            }
        }
    }
}

/// Publish a service client's login pointer on the owning agent's database.
///
/// Carries no sync identity: the Eidetica daemon owns transports, and the
/// executor reads this database through the same login. Best-effort — a
/// missing agent is logged, because the bridge resolves it again per message.
pub async fn publish_service_login(
    server: &Server,
    transport: BridgeTransport,
    bridge_db_id: &str,
    identity: &BridgeIdentity<'_>,
    spec: &LoginSpec,
) -> anyhow::Result<()> {
    let Some(entry) = server.agent_index().find_unique_by_name(&spec.agent)? else {
        warn!(
            login = %spec.login_id,
            agent = %spec.agent,
            "Owning agent is not present in the shared login yet; login pointer not published"
        );
        return Ok(());
    };
    let Some(agent_db) = server.registry().open_agent_db(&entry.db_id, None).await? else {
        return Ok(());
    };
    let login = LoginRef {
        kind: transport.kind.to_string(),
        identifier: spec.login_id.clone(),
        bridge_db_id: bridge_db_id.to_string(),
        peer_pubkey: None,
        agent_pubkey: Some(identity.key.to_string()),
        sync_addresses: Vec::new(),
    };
    if agent_db.find_login(&login.identifier).await?.as_ref() == Some(&login) {
        return Ok(());
    }
    agent_db.register_login(login).await?;
    info!(
        login = %spec.login_id,
        agent = %spec.agent,
        "Published this service client's login pointer in the agent DB"
    );
    Ok(())
}

/// Delivery and durable callback work belonging to one bridge generation.
/// The sender sets the fence to true or closes it, never reopening the scope.
#[derive(Clone)]
pub struct OutboundScope {
    fenced: watch::Receiver<bool>,
    lifetime: Option<watch::Receiver<bool>>,
    parent: Handle,
    active: Arc<RwLock<()>>,
}

impl OutboundScope {
    /// Capture the parent runtime, before entering an isolated transport.
    pub fn new(fenced: watch::Receiver<bool>) -> Self {
        Self {
            fenced,
            lifetime: None,
            parent: Handle::current(),
            active: Arc::new(RwLock::new(())),
        }
    }

    /// Restrict this generation to one transport's lifetime without creating
    /// a separate drain. A transport can retire before its generation does.
    pub fn with_lifetime(&self, lifetime: watch::Receiver<bool>) -> Self {
        Self {
            lifetime: Some(lifetime),
            ..self.clone()
        }
    }

    /// Wait for either fence, including one already raised or closed.
    pub async fn stopped(&self) {
        let mut generation = self.receiver();
        if let Some(mut lifetime) = self.lifetime.clone() {
            tokio::select! {
                _ = generation.wait_for(|stop| *stop) => {},
                _ = lifetime.wait_for(|stop| *stop) => {},
            }
        } else {
            let _ = generation.wait_for(|stop| *stop).await;
        }
    }

    /// The generation fence alone, independent of transport lifetime.
    pub fn receiver(&self) -> watch::Receiver<bool> {
        self.fenced.clone()
    }

    pub(super) fn is_stopped(&self) -> bool {
        let stopped = |gate: &watch::Receiver<bool>| *gate.borrow() || gate.has_changed().is_err();
        stopped(&self.fenced) || self.lifetime.as_ref().is_some_and(stopped)
    }

    pub(super) fn runtime(&self) -> &Handle {
        &self.parent
    }

    /// Admit work only before the fence. Work holding the guard may finish.
    pub async fn enter(&self) -> Option<OwnedRwLockReadGuard<()>> {
        let permit = tokio::select! {
            biased;
            // A nested admission (e.g. attachment's initial pass) must not
            // wait behind a drain that is waiting on its enclosing permit.
            _ = self.stopped() => return None,
            permit = self.active.clone().read_owned() => permit,
        };
        (!self.is_stopped()).then_some(permit)
    }

    /// After the fence, wait for all admitted work to release its permits.
    pub async fn drain(&self) {
        let _ = self.receiver().wait_for(|stop| *stop).await;
        drop(self.active.write().await);
    }

    /// Run admitted work on the parent runtime. Dropping the caller's
    /// join future cannot cancel the work or release its permit early.
    pub async fn register<T: Send + 'static>(
        &self,
        work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
    ) -> anyhow::Result<T> {
        let permit = self
            .enter()
            .await
            .ok_or_else(|| anyhow::anyhow!("bridge outbound scope is fenced"))?;
        self.parent
            .spawn(async move {
                let _permit = permit;
                work.await
            })
            .await?
    }
}

/// One bridge generation: the application runtime built on one connection
/// plus the transport tasks (one per login) running against it. Torn down
/// as a unit — transports first, then outbound work, then the application
/// runtime — before a service reconnect constructs the next generation.
pub struct BridgeGeneration {
    built: BuiltServer,
    tasks: Vec<tokio::task::JoinHandle<anyhow::Result<()>>>,
    shutdown: Arc<Notify>,
    fenced: watch::Sender<bool>,
    outbound: OutboundScope,
}

impl BridgeGeneration {
    /// `shutdown` is the cooperative signal every transport task of this
    /// generation selects on.
    pub fn new(built: BuiltServer, shutdown: Arc<Notify>) -> Self {
        let (fenced, receiver) = watch::channel(false);
        Self {
            built,
            tasks: Vec::new(),
            shutdown,
            fenced,
            outbound: OutboundScope::new(receiver),
        }
    }

    pub fn server(&self) -> Arc<Server> {
        self.built.server.clone()
    }

    pub fn secret_store(&self) -> crate::security::SecretStore {
        self.built.secret_store.clone()
    }

    pub fn shutdown_signal(&self) -> Arc<Notify> {
        self.shutdown.clone()
    }

    pub fn outbound_scope(&self) -> OutboundScope {
        self.outbound.clone()
    }

    /// Run one transport task as part of this generation.
    pub fn spawn(&mut self, task: impl Future<Output = anyhow::Result<()>> + Send + 'static) {
        self.tasks.push(tokio::spawn(task));
    }

    /// Run a transport on its own runtime so SDK-spawned async workers are
    /// dropped before the transport join completes. `true` means fenced.
    pub fn spawn_isolated<F>(
        &mut self,
        make: impl FnOnce(watch::Receiver<bool>) -> F + Send + 'static,
    ) where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        self.tasks.push(spawn_isolated_transport(
            make,
            self.fenced.subscribe(),
            TRANSPORT_SHUTDOWN_GRACE,
        ));
    }
}

fn spawn_isolated_transport<F>(
    make: impl FnOnce(watch::Receiver<bool>) -> F + Send + 'static,
    mut fenced: watch::Receiver<bool>,
    grace: Duration,
) -> tokio::task::JoinHandle<anyhow::Result<()>>
where
    F: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    // Keep the blocking owner itself joinable: abort cannot detach its
    // runtime cleanup once the closure is running.
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(async move {
            if fenced.has_changed().is_err() || *fenced.borrow() {
                return Ok(());
            }
            let task = make(fenced.clone());
            tokio::pin!(task);
            tokio::select! {
                biased;
                // A change fences the generation; a closed sender also stops it.
                _ = fenced.changed() => match tokio::time::timeout(grace, task).await {
                    Ok(result) => result,
                    Err(_) => {
                        warn!(?grace, "Transport shutdown timed out; stopping its runtime");
                        Ok(())
                    }
                },
                result = &mut task => result,
            }
        });
        // The wrapper has been dropped. Shut down the async workers without
        // waiting for any SDK blocking work to finish.
        runtime.shutdown_background();
        result
    })
}

impl ServiceGeneration for BridgeGeneration {
    fn instance(&self) -> Instance {
        self.built.registry.instance().clone()
    }

    /// Resolves with the first transport task to end. A clean exit ends the
    /// process cleanly; an error is surfaced as the process result.
    async fn finished(&mut self) -> anyhow::Result<()> {
        if self.tasks.is_empty() {
            return std::future::pending().await;
        }
        let (result, index, _) = futures::future::select_all(self.tasks.iter_mut()).await;
        self.tasks.remove(index);
        match result {
            Ok(result) => result,
            Err(join) => Err(anyhow::anyhow!("bridge task panicked: {join}")),
        }
    }

    async fn shutdown(&mut self, cause: CleanupCause) -> Result<(), String> {
        self.stop_transports().await;
        self.built.try_shutdown_with_cause(cause).await
    }

    fn reconciled(&self) -> bool {
        self.built.server.startup_reconciled()
    }

    fn fence_handle(&self) -> impl FnOnce() + use<> {
        let fenced = self.fenced.clone();
        let shutdown = self.shutdown.clone();
        let tasks: Vec<_> = self.tasks.iter().map(|task| task.abort_handle()).collect();
        let fence = self.built.fence_handle();
        move || {
            fenced.send_replace(true);
            shutdown.notify_waiters();
            for task in tasks {
                task.abort();
            }
            fence();
        }
    }

    async fn abandon(&mut self) -> Result<(), String> {
        self.stop_transports().await;
        self.built.try_abandon().await
    }
}

impl BridgeGeneration {
    async fn stop_transports(&mut self) {
        self.fenced.send_replace(true);
        self.shutdown.notify_waiters();
        while let Some(task) = self.tasks.last_mut() {
            if tokio::time::timeout(TRANSPORT_SHUTDOWN_GRACE, &mut *task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
            self.tasks.pop();
        }
        self.outbound.drain().await;
    }
}

/// Drive a direct-owner generation until the process is asked to stop or a
/// transport task ends. Service clients use
/// [`crate::instance::supervise_service`] instead, which adds reconnect.
pub async fn run_direct(mut generation: BridgeGeneration) -> anyhow::Result<()> {
    let result = tokio::select! {
        _ = instance::wait_for_shutdown() => {
            info!("Shutdown signal received; stopping");
            Ok(())
        }
        result = generation.finished() => result,
    };
    generation.shutdown_complete(CleanupCause::Explicit).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    const TEST_DEADLINE: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn outbound_registration_drains_even_after_its_caller_is_cancelled() {
        let (fence, receiver) = watch::channel(false);
        let scope = OutboundScope::new(receiver);
        let (started, running) = oneshot::channel();
        let (release, finish) = oneshot::channel();
        let (done, mut completed) = oneshot::channel();
        let caller = tokio::spawn({
            let scope = scope.clone();
            async move {
                scope
                    .register(async move {
                        started.send(()).unwrap();
                        finish.await?;
                        done.send(()).unwrap();
                        Ok(())
                    })
                    .await
            }
        });
        timeout(TEST_DEADLINE, running).await.unwrap().unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());

        drop(fence);
        let drain = scope.drain();
        tokio::pin!(drain);
        assert!(futures::poll!(drain.as_mut()).is_pending());
        assert!(
            timeout(TEST_DEADLINE, scope.enter())
                .await
                .unwrap()
                .is_none()
        );
        release.send(()).unwrap();
        timeout(TEST_DEADLINE, drain).await.unwrap();
        completed.try_recv().unwrap();
    }

    #[tokio::test]
    async fn isolated_transport_joins_worker_cleanup_after_abort_and_grace_timeout() {
        // Hold the worker in Drop so the test can inspect the join mid-cleanup.
        struct WorkerCleanup {
            started: Arc<Notify>,
            release: std::sync::mpsc::Receiver<()>,
        }

        impl Drop for WorkerCleanup {
            fn drop(&mut self) {
                self.started.notify_one();
                let _ = self.release.recv_timeout(TEST_DEADLINE);
            }
        }

        let (fence, fenced) = watch::channel(false);
        let (worker_running, running) = oneshot::channel();
        let (fence_observed, observed) = oneshot::channel();
        let (wrapper_lifetime, mut wrapper_dropped) = oneshot::channel::<()>();
        let (release, cleanup_release) = std::sync::mpsc::channel();
        let cleanup_started = Arc::new(Notify::new());
        let cleanup = WorkerCleanup {
            started: cleanup_started.clone(),
            release: cleanup_release,
        };
        let task = spawn_isolated_transport(
            move |mut fenced| async move {
                let _wrapper_lifetime = wrapper_lifetime;
                tokio::spawn(async move {
                    let _cleanup = cleanup;
                    worker_running.send(()).unwrap();
                    std::future::pending::<()>().await;
                });
                fenced.changed().await?;
                assert!(*fenced.borrow());
                fence_observed.send(()).unwrap();
                std::future::pending().await
            },
            fenced,
            Duration::from_millis(20),
        );

        timeout(TEST_DEADLINE, running).await.unwrap().unwrap();
        task.abort();
        fence.send_replace(true);
        timeout(TEST_DEADLINE, observed).await.unwrap().unwrap();
        timeout(TEST_DEADLINE, cleanup_started.notified())
            .await
            .unwrap();
        assert_eq!(
            wrapper_dropped.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        assert!(!task.is_finished(), "worker cleanup still owns the runtime");
        release.send(()).unwrap();
        timeout(TEST_DEADLINE, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn isolated_transport_allows_graceful_stop_when_fenced() {
        let (fence, fenced) = watch::channel(false);
        let (running, started) = oneshot::channel();
        let (stopped, mut graceful) = oneshot::channel();
        let task = spawn_isolated_transport(
            move |mut fenced| async move {
                running.send(()).unwrap();
                fenced.changed().await?;
                assert!(*fenced.borrow());
                stopped.send(()).unwrap();
                Ok(())
            },
            fenced,
            TEST_DEADLINE,
        );

        timeout(TEST_DEADLINE, started).await.unwrap().unwrap();
        fence.send_replace(true);
        timeout(TEST_DEADLINE, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        graceful.try_recv().unwrap();
    }

    #[tokio::test]
    async fn isolated_transport_skips_start_after_fence() {
        let (fence, _) = watch::channel(false);
        fence.send_replace(true);
        let task = spawn_isolated_transport::<std::future::Ready<_>>(
            |_| panic!("pre-fenced transport must not start"),
            fence.subscribe(),
            TEST_DEADLINE,
        );
        timeout(TEST_DEADLINE, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn the_example_names_the_legacy_store_and_login_and_the_service_form() {
        let text = connector_example(MATRIX, Path::new("/var/lib/chaz-matrix"));
        assert!(text.contains("chaz-matrix requires explicit Eidetica connection settings"));
        assert!(text.contains("sqlite:///var/lib/chaz-matrix/eidetica.db"));
        assert!(text.contains("username: chaz-matrix"));
        assert!(text.contains("execution: client"));
        assert!(text.contains("unix:///run/eidetica/service.sock"));
        assert!(!text.contains("execution: executor"));

        let text = connector_example(DISCORD, Path::new("/tmp/d"));
        assert!(text.contains("chaz-discord requires"));
        assert!(text.contains("username: chaz-discord"));
    }

    #[tokio::test]
    async fn missing_settings_fail_before_opening_anything() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::default();
        let startup = instance::ServiceStartup::default();
        let error = match connect(&startup, &config, DISCORD, dir.path()).await {
            Ok(_) => panic!("missing settings must not connect"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("chaz-discord requires"));
        assert!(!dir.path().join("eidetica.db").exists());

        let yaml = r#"
execution: client
eidetica:
  connection: "unix:///nonexistent/service.sock"
  login: { username: chaz, password: test-password }
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let error = match connect(&startup, &config, MATRIX, dir.path()).await {
            Ok(_) => panic!("a missing socket must not connect"),
            Err(error) => error,
        };
        assert!(
            error.downcast_ref::<instance::ConnectError>().is_some(),
            "complete settings reach the connector: {error}"
        );
    }

    /// A connected service client and a connected direct owner, with a
    /// bridge key on each, so login bring-up can be exercised end to end.
    async fn connected_fixture() -> (
        tempfile::TempDir,
        tokio::sync::watch::Sender<()>,
        tokio::task::JoinHandle<eidetica::Result<()>>,
        ConnectedInstance,
        ConnectedInstance,
    ) {
        use eidetica::backend::database::InMemory;
        use eidetica::service::ServiceServer;
        use eidetica::{Instance, NewAccount};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("service.sock");
        let (owner, _) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("shared", "test-password"),
        )
        .await
        .unwrap();
        let server = ServiceServer::bind(owner, &socket).await.unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(());
        let task = tokio::spawn(server.run(receiver));
        let settings = |connection: String| crate::config::EideticaConfig {
            connection,
            login: crate::config::EideticaLoginConfig {
                username: "shared".into(),
                password: Some("test-password".into()),
            },
            sync: None,
        };
        let service = instance::connect_with(
            &settings(format!("unix://{}", socket.display())),
            crate::config::ExecutionRole::Client,
        )
        .await
        .unwrap();
        let snapshot = dir.path().join("direct.json");
        let (direct_owner, _) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("shared", "test-password"),
        )
        .await
        .unwrap();
        direct_owner.snapshot_to_path(&snapshot).unwrap();
        let direct = instance::connect_with(
            &settings(format!("memory://{}", snapshot.display())),
            crate::config::ExecutionRole::Client,
        )
        .await
        .unwrap();
        (dir, shutdown, task, service, direct)
    }

    #[tokio::test]
    async fn a_service_client_refuses_owner_only_tickets_and_a_direct_owner_requires_one() {
        let (_dir, shutdown, task, mut service, mut direct) = connected_fixture().await;
        let key = crate::bridge_identity::ensure_bridge_key(
            &mut service.user,
            crate::bridge_identity::BRIDGE_KEY_NAME,
        )
        .await
        .unwrap();
        let identity = BridgeIdentity {
            key: &key,
            key_name: crate::bridge_identity::BRIDGE_KEY_NAME,
        };
        let with_ticket = LoginSpec {
            login_id: "@chaz:example".into(),
            agent: "chaz".into(),
            ticket: Some("eidetica:?db=sha256:agentdbid&pr=iroh:peeraddr".into()),
        };
        let without_ticket = LoginSpec {
            ticket: None,
            ..with_ticket.clone()
        };

        let error = bring_up_login(
            &mut service,
            MATRIX,
            "bridge-db",
            &identity,
            &SyncIdentity::none(),
            &with_ticket,
        )
        .await
        .expect_err("owner-only control refused");
        assert!(error.to_string().contains("owner-only"));
        assert!(error.to_string().contains("/agent share chaz"));
        assert!(matches!(
            bring_up_login(
                &mut service,
                MATRIX,
                "bridge-db",
                &identity,
                &SyncIdentity::none(),
                &without_ticket,
            )
            .await
            .unwrap(),
            LoginOutcome::Ready
        ));

        let error = bring_up_login(
            &mut direct,
            DISCORD,
            "bridge-db",
            &identity,
            &SyncIdentity::none(),
            &without_ticket,
        )
        .await
        .expect_err("a direct owner needs a ticket");
        assert!(error.to_string().contains("has no `ticket`"));
        let error = bring_up_login(
            &mut direct,
            DISCORD,
            "bridge-db",
            &identity,
            &SyncIdentity::none(),
            &with_ticket,
        )
        .await
        .expect_err("a direct owner without sync cannot bootstrap");
        assert!(
            error.to_string().contains("needs `eidetica.sync`"),
            "unexpected error: {error}"
        );

        drop(service);
        drop(direct);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }
}
