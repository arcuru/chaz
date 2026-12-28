//! Shared Eidetica connection setup for Chaz processes.
//!
//! This module only connects, logs in, and configures owner-side Eidetica
//! sync. Chaz hooks and application runtimes are installed by later startup
//! layers so client and executor authority cannot be inferred from connection
//! ownership.

use eidetica::sync::DatabaseTicket;
use eidetica::sync::transports::http::HttpTransport;
use eidetica::sync::transports::iroh::IrohTransport;
use eidetica::{AccountSession, Instance};

use crate::config::{Config, EideticaConfig, EideticaLoginConfig, ExecutionRole};

const SERVICE_RECONNECT_BASE: std::time::Duration = std::time::Duration::from_millis(250);
const SERVICE_RECONNECT_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether this process owns the embedded backend or uses a daemon-owned one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceOwnership {
    Direct,
    Service,
}

/// Capabilities startup code may install for this connection and role.
///
/// The fields are private so callers cannot mint an executor capability without
/// going through [`connect`] or [`connect_with`].
///
/// ```compile_fail
/// use chaz_core::config::ExecutionRole;
/// use chaz_core::instance::{InstanceCapabilities, InstanceOwnership};
///
/// let _ = InstanceCapabilities {
///     ownership: InstanceOwnership::Direct,
///     execution: ExecutionRole::Executor,
/// };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstanceCapabilities {
    ownership: InstanceOwnership,
    execution: ExecutionRole,
}

/// Proof that startup may install an agent-execution runtime.
///
/// Runtime constructors can require this token as they migrate onto the
/// connector, making client-mode execution a checked boundary rather than a
/// convention based on the calling binary.
#[derive(Debug)]
pub struct ExecutorCapability {
    _private: (),
}

/// Replaceable server handle used by tools and extensions. A generation owns
/// exactly one strong server reference; clearing it before reconnect prevents
/// stale tasks from reaching a replacement runtime.
#[derive(Clone, Default)]
pub struct ServerSlot(
    std::sync::Arc<std::sync::RwLock<Option<std::sync::Arc<crate::server::Server>>>>,
);

impl ServerSlot {
    pub fn set(&self, server: std::sync::Arc<crate::server::Server>) {
        *self.0.write().expect("server slot lock poisoned") = Some(server);
    }

    pub fn get(&self) -> Option<std::sync::Arc<crate::server::Server>> {
        self.0.read().expect("server slot lock poisoned").clone()
    }

    pub fn clear(&self) {
        self.0.write().expect("server slot lock poisoned").take();
    }
}

#[cfg(test)]
impl ExecutorCapability {
    pub(crate) fn for_test() -> Self {
        Self { _private: () }
    }
}

pub(crate) fn executor_for_role(role: ExecutionRole) -> Result<ExecutorCapability, ConnectError> {
    (role == ExecutionRole::Executor)
        .then_some(ExecutorCapability { _private: () })
        .ok_or(ConnectError::Capability(
            "client role cannot install agent execution or autonomous routines",
        ))
}

impl InstanceCapabilities {
    pub fn ownership(self) -> InstanceOwnership {
        self.ownership
    }

    pub fn execution(self) -> ExecutionRole {
        self.execution
    }

    pub fn administers_backend(self) -> bool {
        self.ownership == InstanceOwnership::Direct
    }

    pub fn administers_sync(self) -> bool {
        self.ownership == InstanceOwnership::Direct
    }

    pub fn runs_agents(self) -> bool {
        self.execution == ExecutionRole::Executor
    }

    pub fn executor(self) -> Result<ExecutorCapability, ConnectError> {
        executor_for_role(self.execution)
    }
}

#[cfg(test)]
pub(crate) fn capabilities_for_test(
    config: &EideticaConfig,
    execution: ExecutionRole,
) -> InstanceCapabilities {
    InstanceCapabilities {
        ownership: if is_service_connection(&config.connection) {
            InstanceOwnership::Service
        } else {
            InstanceOwnership::Direct
        },
        execution,
    }
}

/// A strictly connected Eidetica instance and its existing logged-in user.
pub struct ConnectedInstance {
    pub instance: Instance,
    pub user: AccountSession,
    pub capabilities: InstanceCapabilities,
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("invalid Eidetica configuration: {0}")]
    Config(String),
    #[error("failed to connect to Eidetica: {0}")]
    Connection(#[source] eidetica::Error),
    #[error("failed to log in to Eidetica user `{username}`: {source}")]
    Login {
        username: String,
        #[source]
        source: eidetica::Error,
    },
    #[error("failed to configure direct Eidetica sync: {0}")]
    Sync(#[source] eidetica::Error),
    #[error("Eidetica capability denied: {0}")]
    Capability(&'static str),
}

impl ConnectError {
    /// Only transport-level service failures are worth reconnecting.
    /// Configuration, login, capability, and direct-owner failures require an
    /// operator decision and must not become an infinite retry loop.
    pub fn is_transient_service(&self) -> bool {
        matches!(self, Self::Connection(error) if error.is_io_error())
    }
}

/// Exponential service reconnect delay, bounded so a daemon returning after a
/// long outage is noticed promptly. `attempt` is zero-based.
pub fn service_reconnect_delay(attempt: u32) -> std::time::Duration {
    let factor = 1u32.checked_shl(attempt.min(31)).unwrap_or(u32::MAX);
    SERVICE_RECONNECT_BASE
        .saturating_mul(factor)
        .min(SERVICE_RECONNECT_MAX)
}

/// A non-mutating metadata round trip checks responsiveness of this service
/// connection, not login validity. It is deliberately separate from reconnect:
/// callers must tear down their complete application runtime before
/// constructing a replacement.
pub async fn probe_service(instance: &Instance) -> Result<(), ConnectError> {
    let connection = instance.remote_connection().ok_or_else(|| {
        ConnectError::Config("service probe requires a `unix://` Eidetica connection".into())
    })?;
    connection
        .get_instance_metadata()
        .await
        .map(|_| ())
        .map_err(ConnectError::Connection)
}

/// Why the current generation is being cleaned up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupCause {
    TerminalShutdown,
    ShutdownListenerEnded,
    GenerationReplacement,
    GenerationFinished,
    ServiceProbeFailed,
    ServiceProbeTimedOut,
    Explicit,
}

impl CleanupCause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::TerminalShutdown => "terminal_shutdown",
            Self::ShutdownListenerEnded => "shutdown_listener_ended",
            Self::GenerationReplacement => "generation_replacement",
            Self::GenerationFinished => "generation_finished",
            Self::ServiceProbeFailed => "service_probe_failed",
            Self::ServiceProbeTimedOut => "service_probe_timed_out",
            Self::Explicit => "explicit",
        }
    }
}

/// One application generation, retained by its caller across incomplete cleanup.
#[allow(async_fn_in_trait)]
pub trait ServiceGeneration: Sized {
    /// Synchronously fence admission and retire the silent connection before
    /// dropping the probe. Generations without this policy keep waiting.
    const RETIRE_ON_SILENCE: Option<fn(&mut Self)> = None;

    /// The connection this generation was built on; probed for liveness.
    fn instance(&self) -> Instance;

    /// Executor daemons defer recovery reporting until initial adoption.
    /// Other transports keep their existing rebuild-time notification.
    fn daemon_recovery_ready(&self) -> Option<bool> {
        None
    }

    /// Resolves when transport work ends; request-only generations stay pending.
    async fn finished(&mut self) -> anyhow::Result<()>;

    /// Bounded MCP cleanup failure leaves this generation available for retry.
    async fn shutdown(&mut self, cause: CleanupCause) -> Result<(), String>;

    /// The existing supervisor remains the owner while retrying, never a
    /// detached reaper. A replacement cannot start on an incomplete result.
    async fn shutdown_complete(&mut self, cause: CleanupCause) {
        while let Err(error) = self.shutdown(cause).await {
            tracing::warn!(%error, "Generation cleanup incomplete; retaining ownership for retry");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
}

impl ServiceGeneration for crate::server::BuiltServer {
    const RETIRE_ON_SILENCE: Option<fn(&mut Self)> = Some(Self::retire_silent_service);

    fn instance(&self) -> Instance {
        self.registry.instance().clone()
    }
    fn daemon_recovery_ready(&self) -> Option<bool> {
        self.server
            .is_executor_authorized()
            .then(|| self.server.recovery_ready())
    }
    async fn finished(&mut self) -> anyhow::Result<()> {
        std::future::pending().await
    }
    async fn shutdown(&mut self, cause: CleanupCause) -> Result<(), String> {
        // Only the installed daemon uses BuiltServer as its generation. A
        // replacement request (or an I/O error) alone doesn't prove loss.
        // Keep the decision across cancellation and explicit cleanup retries.
        self.disconnected |= self
            .instance()
            .remote_connection()
            .is_some_and(|c| c.is_closed());
        self.try_shutdown_with_cause(cause).await
    }
}

/// Only service transport failures warrant another reconnect attempt, not
/// configuration, login, or capability failures.
fn is_transient_rebuild_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ConnectError>()
        .is_some_and(ConnectError::is_transient_service)
}

/// Supervise a borrowed generation. Terminal/error exits and reconnection all
/// settle its cleanup first; cancellation leaves ownership with the caller.
pub async fn supervise_service<G, Rebuild, RebuildFuture, Shutdown, ShutdownFuture>(
    generation: &mut G,
    mut rebuild: Rebuild,
    shutdown: Shutdown,
) -> anyhow::Result<()>
where
    G: ServiceGeneration,
    Rebuild: FnMut() -> RebuildFuture,
    RebuildFuture: std::future::Future<Output = anyhow::Result<G>>,
    Shutdown: Fn() -> ShutdownFuture,
    ShutdownFuture: std::future::Future<Output = Option<ShutdownSignal>>,
{
    let mut reconnect_attempt = 0u32;
    let mut recovery_pending = false;
    loop {
        let instance = generation.instance();
        // Sample before issuing the read: an earlier reply can arrive after
        // adoption, and the cooldown itself says nothing about the socket.
        let confirm = recovery_pending && generation.daemon_recovery_ready() == Some(true);
        let probe = async {
            let read = probe_service(&instance);
            let result = if let Some(retire) = G::RETIRE_ON_SILENCE {
                // Cancelling a partially written frame can itself retire the
                // FIFO. On expiry keep the read until admission is fenced.
                let mut read = Box::pin(read);
                match tokio::time::timeout(std::time::Duration::from_secs(120), &mut read).await {
                    Ok(result) => result,
                    Err(_) => return Err((retire, read)),
                }
            } else {
                read.await
            };
            if result.is_ok() {
                if confirm {
                    tracing::info!("Eidetica service reconnected; runtime reopened and reconciled");
                    recovery_pending = false;
                }
                #[cfg(test)]
                tests::observe_probe_cooldown().await;
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Ok(result)
        };
        let mut listener = Box::pin(shutdown());
        tokio::select! {
            signal = &mut listener => {
                let cause = if let Some(signal) = signal {
                    signal.log_accepted("steady_state");
                    CleanupCause::TerminalShutdown
                } else {
                    CleanupCause::ShutdownListenerEnded
                };
                generation.shutdown_complete(cause).await;
                return Ok(());
            }
            result = generation.finished() => {
                drop(listener);
                generation.shutdown_complete(CleanupCause::GenerationFinished).await;
                return result;
            }
            result = probe => match result {
                Err((retire, read)) => {
                    tracing::error!("Eidetica service probe unanswered for 120s; daemon stopped until restart");
                    retire(generation);
                    // Release any partial frame's writer lock before joining waiters.
                    drop(read);
                    // Never classify the EOF caused by our own retirement as
                    // reconnectable. Preserve the listener across the drain.
                    generation.shutdown_complete(CleanupCause::ServiceProbeTimedOut).await;
                    if let Some(signal) = listener.await {
                        signal.log_accepted("stopped");
                    }
                    return Ok(());
                }
                Ok(Ok(())) => reconnect_attempt = 0,
                Ok(Err(error)) if error.is_transient_service() => {
                    drop(listener);
                    tracing::warn!(%error, "Eidetica service disconnected; tearing down runtime before reconnect");
                    replace_service_generation(generation, || async {
                        loop {
                            let delay = service_reconnect_delay(reconnect_attempt);
                            reconnect_attempt = reconnect_attempt.saturating_add(1);
                            tokio::select! {
                                signal = shutdown() => {
                                    if let Some(signal) = signal {
                                        signal.log_accepted("reconnect_backoff");
                                    }
                                    anyhow::bail!("shutdown requested");
                                }
                                _ = tokio::time::sleep(delay) => {}
                            }
                            match rebuild().await {
                                Ok(replacement) => return Ok(replacement),
                                Err(next) if is_transient_rebuild_error(&next) => {
                                    tracing::warn!(error = %next, "Eidetica service reconnect failed");
                                }
                                Err(next) => return Err(next),
                            }
                        }
                    }).await?;
                    recovery_pending = generation.daemon_recovery_ready().is_some();
                    if recovery_pending {
                        tracing::info!("Eidetica service reconnected; runtime reconciliation pending");
                    } else {
                        tracing::info!("Eidetica service reconnected; runtime reopened and reconciled");
                    }
                }
                Ok(Err(error)) => {
                    drop(listener);
                    generation.shutdown_complete(CleanupCause::ServiceProbeFailed).await;
                    return Err(error.into());
                }
            }
        }
    }
}

/// No replacement over unresolved old ownership. The borrow survives cancelled
/// close/reconnect futures; the old generation is replaced only after success.
pub async fn replace_service_generation<G, Reconnect, ReconnectFuture>(
    generation: &mut G,
    reconnect: Reconnect,
) -> anyhow::Result<()>
where
    G: ServiceGeneration,
    Reconnect: FnOnce() -> ReconnectFuture,
    ReconnectFuture: std::future::Future<Output = anyhow::Result<G>>,
{
    generation
        .shutdown_complete(CleanupCause::GenerationReplacement)
        .await;
    let replacement = reconnect().await?;
    *generation = replacement;
    Ok(())
}

/// An actual signal delivered by the shutdown listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownSignal {
    #[cfg(unix)]
    Term,
    CtrlC,
}

impl ShutdownSignal {
    fn log_accepted(self, phase: &'static str) {
        let signal = match self {
            #[cfg(unix)]
            Self::Term => "sigterm",
            Self::CtrlC => "ctrl_c",
        };
        tracing::info!(signal, phase, "Service shutdown signal accepted");
    }
}

/// Wait for Ctrl-C or (on Unix) SIGTERM. If a listener ends without a signal,
/// return `None`; callers still leave the wait as they do on a signal.
pub async fn wait_for_shutdown() -> Option<ShutdownSignal> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to install SIGTERM handler, Ctrl-C only: {e}");
                return tokio::signal::ctrl_c()
                    .await
                    .ok()
                    .map(|()| ShutdownSignal::CtrlC);
            }
        };
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.ok().map(|()| ShutdownSignal::CtrlC),
            result = term.recv() => result.map(|()| ShutdownSignal::Term),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .ok()
            .map(|()| ShutdownSignal::CtrlC)
    }
}

/// Validate the required connector settings at the new API boundary.
pub fn required_settings(
    config: &Config,
) -> Result<(&EideticaConfig, ExecutionRole), ConnectError> {
    let eidetica = config.eidetica.as_ref().ok_or_else(|| {
        ConnectError::Config(
            "missing `eidetica`; configure `connection` and `login` explicitly".into(),
        )
    })?;
    let execution = config.execution.ok_or_else(|| {
        ConnectError::Config("missing required `execution: executor | client`".into())
    })?;
    validate(eidetica)?;
    Ok((eidetica, execution))
}

/// Connect from the complete Chaz config without installing application hooks.
pub async fn connect(config: &Config) -> Result<ConnectedInstance, ConnectError> {
    let (settings, execution) = required_settings(config)?;
    connect_with(settings, execution).await
}

/// Connect from already-selected settings without installing application hooks.
pub async fn connect_with(
    config: &EideticaConfig,
    execution: ExecutionRole,
) -> Result<ConnectedInstance, ConnectError> {
    validate(config)?;
    let service_connection = is_service_connection(&config.connection);
    if service_connection && config.sync.is_some() {
        return Err(ConnectError::Config(
            "`eidetica.sync` is owner-only and must be omitted for a service connection; configure sync on the Eidetica daemon".into(),
        ));
    }
    validate_strict_target(config)?;

    // Strict connect is load-only for every native target. Provisioning uses
    // Eidetica's explicit create APIs and never happens as connector fallback.
    let instance = Instance::connect(&config.connection)
        .await
        .map_err(ConnectError::Connection)?;
    let ownership = if service_connection {
        InstanceOwnership::Service
    } else {
        InstanceOwnership::Direct
    };

    let user = login(&instance, &config.login).await?;
    if let Some(sync_config) = &config.sync {
        configure_sync(&instance, sync_config).await?;
    }

    Ok(ConnectedInstance {
        instance,
        user,
        capabilities: InstanceCapabilities {
            ownership,
            execution,
        },
    })
}

/// Reject absent local targets before handing them to native drivers. Some
/// drivers create schema/files while opening, but runtime connection is
/// load-only: provisioning must be an explicit Eidetica operation.
fn validate_strict_target(config: &EideticaConfig) -> Result<(), ConnectError> {
    let connection = config.connection.trim();
    let Some((scheme, rest)) = connection.split_once("://") else {
        return Ok(());
    };
    if !scheme.eq_ignore_ascii_case("sqlite") {
        return Ok(());
    }

    let path = rest.split('?').next().unwrap_or(rest);
    if path.is_empty() || path == ":memory:" || connection.contains("mode=memory") {
        return Ok(());
    }
    if !std::path::Path::new(path).exists() {
        return Err(ConnectError::Config(format!(
            "SQLite Eidetica store `{path}` does not exist; initialise it explicitly before starting Chaz"
        )));
    }
    Ok(())
}

fn validate(config: &EideticaConfig) -> Result<(), ConnectError> {
    if config.connection.trim().is_empty() {
        return Err(ConnectError::Config(
            "`eidetica.connection` must not be empty".into(),
        ));
    }
    if config.login.username.trim().is_empty() {
        return Err(ConnectError::Config(
            "`eidetica.login.username` must not be empty".into(),
        ));
    }
    login_password(&config.login)?;
    Ok(())
}

/// Whether the connector treats this target as a Unix service client.
pub fn is_service_connection(connection: &str) -> bool {
    connection
        .trim()
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("unix"))
}

fn login_password(config: &EideticaLoginConfig) -> Result<&str, ConnectError> {
    config
        .password
        .as_deref()
        .filter(|password| !password.is_empty())
        .ok_or_else(|| ConnectError::Config("set a non-empty `eidetica.login.password`".into()))
}

async fn login(
    instance: &Instance,
    config: &EideticaLoginConfig,
) -> Result<AccountSession, ConnectError> {
    instance
        .login_account(&config.username, login_password(config)?)
        .await
        .map_err(|source| ConnectError::Login {
            username: config.username.clone(),
            source,
        })
}

async fn configure_sync(
    instance: &Instance,
    config: &crate::config::EideticaSyncConfig,
) -> Result<(), ConnectError> {
    instance.enable_sync().await.map_err(ConnectError::Sync)?;
    let sync = instance.sync().ok_or_else(|| {
        ConnectError::Config("direct Eidetica instance did not expose its sync handle".into())
    })?;

    let test_port = config.iroh_loopback_test_port;
    #[cfg(not(feature = "e2e-iroh"))]
    if test_port.is_some() {
        return Err(ConnectError::Config(
            "`eidetica.sync.iroh_loopback_test_port` requires an e2e-iroh build".into(),
        ));
    }
    #[cfg(feature = "e2e-iroh")]
    if test_port.is_some() && (config.iroh || config.http_listen.is_some()) {
        return Err(ConnectError::Config(
            "`eidetica.sync.iroh_loopback_test_port` must be the only listener".into(),
        ));
    }
    if config.iroh || test_port.is_some() {
        let builder = IrohTransport::builder();
        #[cfg(feature = "e2e-iroh")]
        let builder = match test_port {
            Some(port) => builder.loopback_for_tests(port.get()),
            None => builder,
        };
        sync.register_transport("iroh", builder)
            .await
            .map_err(ConnectError::Sync)?;
    }
    if let Some(address) = &config.http_listen {
        sync.register_transport("http", HttpTransport::builder().bind(address))
            .await
            .map_err(ConnectError::Sync)?;
    }
    if config.iroh || test_port.is_some() || config.http_listen.is_some() {
        sync.accept_connections()
            .await
            .map_err(ConnectError::Sync)?;
    }
    tracing::info!(device_key = %instance.id(), "Local Eidetica sync identity");
    for peer in &config.http_peers {
        if config.http_listen.is_none() || peer.address.trim().is_empty() {
            return Err(ConnectError::Config(
                "`eidetica.sync.http_peers` requires `http_listen` and a non-empty peer address"
                    .into(),
            ));
        }
        let peer_pubkey = eidetica::PublicKey::from_prefixed_string(&peer.device_key)
            .map_err(|e| ConnectError::Config(format!("invalid http_peers device_key: {e}")))?;
        let tree_id = eidetica::entry::ID::parse(&peer.database)
            .map_err(|e| ConnectError::Config(format!("invalid http_peers database: {e}")))?;
        // An incoming HTTP handshake establishes neither the reverse route nor
        // the tree relationship. Register both locally; the SDK checks the
        // expected device on dial, independently of database authorization.
        sync.register_sync_peer(eidetica::sync::SyncPeerInfo {
            peer_pubkey,
            tree_id,
            addresses: vec![eidetica::sync::Address::http(&peer.address)],
            auth: None,
            display_name: None,
        })
        .await
        .map_err(ConnectError::Sync)?;
    }
    for raw_ticket in &config.tickets {
        let ticket = raw_ticket
            .parse::<DatabaseTicket>()
            .map_err(ConnectError::Sync)?;
        sync.sync_with_ticket(&ticket)
            .await
            .map_err(ConnectError::Sync)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use eidetica::NewAccount;
    use eidetica::backend::database::InMemory;
    use eidetica::crdt::Doc;
    use eidetica::service::ServiceServer;
    use eidetica::store::DocStore;
    use tokio::sync::watch;

    use super::*;
    use crate::config::EideticaSyncConfig;

    fn settings(connection: String, username: &str) -> EideticaConfig {
        EideticaConfig {
            connection,
            login: EideticaLoginConfig {
                username: username.into(),
                password: Some("test-password".into()),
            },
            sync: None,
        }
    }

    async fn populated_snapshot(username: &str) -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eidetica.json");
        let (instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password(username, "test-password"),
        )
        .await
        .unwrap();
        let identity = user.get_default_key().unwrap().to_string();
        let named_key = user.add_private_key(Some("agent-key")).await.unwrap();
        let mut db_settings = Doc::new();
        db_settings.set("name", "legacy-agent");
        let db = user.create_database(db_settings, &named_key).await.unwrap();
        db.with_transaction(|tx| async move {
            tx.get_store::<DocStore>("fixture")
                .await?
                .set("value", "preserved")
                .await
        })
        .await
        .unwrap();
        let root = db.root_id().to_string();
        instance.snapshot_to_path(&path).unwrap();
        (dir, identity, root)
    }

    async fn service_fixture(
        username: &str,
    ) -> (
        tempfile::TempDir,
        watch::Sender<()>,
        tokio::task::JoinHandle<eidetica::Result<()>>,
        Instance,
        String,
    ) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("service.sock");
        let (instance, _) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password(username, "test-password"),
        )
        .await
        .unwrap();
        let server = ServiceServer::bind(instance.clone(), &socket)
            .await
            .unwrap();
        let (shutdown, receiver) = watch::channel(());
        let task = tokio::spawn(server.run(receiver));
        let url = format!("unix://{}", socket.display());
        (dir, shutdown, task, instance, url)
    }

    #[test]
    fn required_boundary_rejects_missing_settings_and_empty_passwords() {
        let missing = Config::default();
        assert!(
            required_settings(&missing)
                .unwrap_err()
                .to_string()
                .contains("missing `eidetica`")
        );

        for password in [None, Some("")] {
            let mut config = Config {
                execution: Some(ExecutionRole::Executor),
                eidetica: Some(settings("memory://".into(), "chaz")),
                ..Config::default()
            };
            config.eidetica.as_mut().unwrap().login.password = password.map(str::to_owned);
            assert!(
                required_settings(&config)
                    .unwrap_err()
                    .to_string()
                    .contains("non-empty `eidetica.login.password`")
            );
        }

        let no_role: Config = serde_yaml::from_str(
            "eidetica:\n  connection: memory://\n  login:\n    username: chaz\n    password: test-password\n",
        )
        .unwrap();
        assert!(
            required_settings(&no_role)
                .unwrap_err()
                .to_string()
                .contains("execution")
        );
    }

    #[test]
    fn config_parses_roles_targets_and_native_sync_settings() {
        let yaml = r#"
execution: client
eidetica:
  connection: postgres://user:db-secret@db/chaz
  login:
    username: shared-chaz
    password: secret
  sync:
    iroh: true
    http_listen: 127.0.0.1:8765
    tickets: ["eidetica:?db=sha256:00"]
    http_peers:
      - { device_key: 'ed25519:abc', database: 'db', address: '127.0.0.1:8766' }
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let (eidetica, role) = required_settings(&config).unwrap();
        assert_eq!(role, ExecutionRole::Client);
        assert_eq!(eidetica.connection, "postgres://user:db-secret@db/chaz");
        let sync = eidetica.sync.as_ref().unwrap();
        assert!(sync.iroh);
        assert_eq!(sync.http_listen.as_deref(), Some("127.0.0.1:8765"));
        assert_eq!(sync.http_peers[0].address, "127.0.0.1:8766");
        let debug = format!("{eidetica:?}");
        assert!(!debug.contains("secret"));
        assert!(!debug.contains("user:db-secret"));
    }

    #[test]
    fn config_accepts_every_native_connection_target_without_shadow_validation() {
        for connection in [
            "sqlite://./chaz.db",
            "postgres://user@db/chaz",
            "memory:///var/lib/chaz/eidetica.json",
            "unix:///run/eidetica/service.sock",
        ] {
            let yaml = format!(
                "execution: executor\neidetica:\n  connection: {connection}\n  login:\n    username: chaz\n    password: test-password\n"
            );
            let config: Config = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(required_settings(&config).unwrap().0.connection, connection);
        }
    }

    #[test]
    fn service_detection_ignores_surrounding_whitespace_and_case() {
        assert!(is_service_connection("unix:///run/eidetica.sock"));
        assert!(is_service_connection("UNIX:///run/eidetica.sock"));
        assert!(is_service_connection("  unix:///run/eidetica.sock  "));
        assert!(!is_service_connection("sqlite://./chaz.db"));
    }

    #[test]
    fn strict_sqlite_validation_does_not_create_a_missing_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.db");
        let config = settings(format!("sqlite://{}", path.display()), "chaz");
        let error = validate_strict_target(&config).unwrap_err();
        assert!(error.to_string().contains("initialise it explicitly"));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn direct_connect_preserves_legacy_identity_data_and_named_key() {
        let (_dir, identity, root) = populated_snapshot("legacy-chaz").await;
        let path = _dir.path().join("eidetica.json");
        let connected = connect_with(
            &settings(format!("memory://{}", path.display()), "legacy-chaz"),
            ExecutionRole::Executor,
        )
        .await
        .unwrap();

        assert_eq!(
            connected.capabilities.ownership(),
            InstanceOwnership::Direct
        );
        assert!(connected.capabilities.runs_agents());
        assert_eq!(
            connected.user.get_default_key().unwrap().to_string(),
            identity
        );
        let root = eidetica::entry::ID::parse(&root).unwrap();
        let key = connected.user.find_keys_by_display_name("agent-key")[0].clone();
        let db = connected
            .user
            .open_database_with_key(&root, &key)
            .await
            .unwrap();
        let store = db.get_store_viewer::<DocStore>("fixture").await.unwrap();
        assert_eq!(store.get_string("value").await.unwrap(), "preserved");
    }

    #[tokio::test]
    async fn strict_direct_connect_never_provisions_or_falls_back() {
        let error = connect_with(&settings("memory://".into(), "chaz"), ExecutionRole::Client)
            .await
            .err()
            .expect("an empty direct target must not be provisioned");
        assert!(error.to_string().contains("not initialised"));
    }

    #[tokio::test]
    async fn unsupported_target_is_rejected_by_eidetica_without_sqlite_fallback() {
        let error = connect_with(
            &settings("mysql://localhost/chaz".into(), "chaz"),
            ExecutionRole::Client,
        )
        .await
        .err()
        .expect("unsupported targets must fail");
        assert!(error.to_string().contains("did you mean `postgres://`"));
    }

    #[tokio::test]
    async fn sqlite_target_preserves_existing_login_and_rejects_an_empty_store() {
        let populated = tempfile::tempdir().unwrap();
        let path = populated.path().join("eidetica.db");
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let backend = eidetica::backend::database::Sqlite::connect(&url)
            .await
            .unwrap();
        let (created, user) = Instance::create_backend(
            Box::new(backend),
            NewAccount::with_password("legacy-chaz", "test-password"),
        )
        .await
        .unwrap();
        let identity = user.get_default_key().unwrap();
        drop(user);
        drop(created);

        let connected = connect_with(&settings(url, "legacy-chaz"), ExecutionRole::Client)
            .await
            .unwrap();
        assert_eq!(
            connected.capabilities.ownership(),
            InstanceOwnership::Direct
        );
        assert_eq!(connected.user.get_default_key().unwrap(), identity);
        drop(connected);

        let empty = tempfile::tempdir().unwrap();
        let empty_path = empty.path().join("empty.db");
        let empty_url = format!("sqlite://{}?mode=rwc", empty_path.display());
        drop(
            eidetica::backend::database::Sqlite::connect(&empty_url)
                .await
                .unwrap(),
        );
        let strict_url = format!("sqlite://{}", empty_path.display());
        let error = connect_with(&settings(strict_url, "chaz"), ExecutionRole::Client)
            .await
            .err()
            .expect("an uninitialised SQLite target must be rejected");
        assert!(
            error.to_string().contains("not initialised"),
            "unexpected strict-connect error: {error:?}"
        );
    }

    #[tokio::test]
    async fn http_peers_persist_across_restart_without_granting_database_access() {
        use eidetica::account::types::SyncSettings;
        use eidetica::auth::{AuthKey, Permission};
        use eidetica::sync::{Address, SyncError};

        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("daemon.db").display()
        );
        let (daemon, user) =
            Instance::connect_or_create(&url, NewAccount::with_password("daemon", "test-password"))
                .await
                .unwrap();
        let daemon_key = daemon.id();
        let daemon_account_key = user.unwrap().get_default_key().unwrap();
        drop(daemon);

        let (bridge, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("bridge", "test-password"),
        )
        .await
        .unwrap();
        let bridge_key = bridge.id();
        let owner = user.get_default_key().unwrap();
        let mut trees = Vec::new();
        for (name, shared) in [("agent", true), ("other-shared", true), ("private", false)] {
            let mut settings = Doc::new();
            settings.set("name", name);
            let db = user.create_database(settings, &owner).await.unwrap();
            if shared {
                let tx = db.new_transaction().await.unwrap();
                tx.get_settings()
                    .unwrap()
                    .set_auth_key(
                        &daemon_account_key,
                        AuthKey::active(Some("daemon"), Permission::Read),
                    )
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
            }
            user.track_database(db.root_id().clone(), &owner, SyncSettings::enabled())
                .await
                .unwrap();
            trees.push(db);
        }
        let [agent, other, private] = trees.as_slice() else {
            unreachable!();
        };
        let before = private.snapshot().await.unwrap();
        let listener = EideticaSyncConfig {
            http_listen: Some("127.0.0.1:0".into()),
            ..Default::default()
        };
        configure_sync(&bridge, &listener).await.unwrap();
        let bridge_sync = bridge.sync().unwrap();
        let bridge_address = bridge_sync.get_server_address_for("http").await.unwrap();

        let mut config = settings(url, "daemon");
        config.sync = Some(listener);
        let daemon = connect_with(&config, ExecutionRole::Executor)
            .await
            .unwrap();
        let sync = daemon.instance.sync().unwrap();
        let daemon_address = sync.get_server_address_for("http").await.unwrap();
        // The bridge advertises a real listening endpoint, but an inbound
        // HTTP handshake does not authorize that endpoint as a return route.
        assert_eq!(
            bridge_sync
                .connect_to_peer(&Address::http(&daemon_address))
                .await
                .unwrap(),
            daemon_key
        );
        assert!(
            sync.get_peer_addresses(&bridge_key, Some("http"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            sync.get_tree_peers(agent.root_id())
                .await
                .unwrap()
                .is_empty()
        );
        sync.stop_server().await.unwrap();
        drop(sync);
        drop(daemon);

        // A valid device key is required, and the HTTP listener must answer
        // as that device. The bridge's account key is deliberately the wrong identity.
        config.sync.as_mut().unwrap().http_peers = [&bridge_key, &owner]
            .map(|key| crate::config::HttpPeer {
                device_key: key.to_string(),
                database: agent.root_id().to_string(),
                address: bridge_address.clone(),
            })
            .into();
        let daemon = connect_with(&config, ExecutionRole::Executor)
            .await
            .unwrap();
        let sync = daemon.instance.sync().unwrap();
        let signer = daemon.user.get_signing_key(&daemon_account_key).unwrap();
        let denied = sync
            .sync_tree_with_peer_auth(
                &owner,
                agent.root_id(),
                Some(&signer),
                Some("daemon"),
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&denied, eidetica::Error::Sync(e) if matches!(e.as_ref(), SyncError::HandshakeFailed(s) if s.contains("answered as"))),
            "{denied}"
        );
        assert!(!daemon.instance.has_entry(agent.root_id()).await);
        assert!(
            sync.is_tree_synced_with_peer(&bridge_key, agent.root_id())
                .await
                .unwrap()
        );
        assert!(
            sync.get_tree_peers(other.root_id())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            sync.get_tree_peers(private.root_id())
                .await
                .unwrap()
                .is_empty()
        );
        sync.sync_tree_with_peer_auth(
            &bridge_key,
            agent.root_id(),
            Some(&signer),
            Some("daemon"),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(daemon.instance.has_entry(agent.root_id()).await);
        sync.stop_server().await.unwrap();
        drop(sync);
        drop(daemon);

        config.sync.as_mut().unwrap().http_peers.clear();
        let daemon = connect_with(&config, ExecutionRole::Executor)
            .await
            .unwrap();
        let sync = daemon.instance.sync().unwrap();
        assert_eq!(daemon.instance.id(), daemon_key);
        assert!(
            sync.is_tree_synced_with_peer(&bridge_key, agent.root_id())
                .await
                .unwrap()
        );
        assert!(!daemon.instance.has_entry(other.root_id()).await);
        sync.sync_tree_with_peer_auth(
            &bridge_key,
            other.root_id(),
            Some(&signer),
            Some("daemon"),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(daemon.instance.has_entry(other.root_id()).await);

        let denied = sync
            .sync_tree_with_peer_auth(
                &bridge_key,
                private.root_id(),
                Some(&signer),
                Some("daemon"),
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&denied, eidetica::Error::Sync(e) if matches!(e.as_ref(), SyncError::Network(s) if s.contains("provided key is not authorized"))),
            "{denied}"
        );
        assert!(!daemon.instance.has_entry(private.root_id()).await);
        assert_eq!(private.snapshot().await.unwrap(), before);
        assert!(
            sync.get_tree_peers(private.root_id())
                .await
                .unwrap()
                .is_empty()
        );
        sync.stop_server().await.unwrap();
        bridge_sync.stop_server().await.unwrap();
    }

    #[tokio::test]
    async fn bad_direct_login_is_actionable() {
        let (_dir, _, _) = populated_snapshot("real-user").await;
        let path = _dir.path().join("eidetica.json");
        for (username, password) in [
            ("wrong-user", "test-password"),
            ("real-user", "wrong-password"),
        ] {
            let mut config = settings(format!("memory://{}", path.display()), username);
            config.login.password = Some(password.into());
            let error = connect_with(&config, ExecutionRole::Client)
                .await
                .err()
                .expect("invalid direct credentials must be rejected");
            assert!(matches!(error, ConnectError::Login { .. }));
            assert!(error.to_string().contains(username));
            assert!(!error.to_string().contains(password));
        }
    }

    #[tokio::test]
    async fn required_role_is_enforced_by_an_unforgeable_executor_capability() {
        let (client_dir, _, _) = populated_snapshot("client").await;
        let direct_client = connect_with(
            &settings(
                format!(
                    "memory://{}",
                    client_dir.path().join("eidetica.json").display()
                ),
                "client",
            ),
            ExecutionRole::Client,
        )
        .await
        .unwrap();
        assert_eq!(
            direct_client.capabilities.execution(),
            ExecutionRole::Client
        );
        assert!(matches!(
            direct_client.capabilities.executor(),
            Err(ConnectError::Capability(_))
        ));

        let (_server_dir, shutdown, task, _server, url) = service_fixture("executor").await;
        let service_executor = connect_with(&settings(url, "executor"), ExecutionRole::Executor)
            .await
            .unwrap();
        assert_eq!(
            service_executor.capabilities.execution(),
            ExecutionRole::Executor
        );
        service_executor.capabilities.executor().unwrap();
        assert!(!service_executor.capabilities.administers_sync());
        drop(service_executor);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn service_clients_share_login_and_open_per_database_keys() {
        let (_dir, shutdown, task, server, url) = service_fixture("shared-chaz").await;
        let mut owner_user = server
            .login_account("shared-chaz", "test-password")
            .await
            .unwrap();
        let key = owner_user.add_private_key(Some("agent-key")).await.unwrap();
        let db = owner_user.create_database(Doc::new(), &key).await.unwrap();
        let root = db.root_id().clone();
        let default_key = owner_user.get_default_key().unwrap();
        let callback_db = owner_user
            .create_database(Doc::new(), &default_key)
            .await
            .unwrap();
        let callback_root = callback_db.root_id().clone();

        let first = connect_with(
            &settings(url.clone(), "shared-chaz"),
            ExecutionRole::Executor,
        )
        .await
        .unwrap();
        let second = connect_with(&settings(url, "shared-chaz"), ExecutionRole::Client)
            .await
            .unwrap();
        assert_eq!(first.capabilities.ownership(), InstanceOwnership::Service);
        assert!(first.capabilities.runs_agents());
        assert!(!second.capabilities.runs_agents());
        assert!(!second.capabilities.administers_backend());
        first.capabilities.executor().unwrap();
        assert!(matches!(
            second.capabilities.executor(),
            Err(ConnectError::Capability(_))
        ));

        for connected in [&first, &second] {
            let selected = connected.user.find_keys_by_display_name("agent-key")[0].clone();
            connected
                .user
                .open_database_with_key(&root, &selected)
                .await
                .unwrap();
        }

        let observer_db = second.user.open_database(&callback_root).await.unwrap();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let _callback = observer_db
            .on_write(move |latest, _| {
                let _ = event_tx.send(latest.clone());
                std::future::ready(Ok(()))
            })
            .await
            .unwrap();
        let initial = tokio::time::timeout(std::time::Duration::from_secs(2), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let writer_db = first.user.open_database(&callback_root).await.unwrap();
        writer_db
            .with_transaction(|tx| async move {
                tx.get_store::<DocStore>("fixture")
                    .await?
                    .set("from", "first-client")
                    .await
            })
            .await
            .unwrap();
        let changed = tokio::time::timeout(std::time::Duration::from_secs(2), event_rx.recv())
            .await
            .expect("the daemon must push another client's write")
            .expect("the observer callback channel must remain open");
        assert_ne!(initial, changed);
        assert_eq!(observer_db.snapshot().await.unwrap(), changed);

        drop(first);
        drop(second);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn service_rejects_owner_settings_without_fallback_or_mutation() {
        let (_dir, shutdown, task, server, url) = service_fixture("shared-chaz").await;
        let before_identity = server.id();
        let mut config = settings(url, "shared-chaz");
        config.sync = Some(EideticaSyncConfig::default());
        let error = connect_with(&config, ExecutionRole::Client)
            .await
            .err()
            .expect("service owner settings must be rejected");
        assert!(error.to_string().contains("owner-only"));
        assert_eq!(server.id(), before_identity);
        server
            .login_account("shared-chaz", "test-password")
            .await
            .expect("rejected client settings must leave the daemon usable");
        assert!(
            server.sync().is_none(),
            "client validation must not enable daemon sync"
        );
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn unavailable_service_and_bad_login_are_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let unavailable = settings(
            format!("unix://{}", dir.path().join("missing.sock").display()),
            "shared-chaz",
        );
        assert!(matches!(
            connect_with(&unavailable, ExecutionRole::Client)
                .await
                .err()
                .expect("an unavailable endpoint must fail"),
            ConnectError::Connection(_)
        ));

        let (_server_dir, shutdown, task, _server, url) = service_fixture("real-user").await;
        for (username, password) in [
            ("wrong-user", "test-password"),
            ("real-user", "wrong-password"),
        ] {
            let mut config = settings(url.clone(), username);
            config.login.password = Some(password.into());
            let error = connect_with(&config, ExecutionRole::Client)
                .await
                .err()
                .expect("invalid service credentials must be rejected");
            assert!(matches!(error, ConnectError::Login { .. }));
            assert!(!error.to_string().contains(password));
        }
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[test]
    fn reconnect_backoff_is_bounded() {
        assert_eq!(
            service_reconnect_delay(0),
            std::time::Duration::from_millis(250)
        );
        assert_eq!(
            service_reconnect_delay(1),
            std::time::Duration::from_millis(500)
        );
        assert_eq!(
            service_reconnect_delay(20),
            std::time::Duration::from_secs(5)
        );
    }

    #[test]
    fn server_slot_clear_prevents_stale_generation_access() {
        let slot = ServerSlot::default();
        assert!(slot.get().is_none());
        slot.clear();
        assert!(slot.get().is_none());
    }

    #[tokio::test]
    async fn service_probe_detects_shutdown_and_fresh_connect_recovers() {
        let (dir, shutdown, task, _owner, url) = service_fixture("shared-chaz").await;
        let config = settings(url.clone(), "shared-chaz");
        let connected = connect_with(&config, ExecutionRole::Client).await.unwrap();
        probe_service(&connected.instance).await.unwrap();

        drop(shutdown);
        task.await.unwrap().unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            probe_service(&connected.instance),
        )
        .await
        .expect("dead service probe must not hang")
        .unwrap_err();
        assert!(
            error.is_transient_service(),
            "unexpected probe error: {error}"
        );
        drop(connected);

        let socket = dir.path().join("service.sock");
        let (owner, _) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("shared-chaz", "test-password"),
        )
        .await
        .unwrap();
        let service = ServiceServer::bind(owner, &socket).await.unwrap();
        let (shutdown, receiver) = watch::channel(());
        let task = tokio::spawn(service.run(receiver));
        let replacement = connect_with(&config, ExecutionRole::Client).await.unwrap();
        probe_service(&replacement.instance).await.unwrap();
        drop(replacement);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn login_failure_is_terminal_not_reconnectable() {
        let (_dir, shutdown, task, _owner, url) = service_fixture("real-user").await;
        let error = connect_with(&settings(url, "wrong-user"), ExecutionRole::Executor)
            .await
            .err()
            .unwrap();
        assert!(matches!(error, ConnectError::Login { .. }));
        assert!(!error.is_transient_service());
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn replacement_waits_for_shutdown_before_reconnect() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (instance, _) = crate::test_support::fresh_eidetica().await;
        let mut generation = FinishingGeneration {
            instance: instance.clone(),
            finish: None,
            events: events.clone(),
            cleanup_failures: 1,
        };
        let reconnect_events = events.clone();
        let replacement = replace_service_generation(&mut generation, || async move {
            reconnect_events.lock().unwrap().push("reconnected");
            Ok(FinishingGeneration {
                instance,
                finish: None,
                events: reconnect_events,
                cleanup_failures: 0,
            })
        });
        tokio::pin!(replacement);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut replacement)
                .await
                .is_err()
        );
        assert_eq!(events.lock().unwrap().as_slice(), ["incomplete"]);
        replacement.await.unwrap();
        assert_eq!(
            events.lock().unwrap().as_slice(),
            ["incomplete", "generation_replacement", "reconnected"]
        );
    }

    /// A generation whose transport work ends on its own, plus a record of
    /// the order supervision tore it down in.
    struct FinishingGeneration {
        instance: Instance,
        finish: Option<tokio::sync::oneshot::Receiver<anyhow::Result<()>>>,
        events: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
        cleanup_failures: u8,
    }

    impl ServiceGeneration for FinishingGeneration {
        fn instance(&self) -> Instance {
            self.instance.clone()
        }

        async fn finished(&mut self) -> anyhow::Result<()> {
            match self.finish.take() {
                Some(receiver) => receiver.await.unwrap_or_else(|_| Ok(())),
                None => std::future::pending().await,
            }
        }

        async fn shutdown(&mut self, cause: CleanupCause) -> Result<(), String> {
            if self.cleanup_failures > 0 {
                self.cleanup_failures -= 1;
                self.events.lock().unwrap().push("incomplete");
                return Err("injected incomplete cleanup".into());
            }
            self.events.lock().unwrap().push(cause.as_str());
            Ok(())
        }
    }

    #[tokio::test]
    async fn terminal_shutdown_releases_sessions_with_stalled_service_replies() {
        stalled_daemon(false).await;
    }

    #[tokio::test]
    async fn daemon_accepts_slow_reply_then_stops_on_silence() {
        stalled_daemon(true).await;
    }

    async fn stalled_daemon(expire: bool) {
        use std::{sync::Arc, time::Duration};

        use eidetica::service::protocol::{ServerFrame, ServiceResponse, read_frame, write_frame};
        use tokio::net::{UnixListener, UnixStream};
        use tokio::sync::Notify;
        use tokio::time::timeout;

        use crate::backends::BackendManager;
        use crate::server::{BuildOptions, McpReadiness, build};

        timeout(
            Duration::from_secs(290), // includes two virtual clock jumps
            Box::pin(async {
                let (dir, shutdown, service, _owner, url) = service_fixture("executor").await;
                let socket = url.strip_prefix("unix://").unwrap().to_owned();
                let proxy_socket = dir.path().join("proxy.sock");
                let listener = UnixListener::bind(&proxy_socket).unwrap();
                let (stall, stalled) = watch::channel(false);
                let probe_reply_held = Arc::new(Notify::new());
                let proxy = tokio::spawn({
                    let probe_reply_held = probe_reply_held.clone();
                    async move {
                        let (client, _) = listener.accept().await.unwrap();
                        let service = UnixStream::connect(socket).await.unwrap();
                        let (mut input, mut output) = client.into_split();
                        let (mut replies, mut requests) = service.into_split();
                        let upstream = tokio::io::copy(&mut input, &mut requests);
                        let downstream = async {
                            let mut slow_reply = expire;
                            while let Some(frame) = read_frame::<_, serde_json::Value>(&mut replies)
                                .await
                                .unwrap()
                            {
                                if *stalled.borrow() && matches!(
                                    serde_json::from_value(frame.clone()),
                                    Ok(ServerFrame::Response(response))
                                        if matches!(*response, ServiceResponse::InstanceMetadata(_))
                                ) {
                                    if !slow_reply {
                                        probe_reply_held.notify_one();
                                        std::future::pending::<()>().await;
                                    }
                                    // The 1s cooldown must not count against the read.
                                    tokio::time::pause();
                                    tokio::time::advance(Duration::from_millis(119_250)).await;
                                    tokio::time::resume();
                                    slow_reply = false;
                                } else if *stalled.borrow() && !expire {
                                    continue;
                                }
                                write_frame(&mut output, &frame).await.unwrap();
                            }
                        };
                        tokio::select! { _ = upstream => {}, _ = downstream => {} }
                    }
                });

                let mut config = Config {
                    eidetica: Some(settings(
                        format!("unix://{}", proxy_socket.display()),
                        "executor",
                    )),
                    execution: Some(ExecutionRole::Executor),
                    ..Config::default()
                };
                let connected = connect(&config).await.unwrap();
                let mut built = build(
                    &mut config,
                    connected.instance,
                    connected.user,
                    BuildOptions::local(
                        dir.path().join("config.yaml"),
                        connected.capabilities,
                        vec![],
                        McpReadiness::Deferred,
                    ),
                )
                .await
                .unwrap();
                let backend = BackendManager::new(&None, built.secret_store.clone());
                let mut ids = Vec::new();
                for source in ["shutdown-first", "shutdown-second"] {
                    let (id, db) = built.registry.create_session(Some(source)).await.unwrap();
                    built
                        .server
                        .register_session(&db, backend.clone(), None, None)
                        .await
                        .unwrap();
                    assert!(built.server.runtime_owner_of(&id.0).is_some());
                    ids.push(id.0);
                }

                // Keep the socket open and requests flowing. Confirm that the proxy
                // actually receives and withholds the live service probe's reply.
                stall.send(true).unwrap();
                let server = built.server.clone();
                let retained = built.instance();
                let stopped = std::cell::Cell::new(false);
                ids.sort();
                timeout(
                    Duration::from_secs(if expire { 260 } else { 30 }),
                    supervise_service(
                        &mut built,
                        || async { panic!("unexpected reconnect") },
                        || async {
                            probe_reply_held.notified().await;
                            let mut registered = server.registered_session_ids().await;
                            registered.sort();
                            assert_eq!(registered, ids);
                            if expire {
                                let mut queued = std::pin::pin!(probe_service(&retained));
                                assert!(futures::poll!(&mut queued).is_pending());
                                // Resume even if supervision stops polling this listener to drain.
                                tokio::spawn(async {
                                    tokio::time::pause();
                                    tokio::time::advance(Duration::from_secs(121)).await;
                                    tokio::time::resume();
                                })
                                .await
                                .unwrap();
                                timeout(Duration::from_secs(3), async {
                                    while !retained.remote_connection().unwrap().is_closed()
                                        || !server.registered_session_ids().await.is_empty()
                                    {
                                        tokio::time::sleep(Duration::from_millis(10)).await;
                                    }
                                }).await.expect("silent daemon must retire and drain before shutdown");
                                assert!(queued.await.is_err());
                                assert!(probe_service(&retained).await.is_err());
                                stopped.set(true);
                            }
                            Some(ShutdownSignal::Term)
                        },
                    ),
                )
                .await
                .expect("terminal shutdown waited for stalled Eidetica replies")
                .unwrap();
                assert_eq!(stopped.get(), expire, "daemon exited without waiting for shutdown");
                if !expire {
                    assert!(!proxy.is_finished(), "proxy must stay open through shutdown");
                }
                for id in ids {
                    assert!(
                        built.server.runtime_owner_of(&id).is_none(),
                        "runtime claim leaked for {id}"
                    );
                }
                assert!(built.server.registered_session_ids().await.is_empty());

                proxy.abort();
                if let Err(error) = proxy.await {
                    assert!(error.is_cancelled());
                }
                drop(shutdown);
                service.await.unwrap().unwrap();
            }),
        )
        .await
        .expect("stalled-service shutdown test exceeded its total deadline");
    }

    #[tokio::test]
    async fn shutdown_listener_ending_without_a_signal_still_cleans_up() {
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(logs.reopen().unwrap())
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let (_dir, shutdown, task, _owner, url) = service_fixture("shared").await;
        let connected = connect_with(&settings(url, "shared"), ExecutionRole::Client)
            .await
            .unwrap();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut generation = FinishingGeneration {
            instance: connected.instance,
            finish: None,
            events: events.clone(),
            cleanup_failures: 0,
        };

        for (signal, cause) in [
            (None, "shutdown_listener_ended"),
            (Some(ShutdownSignal::CtrlC), "terminal_shutdown"),
        ] {
            supervise_service(
                &mut generation,
                || async { panic!("unexpected reconnect") },
                || std::future::ready(signal),
            )
            .await
            .unwrap();
            assert_eq!(events.lock().unwrap().pop(), Some(cause));
            let output = std::fs::read_to_string(logs.path()).unwrap();
            assert_eq!(
                output.contains("Service shutdown signal accepted"),
                signal.is_some()
            );
        }
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn supervision_tears_down_a_generation_that_finishes_on_its_own() {
        let (_dir, shutdown, task, _owner, url) = service_fixture("shared").await;
        let connected = connect_with(&settings(url.clone(), "shared"), ExecutionRole::Client)
            .await
            .unwrap();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut generation = FinishingGeneration {
            instance: connected.instance,
            finish: Some(finish_rx),
            cleanup_failures: 0,
            events: events.clone(),
        };
        let rebuilds = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rebuild_count = rebuilds.clone();
        let supervisor = tokio::spawn(async move {
            supervise_service(
                &mut generation,
                move || {
                    rebuild_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { anyhow::bail!("not expected") }
                },
                std::future::pending,
            )
            .await
        });
        finish_tx
            .send(Err(anyhow::anyhow!("transport exited")))
            .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), supervisor)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap_err().to_string(), "transport exited");
        assert_eq!(events.lock().unwrap().as_slice(), ["generation_finished"]);
        assert_eq!(rebuilds.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    tokio::task_local! {
        static PROBE_COOLDOWNS: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>;
    }

    // A scoped observer can freeze supervision exactly at cooldown entry, so a
    // report moved past the sleep cannot satisfy an eventual-log assertion.
    pub(super) async fn observe_probe_cooldown() {
        if let Ok(release) = PROBE_COOLDOWNS.try_with(|observer| {
            let (resume, release) = tokio::sync::oneshot::channel();
            observer.send(resume).unwrap();
            release
        }) {
            let _ = release.await;
        }
    }

    #[tokio::test]
    async fn daemon_recovery_requires_a_fresh_probe_after_adoption() {
        use crate::server::{BuildOptions, LocalAdoptionEvent, McpReadiness, build};
        use std::time::Duration;

        let logs = tempfile::NamedTempFile::new().unwrap();
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(logs.reopen().unwrap())
                .finish(),
        );
        let output = || std::fs::read_to_string(logs.path()).unwrap();
        let reports = || output().matches("runtime reopened and reconciled").count();
        tokio::time::timeout(
            Duration::from_secs(45),
            Box::pin(async {
                let (dir, shutdown, task, owner, url) = service_fixture("executor").await;
                let daemon = || async {
                    let mut config = Config {
                        eidetica: Some(settings(url.clone(), "executor")),
                        execution: Some(ExecutionRole::Executor),
                        ..Config::default()
                    };
                    let connected = connect(&config).await?;
                    build(
                        &mut config,
                        connected.instance,
                        connected.user,
                        BuildOptions::local(
                            dir.path().join("config.yaml"),
                            connected.capabilities,
                            vec![],
                            McpReadiness::Deferred,
                        ),
                    )
                    .await
                };
                let mut initial = daemon().await.unwrap();
                let (historical, _) = initial
                    .registry
                    .create_session(Some("historical"))
                    .await
                    .unwrap();
                drop(shutdown);
                task.await.unwrap().unwrap();
                let service = ServiceServer::bind(owner.clone(), dir.path().join("service.sock"))
                    .await
                    .unwrap();
                let (shutdown, receiver) = watch::channel(());
                let task = tokio::spawn(service.run(receiver));
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let (stop, stopped) = watch::channel(());
                let supervisor = supervise_service(
                    &mut initial,
                    || async {
                        let replacement = daemon().await?;
                        tx.send(replacement.server.clone()).unwrap();
                        Ok(replacement)
                    },
                    || {
                        let mut stopped = stopped.clone();
                        async move {
                            stopped.changed().await.ok()?;
                            Some(ShutdownSignal::Term)
                        }
                    },
                );
                tokio::pin!(supervisor);
                // On this current-thread runtime the rebuild starts its first read
                // in the same poll, before deferred startup can run.
                let server = tokio::select! {
                    biased;
                    result = &mut supervisor => panic!("unexpected exit: {result:?}"),
                    server = rx.recv() => server.unwrap(),
                };
                assert!(!server.is_startup_ready());
                assert_eq!(
                    reports(),
                    0,
                    "rebuild returned before adoption even started"
                );
                // Hold the sole historical attempt before it can open the session.
                let mut adoption = server.observe_local_adoption();
                let hold = server.registry().user_lock().await;
                assert_eq!(
                    adoption.recv().await,
                    Some(LocalAdoptionEvent::Started(historical.0.clone()))
                );
                assert!(server.is_startup_ready(), "processing gate should be open");
                assert!(!server.recovery_ready(), "last attempt is still in flight");
                assert!(output().contains("runtime reconciliation pending"));
                drop(shutdown);
                task.await.unwrap().unwrap();
                assert!(!server.recovery_ready());
                assert_eq!(
                    reports(),
                    0,
                    "reported recovery while the last attempt was held"
                );
                drop(hold);
                let service = ServiceServer::bind(owner, dir.path().join("service.sock"))
                    .await
                    .unwrap();
                let (shutdown, receiver) = watch::channel(());
                let task = tokio::spawn(service.run(receiver));
                let replacement = tokio::select! {
                    biased;
                    result = &mut supervisor => panic!("unexpected exit: {result:?}"),
                    server = rx.recv() => server.unwrap(),
                };
                assert!(!replacement.is_startup_ready());
                assert_eq!(reports(), 0);
                // Leave supervision unpolled across adoption. The successful read
                // already started on this socket must not confirm recovery.
                let mut adoption = replacement.observe_local_adoption();
                assert_eq!(
                    adoption.recv().await,
                    Some(LocalAdoptionEvent::Started(historical.0.clone()))
                );
                assert_eq!(
                    adoption.recv().await,
                    Some(LocalAdoptionEvent::InitiallyProbed(historical.0))
                );
                assert!(replacement.recovery_ready());

                let (cooldown_tx, mut cooldown_rx) = tokio::sync::mpsc::unbounded_channel();
                let supervisor = PROBE_COOLDOWNS.scope(cooldown_tx, &mut supervisor);
                tokio::pin!(supervisor);
                let resume = tokio::select! {
                    result = &mut supervisor => panic!("unexpected exit: {result:?}"),
                    resume = cooldown_rx.recv() => resume.unwrap(),
                };
                assert_eq!(reports(), 0, "credited a read begun before adoption");
                resume.send(()).unwrap();
                let _hold = tokio::select! {
                    result = &mut supervisor => panic!("unexpected exit: {result:?}"),
                    resume = cooldown_rx.recv() => resume.unwrap(),
                };
                assert_eq!(reports(), 1, "fresh reply must confirm before cooldown");
                stop.send(()).unwrap();
                supervisor.await.unwrap();
                assert_eq!(reports(), 1);
                drop(shutdown);
                task.await.unwrap().unwrap();
            }),
        )
        .await
        .expect("daemon recovery stalled");
    }

    #[tokio::test]
    async fn supervision_rebuilds_after_the_service_goes_away() {
        let (dir, shutdown, task, _owner, url) = service_fixture("shared").await;
        let connected = connect_with(&settings(url.clone(), "shared"), ExecutionRole::Client)
            .await
            .unwrap();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut generation = FinishingGeneration {
            instance: connected.instance,
            finish: None,
            cleanup_failures: 0,
            events: events.clone(),
        };
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let rebuilt = std::sync::Arc::new(std::sync::Mutex::new(None));
        let rebuilt_slot = rebuilt.clone();
        let rebuild_events = events.clone();
        let rebuild_url = url.clone();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let finish_rx = std::sync::Arc::new(std::sync::Mutex::new(Some(finish_rx)));
        let supervisor = tokio::spawn(async move {
            supervise_service(
                &mut generation,
                move || {
                    let events = rebuild_events.clone();
                    let url = rebuild_url.clone();
                    let rebuilt = rebuilt_slot.clone();
                    let finish_rx = finish_rx.clone();
                    async move {
                        events.lock().unwrap().push("rebuild-attempt");
                        let connected =
                            connect_with(&settings(url, "shared"), ExecutionRole::Client).await?;
                        *rebuilt.lock().unwrap() = Some(());
                        Ok(FinishingGeneration {
                            instance: connected.instance,
                            finish: finish_rx.lock().unwrap().take(),
                            cleanup_failures: 0,
                            events,
                        })
                    }
                },
                move || {
                    let mut stop_rx = stop_rx.clone();
                    async move {
                        while !*stop_rx.borrow() {
                            if stop_rx.changed().await.is_err() {
                                return None;
                            }
                        }
                        Some(ShutdownSignal::CtrlC)
                    }
                },
            )
            .await
        });

        // Kill the daemon: the first generation must be torn down before any
        // rebuild attempt, and rebuilds keep failing while the socket is gone.
        drop(shutdown);
        task.await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let seen = events.lock().unwrap().clone();
                if seen.len() >= 2 {
                    assert_eq!(seen[0], "generation_replacement");
                    assert!(seen[1..].iter().all(|event| *event == "rebuild-attempt"));
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        // Bring the daemon back on the same socket and the replacement lands.
        let socket = dir.path().join("service.sock");
        let _ = std::fs::remove_file(&socket);
        let (instance, _) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("shared", "test-password"),
        )
        .await
        .unwrap();
        let server = ServiceServer::bind(instance, &socket).await.unwrap();
        let (shutdown, receiver) = watch::channel(());
        let task = tokio::spawn(server.run(receiver));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while rebuilt.lock().unwrap().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        // Ordinary shutdown ends supervision through the replacement's teardown.
        stop_tx.send(true).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), supervisor)
            .await
            .unwrap()
            .unwrap();
        result.unwrap();
        assert_eq!(events.lock().unwrap().last(), Some(&"terminal_shutdown"));
        drop(finish_tx);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }
}
