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
use crate::session::roots::RootsError;

const SERVICE_RECONNECT_BASE: std::time::Duration = std::time::Duration::from_millis(250);
const SERVICE_RECONNECT_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a service open or read-only liveness probe may take before the
/// connection generation is declared unresponsive. A conservative operational
/// failure threshold, not a latency guarantee; writes are never put under it.
pub const SERVICE_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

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
    /// A read-only service read did not answer within its deadline. The
    /// connection may still be open, so this is a generation fault rather
    /// than a transient disconnect: supervision retires the connection and
    /// does not rebuild over it.
    #[error("Eidetica service unresponsive: {operation} did not answer within {elapsed:?}")]
    Unresponsive {
        operation: &'static str,
        elapsed: std::time::Duration,
    },
}

/// A read-only Eidetica operation during startup of an installed transport.
/// Never wrap writes: a disconnect does not tell us whether they committed.
#[derive(Debug, thiserror::Error)]
#[error("transport startup read failed: {0}")]
pub struct TransportStartupReadError(#[source] pub eidetica::Error);

// Eidetica releases pending RPCs on EOF or retirement with ConnectionAborted.
// A frame write can instead report the socket error directly. Do not treat
// backend I/O, protocol errors, or arbitrary std::io errors as disconnects.
pub(crate) fn service_disconnected(error: &eidetica::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(error, eidetica::Error::Io(io) if matches!(io.kind(),
        ConnectionAborted | ConnectionReset | BrokenPipe | NotConnected | UnexpectedEof))
}

impl ConnectError {
    /// Service open can also race the daemon's socket disappearing. Once
    /// open, retry only transport loss, not rejected credentials or settings.
    pub fn is_transient_service(&self) -> bool {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        match self {
            Self::Connection(error) => {
                service_disconnected(error)
                    || matches!(error, eidetica::Error::Io(io) if matches!(io.kind(), ConnectionRefused | NotFound))
            }
            Self::Login { source, .. } => service_disconnected(source),
            _ => false,
        }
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

/// A cheap authenticated read used by long-lived service clients to detect a
/// dead socket. It does not mutate state and is deliberately separate from
/// reconnect: callers must tear down their complete application runtime before
/// constructing a replacement. Bounded by [`SERVICE_READ_DEADLINE`].
pub async fn probe_service(instance: &Instance) -> Result<(), ConnectError> {
    probe_service_within(instance, SERVICE_READ_DEADLINE).await
}

/// [`probe_service`] with an explicit deadline. A connected socket whose
/// response queue is wedged returns [`ConnectError::Unresponsive`] instead of
/// waiting forever and leaving supervision green-but-inert.
pub async fn probe_service_within(
    instance: &Instance,
    deadline: std::time::Duration,
) -> Result<(), ConnectError> {
    let connection = instance.remote_connection().ok_or_else(|| {
        ConnectError::Config("service probe requires a `unix://` Eidetica connection".into())
    })?;
    match tokio::time::timeout(deadline, connection.get_instance_metadata()).await {
        Ok(result) => result.map(|_| ()).map_err(ConnectError::Connection),
        Err(_) => Err(ConnectError::Unresponsive {
            operation: "instance metadata probe",
            elapsed: deadline,
        }),
    }
}

/// Fence every handle on this instance's service connection and physically
/// close its socket. Pending callers, including started writes, settle with
/// native connection errors; a started write may still have committed, so
/// nothing is retried or replayed. Idempotent; no-op for direct backends.
pub fn retire_service_connection(instance: &Instance) {
    if let Some(connection) = instance.remote_connection() {
        connection.retire();
    }
}

/// Why the current generation is being cleaned up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupCause {
    TerminalShutdown,
    ShutdownListenerEnded,
    GenerationReplacement,
    GenerationFinished,
    ServiceProbeFailed,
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
            Self::Explicit => "explicit",
        }
    }
}

/// One application generation, retained by its caller across incomplete cleanup.
#[allow(async_fn_in_trait)]
pub trait ServiceGeneration: Sized {
    /// The connection this generation was built on; probed for liveness.
    fn instance(&self) -> Instance;

    /// Resolves when transport work ends; request-only generations stay pending.
    async fn finished(&mut self) -> anyhow::Result<()>;

    /// Bounded MCP cleanup failure leaves this generation available for retry.
    async fn shutdown(&mut self, cause: CleanupCause) -> Result<(), String>;

    /// Whether this generation finished its startup reconciliation. Only a
    /// reconciled generation re-arms automatic reconnect; a metadata answer
    /// alone is not progress.
    fn reconciled(&self) -> bool {
        true
    }

    /// Return a synchronous stop-admission and cancellation action to run
    /// before retiring the connection. Independent handles let supervision
    /// fence work while shutdown still owns the writes and task joins.
    fn fence_handle(&self) -> impl FnOnce() + use<Self> {
        || {}
    }

    /// Cleanup after the connection has been retired. Must not depend on
    /// further database reads or writes; best-effort database-backed hooks
    /// are skipped. Defaults to ordinary shutdown.
    async fn abandon(&mut self) -> Result<(), String> {
        self.shutdown(CleanupCause::ServiceProbeFailed).await
    }

    /// The existing supervisor remains the owner while retrying, never a
    /// detached reaper. A replacement cannot start on an incomplete result.
    async fn shutdown_complete(&mut self, cause: CleanupCause) {
        while let Err(error) = self.shutdown(cause).await {
            tracing::warn!(%error, "Generation cleanup incomplete; retaining ownership for retry");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    /// Abnormal-path teardown: fence, retire the connection so stalled and
    /// started requests settle with native errors, then clean up locally.
    async fn abandon_complete(&mut self) {
        self.fence_handle()();
        retire_service_connection(&self.instance());
        while let Err(error) = self.abandon().await {
            tracing::warn!(%error, "Faulted generation cleanup incomplete; retaining ownership for retry");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
}

impl ServiceGeneration for crate::server::BuiltServer {
    fn instance(&self) -> Instance {
        self.registry.instance().clone()
    }
    async fn finished(&mut self) -> anyhow::Result<()> {
        std::future::pending().await
    }
    async fn shutdown(&mut self, cause: CleanupCause) -> Result<(), String> {
        self.try_shutdown_with_cause(cause).await
    }
    fn reconciled(&self) -> bool {
        self.server.startup_reconciled()
    }
    fn fence_handle(&self) -> impl FnOnce() + use<> {
        crate::server::BuiltServer::fence_handle(self)
    }
    async fn abandon(&mut self) -> Result<(), String> {
        self.try_abandon().await
    }
}

/// One shutdown listener across cold construction, supervision and rebuilds.
/// Clones share the same signal, even while a build owns the supervisor's poll.
/// Drive construction futures to completion. Dropping one can discard a
/// candidate without draining started writes or stopping background tasks.
#[derive(Clone)]
pub struct ServiceStartup {
    shutdown: futures::future::Shared<futures::future::BoxFuture<'static, Option<ShutdownSignal>>>,
}

impl Default for ServiceStartup {
    fn default() -> Self {
        use futures::FutureExt;
        Self {
            shutdown: wait_for_shutdown().boxed().shared(),
        }
    }
}

impl ServiceStartup {
    /// Pass the same listener to [`supervise_service`].
    pub fn shutdown(&self) -> impl Future<Output = Option<ShutdownSignal>> + use<> {
        self.shutdown.clone()
    }

    /// Bound service open, then supervise account-session construction on the
    /// opened socket. Login may write, so it uses a separate draining guard.
    pub async fn connect(&self, config: &Config) -> anyhow::Result<ConnectedInstance> {
        let (settings, execution) = required_settings(config)?;
        let (instance, ownership) = if is_service_connection(&settings.connection) {
            self.open_service(settings).await?
        } else {
            open_instance(settings).await?
        };
        self.guard(
            instance.clone(),
            || {},
            async {
                anyhow::ensure!(self.shutdown.peek().is_none(), "shutdown before login");
                Ok(complete_connection(instance, ownership, settings, execution).await?)
            },
            async |_| {},
        )
        .await
    }

    async fn open_service(
        &self,
        settings: &EideticaConfig,
    ) -> anyhow::Result<(Instance, InstanceOwnership)> {
        let shutdown = self.shutdown();
        tokio::pin!(shutdown);
        // The handshake and metadata read precede login. Cancelling the open
        // drops the socket (or the last RemoteConnection handle after handshake)
        // without leaving a write to drain.
        let opened = tokio::select! {
            biased;
            signal = &mut shutdown => {
                if let Some(signal) = signal {
                    signal.log_accepted("service_startup");
                }
                anyhow::bail!("shutdown requested during Eidetica service open");
            }
            result = tokio::time::timeout(SERVICE_READ_DEADLINE, open_instance(settings)) => result,
        };
        match opened {
            Ok(result) => Ok(result?),
            Err(_) => {
                let error = ConnectError::Unresponsive {
                    operation: "service open (handshake and instance metadata)",
                    elapsed: SERVICE_READ_DEADLINE,
                };
                fault_until_shutdown(async {}, shutdown, error.into()).await
            }
        }
    }

    /// Guard runtime construction, not the duration of a healthy catalog
    /// scan. A direct owner has no service socket to probe.
    pub async fn build<G: ServiceGeneration>(
        &self,
        instance: Instance,
        build: impl Future<Output = anyhow::Result<G>>,
    ) -> anyhow::Result<G> {
        let mut candidate = self
            .guard(
                instance.clone(),
                || {},
                async {
                    // If shutdown won the very first poll, there is no work to drain.
                    anyhow::ensure!(
                        self.shutdown.peek().is_none(),
                        "shutdown before construction"
                    );
                    build.await
                },
                abandon_late_generation,
            )
            .await?;
        if instance.remote_connection().is_none() {
            return Ok(candidate);
        }

        // Best-effort discovery can swallow EOF and finish before the next
        // periodic probe. Require a fresh answer before handing off ownership;
        // this is not the post-reconciliation probe that re-arms recovery.
        let shutdown = self.shutdown();
        tokio::pin!(shutdown);
        tokio::select! {
            biased;
            signal = &mut shutdown => {
                if let Some(signal) = signal {
                    signal.log_accepted("service_startup");
                }
                candidate.abandon_complete().await;
                anyhow::bail!("shutdown requested during service construction");
            }
            result = probe_service(&instance) => match result {
                Ok(()) => Ok(candidate),
                Err(error) if error.is_transient_service() => {
                    candidate.abandon_complete().await;
                    Err(error.into())
                }
                Err(error) => fault_until_shutdown(candidate.abandon_complete(), shutdown, error.into()).await,
            }
        }
    }

    /// Bridge setup can still write login pointers after the server exists.
    /// Fence that server before retirement and retain it on setup errors too.
    pub async fn finish<G: ServiceGeneration>(
        &self,
        mut generation: G,
        setup: impl AsyncFnOnce(&mut G) -> anyhow::Result<()>,
    ) -> anyhow::Result<G> {
        let instance = generation.instance();
        let fence = generation.fence_handle();
        let service = instance.remote_connection().is_some();
        self.guard(
            instance,
            fence,
            async move {
                // Hand back the existing owner for abandonment without starting
                // new transports if shutdown preceded the first setup poll.
                if self.shutdown.peek().is_some() {
                    return Ok(generation);
                }
                if let Err(error) = setup(&mut generation).await {
                    if service {
                        generation.abandon_complete().await;
                    } else {
                        generation.shutdown_complete(CleanupCause::Explicit).await;
                    }
                    return Err(error);
                }
                Ok(generation)
            },
            abandon_late_generation,
        )
        .await
    }

    async fn guard<T>(
        &self,
        instance: Instance,
        fence: impl FnOnce(),
        build: impl Future<Output = anyhow::Result<T>>,
        discard_late: impl AsyncFnOnce(T),
    ) -> anyhow::Result<T> {
        use futures::FutureExt;

        if instance.remote_connection().is_none() {
            return build.await;
        }
        let failure = async {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if let Err(error) = probe_service(&instance).await {
                    break error;
                }
            }
        };
        let shutdown = self.shutdown();
        tokio::pin!(build, shutdown);
        let error = tokio::select! {
            biased;
            signal = &mut shutdown => {
                if let Some(signal) = signal {
                    signal.log_accepted("service_startup");
                }
                None
            }
            error = failure => Some(error),
            result = &mut build => return result,
        };
        let cleanup = async {
            fence();
            retire_service_connection(&instance);
            // Retain started writes until their native result. Best-effort
            // reads may let construction succeed even on a retired socket.
            match build.await {
                Ok(late) => {
                    discard_late(late).await;
                    None
                }
                Err(error) => Some(error),
            }
        };
        match error {
            Some(error) if error.is_transient_service() => {
                // Either the build or its probe can observe the same EOF first.
                // Don't start another attempt until the retired build has settled.
                let build_error = cleanup.await;
                // The listener was armed before construction. Check it again
                // before offering the supervisor another reconnect attempt.
                match shutdown.now_or_never() {
                    Some(Some(signal)) => signal.log_accepted("service_startup"),
                    Some(None) => {}
                    None => return Err(build_error.unwrap_or_else(|| error.into())),
                }
            }
            Some(error) => {
                let error =
                    anyhow::Error::from(error).context("Eidetica service construction failed");
                return fault_until_shutdown(async { drop(cleanup.await) }, shutdown, error).await;
            }
            None => {
                tracing::warn!(
                    "Stopping service construction; started writes may have committed and are not replayed"
                );
                cleanup.await;
            }
        }
        anyhow::bail!("shutdown requested during service construction")
    }
}

async fn abandon_late_generation(mut generation: impl ServiceGeneration) {
    generation.abandon_complete().await;
}

/// Recognize the known disconnect forms without walking arbitrary error
/// sources: root initialization errors can wrap EOF from an ambiguous write.
fn is_transient_rebuild_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ConnectError>()
        .is_some_and(ConnectError::is_transient_service)
        || error
            .downcast_ref::<eidetica::Error>()
            .is_some_and(service_disconnected)
        || matches!(
            error.downcast_ref::<RootsError>(),
            Some(RootsError::Unavailable { source, .. }) if service_disconnected(source)
        )
}

/// Borrow the caller's installed generation and settle its cleanup before
/// returning or rebuilding.
///
/// # Cancellation
/// Signal shutdown and keep awaiting supervision. A rebuild is awaited
/// directly, so it must observe the same signal (see [`ServiceStartup`]).
/// Dropping supervision releases the borrow but does not finish cleanup
/// or preserve a candidate owned by the rebuild future.
pub async fn supervise_service<G, Rebuild, RebuildFuture, Shutdown, ShutdownFuture>(
    generation: &mut G,
    rebuild: Rebuild,
    shutdown: Shutdown,
) -> anyhow::Result<()>
where
    G: ServiceGeneration,
    Rebuild: FnMut() -> RebuildFuture,
    RebuildFuture: std::future::Future<Output = anyhow::Result<G>>,
    Shutdown: Fn() -> ShutdownFuture,
    ShutdownFuture: std::future::Future<Output = Option<ShutdownSignal>>,
{
    supervise_service_within(generation, rebuild, shutdown, SERVICE_READ_DEADLINE).await
}

/// [`supervise_service`] with an explicit liveness-read deadline and the
/// same requirement to signal shutdown rather than cancel the future.
///
/// A disconnect rebuilds at most once per recovery epoch: the replacement must
/// pass a probe started after startup reconciliation to re-arm recovery.
/// An unresponsive read, or a second failure before that confirmation, is a
/// terminal generation fault: the connection is retired, the runtime is
/// cleaned up locally, and supervision stays quiescent until shutdown instead
/// of entering a reconnect loop over the same poisoned work.
pub async fn supervise_service_within<G, Rebuild, RebuildFuture, Shutdown, ShutdownFuture>(
    generation: &mut G,
    mut rebuild: Rebuild,
    shutdown: Shutdown,
    read_deadline: std::time::Duration,
) -> anyhow::Result<()>
where
    G: ServiceGeneration,
    Rebuild: FnMut() -> RebuildFuture,
    RebuildFuture: std::future::Future<Output = anyhow::Result<G>>,
    Shutdown: Fn() -> ShutdownFuture,
    ShutdownFuture: std::future::Future<Output = Option<ShutdownSignal>>,
{
    enum Exit {
        Stop(CleanupCause, anyhow::Result<()>),
        Disconnected(anyhow::Error),
    }

    let mut reconnect_attempt = 0u32;
    let mut awaiting_confirmation = false;
    let shutdown = shutdown();
    tokio::pin!(shutdown);
    loop {
        let instance = generation.instance();
        // EOF can settle the last adoption during the read or its cooldown.
        // Only a probe started after reconciliation can confirm recovery.
        let reconciled_before_probe = generation.reconciled();
        let probe = || probe_service_within(&instance, read_deadline);
        let cooldown = || tokio::time::sleep(std::time::Duration::from_secs(1));
        let current = probe();
        tokio::pin!(current);
        // Only proven disconnects enter recovery. In particular, an arbitrary
        // transport failure may wrap a socket error from an uncertain write.
        let exit = tokio::select! {
            // Arm the listener even if the first probe is already faulted.
            biased;
            signal = &mut shutdown => {
                let cause = if let Some(signal) = signal {
                    signal.log_accepted("steady_state");
                    CleanupCause::TerminalShutdown
                } else {
                    CleanupCause::ShutdownListenerEnded
                };
                Exit::Stop(cause, Ok(()))
            }
            result = generation.finished() => match result {
                Err(error) if error.downcast_ref::<TransportStartupReadError>()
                    .is_some_and(|read| service_disconnected(&read.0)) => Exit::Disconnected(error),
                other => Exit::Stop(CleanupCause::GenerationFinished, other),
            },
            result = async {
                (&mut current).await?;
                // Cleanup may win the select during cooldown. Leave it a fresh
                // probe and count this answer before another transport can fail.
                current.set(probe());
                if reconciled_before_probe {
                    reconnect_attempt = 0;
                    if awaiting_confirmation {
                        awaiting_confirmation = false;
                        tracing::info!("Eidetica service recovery confirmed; reconnect re-armed");
                    }
                }
                cooldown().await;
                Ok::<(), ConnectError>(())
            } => match result {
                Ok(()) => continue,
                Err(error) if error.is_transient_service() => Exit::Disconnected(error.into()),
                Err(error @ ConnectError::Unresponsive { .. }) => {
                    return fault_until_shutdown(generation.abandon_complete(), shutdown, error.into()).await;
                }
                Err(error) => {
                    current.set(probe());
                    Exit::Stop(CleanupCause::ServiceProbeFailed, Err(error.into()))
                }
            }
        };
        let (cause, result) = match exit {
            Exit::Stop(cause, result) => (cause, result),
            Exit::Disconnected(error) if awaiting_confirmation => {
                let error = error.context("Eidetica service failed again before a successful post-reconciliation probe; not rebuilding");
                return fault_until_shutdown(generation.abandon_complete(), shutdown, error).await;
            }
            Exit::Disconnected(error) => {
                tracing::warn!(%error, "Eidetica service disconnected; tearing down runtime before reconnect");
                retire_service_connection(&instance);
                replace_service_generation(generation, || async {
                    loop {
                        let delay = service_reconnect_delay(reconnect_attempt);
                        reconnect_attempt = reconnect_attempt.saturating_add(1);
                        tokio::select! {
                            biased;
                            signal = &mut shutdown => {
                                if let Some(signal) = signal {
                                    signal.log_accepted("reconnect_backoff");
                                }
                                anyhow::bail!("shutdown requested");
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                        match rebuild().await {
                            Ok(replacement) => {
                                tracing::info!("Eidetica service reconnected; runtime reopened, awaiting startup reconciliation");
                                return Ok(replacement);
                            }
                            Err(next) if is_transient_rebuild_error(&next) => {
                                tracing::warn!(error = %next, "Eidetica service reconnect failed");
                            }
                            Err(next) => return Err(next),
                        }
                    }
                }).await?;
                awaiting_confirmation = true;
                continue;
            }
        };

        // Keep the pending probe's original deadline, then keep probing even
        // if the socket only stalls partway through session shutdown hooks.
        let failure = async {
            loop {
                if let Err(error) = (&mut current).await {
                    break error;
                }
                current.set(probe());
                cooldown().await;
            }
        };
        let fence = generation.fence_handle();
        let cleanup = generation.shutdown_complete(cause);
        tokio::pin!(cleanup);
        tokio::select! {
            () = &mut cleanup => {}
            error = failure => {
                tracing::error!(%error, cause = cause.as_str(),
                    "Service failed during cleanup; retiring connection. Started writes may have committed and are not replayed");
                fence();
                retire_service_connection(&instance);
                // Don't drop in-flight writes, drained joins or MCP retries.
                cleanup.await;
            }
        }
        return result;
    }
}

/// Latch a terminal generation fault: report it before any cleanup await,
/// retire the connection, clean up locally, then stay quiescent until shutdown
/// so the failure stays visible rather than crash/restart cycling.
async fn fault_until_shutdown<T>(
    cleanup: impl Future<Output = ()>,
    mut shutdown: std::pin::Pin<&mut impl Future<Output = Option<ShutdownSignal>>>,
    error: anyhow::Error,
) -> anyhow::Result<T> {
    tracing::error!(
        error = format!("{error:#}"),
        "Eidetica service generation faulted; retiring connection. Queued requests fail; \
         started writes may or may not have committed and are not replayed. \
         Runtime stays stopped until restart"
    );
    tokio::pin!(cleanup);
    let shutdown_received = tokio::select! {
        signal = &mut shutdown => {
            if let Some(signal) = signal {
                signal.log_accepted("faulted");
            }
            // Preserve the cleanup future, including any in-flight joins or retries.
            cleanup.await;
            true
        }
        () = &mut cleanup => false,
    };
    tracing::error!("Faulted generation cleaned up; degraded until restart");
    if !shutdown_received && let Some(signal) = shutdown.await {
        signal.log_accepted("faulted");
    }
    Err(error)
}

/// Clean up the installed generation before reconnecting and replace it only
/// on success. Cancellation leaves the old value in the caller's slot, not
/// necessarily running. It does not preserve an in-flight candidate.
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
    let (instance, ownership) = open_instance(config).await?;
    complete_connection(instance, ownership, config, execution).await
}

async fn open_instance(
    config: &EideticaConfig,
) -> Result<(Instance, InstanceOwnership), ConnectError> {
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
    Ok((instance, ownership))
}

async fn complete_connection(
    instance: Instance,
    ownership: InstanceOwnership,
    config: &EideticaConfig,
    execution: ExecutionRole,
) -> Result<ConnectedInstance, ConnectError> {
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
    fn rebuild_does_not_retry_permanent_or_unrelated_io_errors() {
        use std::io::ErrorKind::{ConnectionAborted, InvalidData, PermissionDenied};
        for kind in [InvalidData, PermissionDenied] {
            let native = || eidetica::Error::Io(kind.into());
            assert!(!is_transient_rebuild_error(&native().into()));
            assert!(!ConnectError::Connection(native()).is_transient_service());
            assert!(
                !ConnectError::Login {
                    username: "user".into(),
                    source: native(),
                }
                .is_transient_service()
            );
        }
        assert!(!is_transient_rebuild_error(
            &std::io::Error::from(ConnectionAborted).into()
        ));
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
            reconciled: true,
        };
        let reconnect_events = events.clone();
        let replacement = replace_service_generation(&mut generation, || async move {
            reconnect_events.lock().unwrap().push("reconnected");
            Ok(FinishingGeneration {
                instance,
                finish: None,
                events: reconnect_events,
                cleanup_failures: 0,
                reconciled: true,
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
        reconciled: bool,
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

        fn reconciled(&self) -> bool {
            self.reconciled || self.events.lock().unwrap().contains(&"adoption-settled")
        }

        async fn abandon(&mut self) -> Result<(), String> {
            self.events.lock().unwrap().push("abandon");
            Ok(())
        }
    }

    #[tokio::test]
    async fn terminal_shutdown_releases_sessions_with_stalled_service_replies() {
        use std::{sync::Arc, time::Duration};

        use eidetica::service::protocol::{ServerFrame, ServiceResponse, read_frame, write_frame};
        use tokio::net::{UnixListener, UnixStream};
        use tokio::sync::Notify;
        use tokio::time::timeout;

        use crate::backends::BackendManager;
        use crate::server::{BuildOptions, McpReadiness, build};

        timeout(
            Duration::from_secs(50),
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
                            while let Some(frame) = read_frame::<_, serde_json::Value>(&mut replies)
                                .await
                                .unwrap()
                            {
                                if !*stalled.borrow() {
                                    write_frame(&mut output, &frame).await.unwrap();
                                } else if matches!(
                                    serde_json::from_value(frame),
                                    Ok(ServerFrame::Response(response))
                                        if matches!(*response, ServiceResponse::InstanceMetadata(_))
                                ) {
                                    probe_reply_held.notify_one();
                                }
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
                ids.sort();
                timeout(
                    Duration::from_secs(30),
                    supervise_service(
                        &mut built,
                        || async { panic!("unexpected reconnect") },
                        || async {
                            probe_reply_held.notified().await;
                            let mut registered = server.registered_session_ids().await;
                            registered.sort();
                            assert_eq!(registered, ids);
                            Some(ShutdownSignal::Term)
                        },
                    ),
                )
                .await
                .expect("terminal shutdown waited for stalled Eidetica replies")
                .unwrap();
                assert!(
                    !proxy.is_finished(),
                    "proxy must stay open through shutdown"
                );
                for id in ids {
                    assert!(
                        built.server.runtime_owner_of(&id).is_none(),
                        "runtime claim leaked for {id}"
                    );
                }
                assert!(built.server.registered_session_ids().await.is_empty());

                proxy.abort();
                assert!(proxy.await.unwrap_err().is_cancelled());
                drop(shutdown);
                service.await.unwrap().unwrap();
            }),
        )
        .await
        .expect("stalled-service shutdown test exceeded its total deadline");
    }

    #[tokio::test]
    async fn shutdown_listener_ending_without_a_signal_still_cleans_up() {
        // A parallel test can register the shared shutdown log callsite without a
        // subscriber, caching Interest::never even while this test captures logs.
        const CHILD: &str = "CHAZ_SHUTDOWN_LISTENER_TRACE_TEST_CHILD";
        const TEST: &str =
            "instance::tests::shutdown_listener_ending_without_a_signal_still_cleans_up";
        if std::env::var(CHILD).as_deref() != Ok("1") {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--color=never", "--format=pretty"])
                .env(CHILD, "1")
                .output()
                .expect("run isolated shutdown listener test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let passed = format!("test {TEST} ... ok");
            assert!(
                output.status.success() && stdout.lines().any(|line| line == passed),
                "isolated shutdown listener test exited with {}\n{stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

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
            reconciled: true,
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
            reconciled: true,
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
            reconciled: true,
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
                            reconciled: true,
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

    /// Forwards a real service socket and can withhold every response while
    /// still accepting requests: a connected but wedged response queue.
    async fn stalling_proxy(
        upstream: std::path::PathBuf,
        dir: &std::path::Path,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let path = dir.join("proxy.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let hold = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = hold.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = tokio::net::UnixStream::connect(&upstream).await else {
                    return;
                };
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
                });
                let held = held.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 64 * 1024];
                    loop {
                        let Ok(read) = server_read.read(&mut buffer).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        while held.load(Ordering::Acquire) {
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                        if client_write.write_all(&buffer[..read]).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (format!("unix://{}", path.display()), hold)
    }

    fn stop_signal() -> (
        tokio::sync::watch::Sender<bool>,
        impl Fn() -> futures::future::BoxFuture<'static, Option<ShutdownSignal>>,
    ) {
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        (stop_tx, move || {
            let mut stop_rx = stop_rx.clone();
            Box::pin(async move {
                while !*stop_rx.borrow() {
                    if stop_rx.changed().await.is_err() {
                        return None;
                    }
                }
                Some(ShutdownSignal::CtrlC)
            })
        })
    }

    async fn wait_for_event(
        events: &std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
        event: &'static str,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !events.lock().unwrap().contains(&event) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for `{event}`"));
    }

    #[tokio::test]
    async fn shutdown_before_bridge_setup_abandons_without_spawning() {
        use futures::FutureExt;
        let (_dir, shutdown, task, _owner, url) = service_fixture("partial").await;
        let connected = connect_with(&settings(url, "partial"), ExecutionRole::Client)
            .await
            .unwrap();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let generation = FinishingGeneration {
            instance: connected.instance,
            finish: None,
            events: events.clone(),
            cleanup_failures: 0,
            reconciled: false,
        };
        let startup = ServiceStartup {
            shutdown: async { Some(ShutdownSignal::CtrlC) }.boxed().shared(),
        };
        let result = startup
            .finish(generation, async |_| {
                panic!("shutdown already requested; must not start transports")
            })
            .await;
        assert!(result.is_err());
        assert_eq!(*events.lock().unwrap(), ["abandon"]);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn shutdown_during_construction_settles_and_abandons_late_generation() {
        use futures::FutureExt;
        let (dir, shutdown, task, _owner, _) = service_fixture("late").await;
        let (url, hold) = stalling_proxy(dir.path().join("service.sock"), dir.path()).await;
        let connected = connect_with(&settings(url, "late"), ExecutionRole::Client)
            .await
            .unwrap();
        hold.store(true, std::sync::atomic::Ordering::Release);
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let startup = ServiceStartup {
            shutdown: async { stop_rx.await.ok() }.boxed().shared(),
        };
        let result = startup.build(connected.instance.clone(), async {
            let connection = connected.instance.remote_connection().unwrap();
            let read = connection.get_instance_metadata();
            tokio::pin!(read);
            assert!(futures::poll!(&mut read).is_pending());
            stop_tx.send(ShutdownSignal::CtrlC).unwrap();
            assert!(read.await.is_err());
            events.lock().unwrap().push("settled");
            Ok(FinishingGeneration {
                instance: connected.instance,
                finish: None,
                events: events.clone(),
                cleanup_failures: 0,
                reconciled: false,
            })
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), result)
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(*events.lock().unwrap(), ["settled", "abandon"]);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn startup_eof_during_best_effort_hosted_discovery_rejects_candidate() {
        use futures::FutureExt;

        let (dir, daemon, task, _owner, url) = service_fixture("discovery").await;
        let mut config = Config {
            eidetica: Some(settings(url, "discovery")),
            execution: Some(ExecutionRole::Executor),
            ..Config::default()
        };
        let startup = ServiceStartup {
            shutdown: std::future::pending().boxed().shared(),
        };
        let connected = startup.connect(&config).await.unwrap();
        let instance = connected.instance.clone();
        let build = crate::server::build(
            &mut config,
            connected.instance,
            connected.user,
            crate::server::BuildOptions::local(
                dir.path().join("config.yaml"),
                connected.capabilities,
                Vec::new(),
                crate::server::McpReadiness::Deferred,
            ),
        );
        let disconnect = async move {
            drop(daemon);
            task.await.unwrap().unwrap();
        }
        .boxed();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::hosted_index::AFTER_CATALOG.scope(
                std::cell::Cell::new(Some(disconnect)),
                startup.build(instance, Box::pin(build)),
            ),
        )
        .await
        .expect("construction EOF must not latch");
        let error = result
            .err()
            .expect("must not install a disconnected server");
        assert!(is_transient_rebuild_error(&error), "{error:#}");
    }

    #[derive(Clone, Copy)]
    enum StartupEof {
        LoginFirst,
        CatalogFirst,
        RootsFirst,
        ProbeBeforeLogin,
        ProbeBeforeCatalog,
        ProbeBeforeRoots,
        ProbeBeforeSuccess,
        ProbeFirstWithBuildError,
        ProbeFirstWithShutdown,
    }

    const DISCONNECT_ORDERS: [StartupEof; 4] = [
        StartupEof::LoginFirst,
        StartupEof::CatalogFirst,
        StartupEof::ProbeBeforeLogin,
        StartupEof::ProbeBeforeCatalog,
    ];

    async fn startup_eof(order: StartupEof) -> anyhow::Result<FinishingGeneration> {
        use crate::session::SessionRegistry;
        use crate::session::roots::{RootKind, RootSetup};
        use futures::FutureExt;

        let (_dir, daemon, task, _owner, url) = service_fixture("startup-eof").await;
        let config = settings(url, "startup-eof");
        let (instance, _) = open_instance(&config).await.unwrap();
        let roots = matches!(order, StartupEof::RootsFirst | StartupEof::ProbeBeforeRoots);
        let catalog = matches!(
            order,
            StartupEof::CatalogFirst | StartupEof::ProbeBeforeCatalog
        );
        let user = if roots || catalog {
            Some(login(&instance, &config.login).await.unwrap())
        } else {
            None
        };
        let read_instance = instance.clone();
        let read = async move {
            match user {
                Some(user) if roots => {
                    let error = SessionRegistry::open(
                        read_instance,
                        user,
                        Default::default(),
                        RootSetup::RequireExisting,
                    )
                    .boxed()
                    .await
                    .err()
                    .expect("first reference lookup must fail on EOF");
                    assert!(
                        matches!(
                            error.downcast_ref::<RootsError>(),
                            Some(RootsError::Unavailable { kind: RootKind::Group, source })
                                if service_disconnected(source)
                        ),
                        "{error:#}"
                    );
                    return Err(error);
                }
                Some(user) => {
                    crate::hosted_index::build_from_user(&user).await?;
                }
                None => {
                    login(&read_instance, &config.login).await?;
                }
            }
            anyhow::bail!("unexpected success on a disconnected service")
        }
        .boxed();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let startup = ServiceStartup {
            shutdown: async { stop_rx.await.ok() }.boxed().shared(),
        };
        if matches!(
            order,
            StartupEof::LoginFirst | StartupEof::CatalogFirst | StartupEof::RootsFirst
        ) {
            drop(daemon);
            task.await.unwrap().unwrap();
            return startup.build(instance.clone(), read).await;
        }

        let probe_before_read = matches!(
            order,
            StartupEof::ProbeBeforeLogin
                | StartupEof::ProbeBeforeCatalog
                | StartupEof::ProbeBeforeRoots
        );
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (fenced_tx, fenced_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let guarded = startup.guard(
            instance.clone(),
            || fenced_tx.send(()).unwrap(),
            async {
                events.lock().unwrap().push("started");
                release_rx.await.unwrap();
                if probe_before_read {
                    let result = read.await;
                    events.lock().unwrap().push("settled");
                    return result;
                }
                events.lock().unwrap().push("settled");
                if matches!(order, StartupEof::ProbeFirstWithBuildError) {
                    return Err(ConnectError::Capability("injected build error").into());
                }
                Ok(FinishingGeneration {
                    instance: instance.clone(),
                    finish: None,
                    events: events.clone(),
                    cleanup_failures: 0,
                    reconciled: false,
                })
            },
            abandon_late_generation,
        );
        tokio::pin!(guarded);
        assert!(futures::poll!(&mut guarded).is_pending());
        assert_eq!(*events.lock().unwrap(), ["started"]);
        drop(daemon);
        task.await.unwrap().unwrap();
        tokio::select! {
            result = &mut guarded => panic!("returned before drain: {:?}", result.err()),
            fenced = fenced_rx => fenced.unwrap(),
        }
        assert_eq!(*events.lock().unwrap(), ["started"]);
        if matches!(order, StartupEof::ProbeFirstWithShutdown) {
            stop_tx.send(ShutdownSignal::CtrlC).unwrap();
            assert!(futures::poll!(&mut guarded).is_pending());
        }
        release_tx.send(()).unwrap();
        let result = guarded.await;
        if probe_before_read || matches!(order, StartupEof::ProbeFirstWithBuildError) {
            assert_eq!(*events.lock().unwrap(), ["started", "settled"]);
        } else {
            assert_eq!(*events.lock().unwrap(), ["started", "settled", "abandon"]);
        }
        result
    }

    async fn assert_cold_startup_eof_is_transient(order: StartupEof) -> anyhow::Error {
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), startup_eof(order))
            .await
            .expect("EOF must not latch a terminal startup fault")
            .err()
            .expect("must not hand off a disconnected generation");
        assert!(is_transient_rebuild_error(&error), "{error:#}");
        error
    }

    #[tokio::test]
    async fn cold_service_startup_eof_returns_transient_after_drain_in_either_order() {
        for order in DISCONNECT_ORDERS
            .into_iter()
            .chain([StartupEof::ProbeBeforeSuccess])
        {
            assert_cold_startup_eof_is_transient(order).await;
        }
    }

    #[tokio::test]
    async fn startup_probe_eof_yields_to_build_error_or_shutdown() {
        for order in [
            StartupEof::ProbeFirstWithBuildError,
            StartupEof::ProbeFirstWithShutdown,
        ] {
            let error =
                tokio::time::timeout(std::time::Duration::from_secs(10), startup_eof(order))
                    .await
                    .expect("startup must settle after drain")
                    .err()
                    .expect("must not hand off a disconnected generation");
            match order {
                StartupEof::ProbeFirstWithBuildError => assert!(matches!(
                    error.downcast_ref::<ConnectError>(),
                    Some(ConnectError::Capability("injected build error"))
                )),
                _ => assert_eq!(
                    error.to_string(),
                    "shutdown requested during service construction"
                ),
            }
        }
    }

    #[tokio::test]
    async fn service_rebuild_retries_startup_eof_in_either_order() {
        assert_rebuild_retries_startup_eof(DISCONNECT_ORDERS).await;
    }

    #[test]
    fn startup_roots_rebuild_rejects_permanent_errors_and_ambiguous_writes() {
        use crate::session::roots::RootKind;
        use std::io::ErrorKind;

        let kind = RootKind::Group;
        let eof = || std::io::Error::from(ErrorKind::UnexpectedEof).into();
        let inaccessible = RootsError::Unavailable {
            kind,
            source: std::io::Error::from(ErrorKind::PermissionDenied).into(),
        };
        assert!(
            inaccessible
                .to_string()
                .contains("repair the referenced database or its access")
        );
        for error in [
            inaccessible,
            RootsError::Initialize {
                kind,
                source: eof(),
            },
            RootsError::PartialInitialization {
                kind,
                id: eidetica::entry::ID::from_bytes("test root"),
                source: eof(),
            },
        ] {
            let error = anyhow::Error::from(error);
            assert!(!is_transient_rebuild_error(&error), "{error:#}");
        }
    }

    #[tokio::test]
    async fn cold_startup_roots_eof_build_first() {
        let error = assert_cold_startup_eof_is_transient(StartupEof::RootsFirst).await;
        assert!(!error.to_string().contains("repair"), "{error:#}");
    }

    #[tokio::test]
    async fn cold_startup_roots_eof_probe_first() {
        let error = assert_cold_startup_eof_is_transient(StartupEof::ProbeBeforeRoots).await;
        assert!(!error.to_string().contains("repair"), "{error:#}");
    }

    #[tokio::test]
    async fn rebuild_startup_roots_eof_build_first() {
        assert_rebuild_retries_startup_eof([StartupEof::RootsFirst]).await;
    }

    #[tokio::test]
    async fn rebuild_startup_roots_eof_probe_first() {
        assert_rebuild_retries_startup_eof([StartupEof::ProbeBeforeRoots]).await;
    }

    async fn assert_rebuild_retries_startup_eof(orders: impl IntoIterator<Item = StartupEof>) {
        let (_dir, daemon, task, _owner, url) = service_fixture("replacement").await;
        let settings = settings(url, "replacement");
        for order in orders {
            let instance = connect_with(&settings, ExecutionRole::Client)
                .await
                .unwrap()
                .instance;
            retire_service_connection(&instance);
            let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut installed = FinishingGeneration {
                instance,
                finish: None,
                events: events.clone(),
                cleanup_failures: 0,
                reconciled: true,
            };
            let mut failed_attempt = Some(order);
            let supervisor = supervise_service(
                &mut installed,
                || {
                    let attempt = failed_attempt.take();
                    let events = events.clone();
                    let settings = &settings;
                    async move {
                        if let Some(order) = attempt {
                            return startup_eof(order).await;
                        }
                        let instance = connect_with(settings, ExecutionRole::Client)
                            .await?
                            .instance;
                        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
                        finish_tx.send(Ok(())).unwrap();
                        Ok(FinishingGeneration {
                            instance,
                            finish: Some(finish_rx),
                            events,
                            cleanup_failures: 0,
                            reconciled: true,
                        })
                    }
                },
                std::future::pending,
            );
            tokio::time::timeout(std::time::Duration::from_secs(10), supervisor)
                .await
                .expect("EOF during rebuild must allow the next attempt")
                .unwrap();
            assert_eq!(
                *events.lock().unwrap(),
                ["generation_replacement", "generation_finished"]
            );
        }
        drop(daemon);
        task.await.unwrap().unwrap();
    }

    /// A connected socket whose responses stop is the incident shape: before
    /// the deadline the supervisor waited forever with queued reads stranded.
    /// Now it faults, retires the connection so the stranded read settles,
    /// cleans up through the abnormal path and never rebuilds.
    #[tokio::test]
    async fn unresponsive_service_faults_generation_and_settles_queued_reads() {
        let (dir, shutdown, task, _owner, _url) = service_fixture("stalled").await;
        let (proxy_url, hold) = stalling_proxy(dir.path().join("service.sock"), dir.path()).await;
        let connected = connect_with(&settings(proxy_url, "stalled"), ExecutionRole::Client)
            .await
            .unwrap();
        probe_service(&connected.instance).await.unwrap();

        hold.store(true, std::sync::atomic::Ordering::Release);
        let stranded_connection = connected.instance.remote_connection().unwrap();
        let stranded =
            tokio::spawn(async move { stranded_connection.get_instance_metadata().await });

        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut generation = FinishingGeneration {
            instance: connected.instance.clone(),
            finish: None,
            cleanup_failures: 0,
            reconciled: true,
            events: events.clone(),
        };
        let rebuilds = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rebuild_count = rebuilds.clone();
        let (stop_tx, stop) = stop_signal();
        let supervisor = tokio::spawn(async move {
            supervise_service_within(
                &mut generation,
                move || {
                    rebuild_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { anyhow::bail!("an unresponsive generation must not rebuild") }
                },
                stop,
                std::time::Duration::from_millis(500),
            )
            .await
        });

        // Withheld, not failed: the queued read is still pending mid-deadline.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(!stranded.is_finished(), "proxy must withhold responses");

        wait_for_event(&events, "abandon").await;
        let stranded = tokio::time::timeout(std::time::Duration::from_secs(5), stranded)
            .await
            .expect("retirement must settle the stranded read")
            .unwrap();
        assert!(stranded.is_err(), "stranded read must fail natively");
        assert!(
            probe_service_within(&connected.instance, std::time::Duration::from_secs(5))
                .await
                .unwrap_err()
                .is_transient_service(),
            "every clone of the retired connection is fenced"
        );

        // Quiescent and visible until an explicit stop; no rebuild attempted.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!supervisor.is_finished());
        stop_tx.send(true).unwrap();
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), supervisor)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("unresponsive"), "{error:#}");
        assert_eq!(events.lock().unwrap().as_slice(), ["abandon"]);
        assert_eq!(rebuilds.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn one_shot_shutdown_during_fault_cleanup_waits_for_retry() {
        use tracing::instrument::WithSubscriber;

        struct GatedAbandon {
            instance: Instance,
            gate: Option<(
                tokio::sync::oneshot::Sender<()>,
                tokio::sync::oneshot::Receiver<()>,
            )>,
            cleaned: bool,
        }
        impl ServiceGeneration for GatedAbandon {
            fn instance(&self) -> Instance {
                self.instance.clone()
            }
            async fn finished(&mut self) -> anyhow::Result<()> {
                std::future::pending().await
            }
            async fn shutdown(&mut self, cause: CleanupCause) -> Result<(), String> {
                panic!("expected fault abandonment, got {cause:?}");
            }
            async fn abandon(&mut self) -> Result<(), String> {
                if let Some((started, release)) = self.gate.take() {
                    started.send(()).unwrap();
                    release.await.unwrap();
                    return Err("injected incomplete abandonment".into());
                }
                self.cleaned = true;
                Ok(())
            }
        }

        let (dir, shutdown, task, _owner, _) = service_fixture("stalled").await;
        let (url, hold) = stalling_proxy(dir.path().join("service.sock"), dir.path()).await;
        let connected = connect_with(&settings(url, "stalled"), ExecutionRole::Client)
            .await
            .unwrap();
        hold.store(true, std::sync::atomic::Ordering::Release);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut generation = GatedAbandon {
            instance: connected.instance,
            gate: Some((started_tx, release_rx)),
            cleaned: false,
        };
        // Only active listeners can receive this pulse; a new listener misses it.
        let (signal, _) = tokio::sync::broadcast::channel(1);
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let supervisor = supervise_service_within(
                &mut generation,
                || async { panic!("unexpected reconnect") },
                || async { signal.subscribe().recv().await.ok() },
                std::time::Duration::from_millis(100),
            );
            tokio::pin!(supervisor);
            tokio::select! {
                result = &mut supervisor => panic!("exited before abandonment: {result:?}"),
                started = started_rx => started.unwrap(),
            }
            let _ = signal.send(ShutdownSignal::CtrlC);
            assert!(futures::poll!(&mut supervisor).is_pending());
            release_tx.send(()).unwrap();
            supervisor.await.unwrap_err()
        })
        // Don't first register the shared shutdown log callsite without a
        // subscriber while the parallel listener test is capturing that log.
        .with_subscriber(tracing_subscriber::registry())
        .await
        .expect("must exit after abandonment without a second shutdown signal");
        assert!(error.to_string().contains("unresponsive"), "{error:#}");
        assert!(generation.cleaned, "must retry incomplete abandonment");
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn no_hook_cleanup_after_shutdown_signal_keeps_connection() {
        cleanup_with_stalled_service(CleanupCause::TerminalShutdown).await;
    }

    #[tokio::test]
    async fn no_hook_cleanup_after_bridge_finishes_keeps_connection() {
        cleanup_with_stalled_service(CleanupCause::GenerationFinished).await;
    }

    #[tokio::test]
    async fn faulted_runtime_cleanup_completes_over_a_wedged_connection() {
        cleanup_with_stalled_service(CleanupCause::ServiceProbeFailed).await;
    }

    async fn cleanup_with_stalled_service(cause: CleanupCause) {
        let (dir, shutdown, task, _owner, _url) = service_fixture("wedged").await;
        let (proxy_url, hold) = stalling_proxy(dir.path().join("service.sock"), dir.path()).await;
        let connected = connect_with(
            &settings(proxy_url.clone(), "wedged"),
            ExecutionRole::Executor,
        )
        .await
        .unwrap();
        let mut config: Config = serde_yaml::from_str(&format!(
            "execution: executor\neidetica:\n  connection: {proxy_url}\n  login: {{username: wedged, password: test-password}}\n"
        ))
        .unwrap();
        let mut built = crate::server::build(
            &mut config,
            connected.instance,
            connected.user,
            crate::server::BuildOptions {
                config_path: dir.path().join("config.yaml"),
                run_routine_engine: false,
                run_agent_loop: true,
                extra_auto_approved_tools: Vec::new(),
                mcp_readiness: crate::server::McpReadiness::Deferred,
                targeted_session: None,
            },
        )
        .await
        .unwrap();
        assert!(!built.server.extensions().has_session_shutdown_hooks());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !built.server.startup_reconciled() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("deferred startup reconciles on a healthy connection");
        let (_conv, db) = built.registry.create_session(Some("room")).await.unwrap();
        let backend = crate::backends::BackendManager::with_mock(
            std::sync::Arc::new(crate::test_support::MockBackend::new()),
            crate::security::SecretStore::new(built.registry.chaz_peer().clone()).await,
        );
        built
            .server
            .register_session(&db, backend, None, None)
            .await
            .unwrap();
        // Generation-owned work parked in a read that will never be answered.
        let stuck_instance = built.registry.instance().clone();
        let stuck_finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stuck_flag = stuck_finished.clone();
        hold.store(true, std::sync::atomic::Ordering::Release);
        built.server.track_task(tokio::spawn(async move {
            let _ = stuck_instance
                .remote_connection()
                .unwrap()
                .get_instance_metadata()
                .await;
            stuck_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }));

        let server = built.server.clone();
        let instance = built.instance();
        let faulted = cause == CleanupCause::ServiceProbeFailed;
        let deadline = if faulted {
            std::time::Duration::from_millis(500)
        } else {
            // No-hook cleanup must finish within the test timeout, without
            // relying on probe expiry to unblock a database request.
            std::time::Duration::from_secs(30)
        };
        let exit = async {
            if cause == CleanupCause::GenerationFinished {
                let mut generation = crate::bridge::process::BridgeGeneration::new(
                    built,
                    std::sync::Arc::new(tokio::sync::Notify::new()),
                );
                let (tx, rx) = tokio::sync::oneshot::channel();
                generation.spawn(async move {
                    rx.await.unwrap();
                    anyhow::bail!("transport ended")
                });
                let supervisor = supervise_service_within(
                    &mut generation,
                    || async { panic!("unexpected reconnect") },
                    std::future::pending,
                    deadline,
                );
                tokio::pin!(supervisor);
                assert!(futures::poll!(&mut supervisor).is_pending());
                tx.send(()).unwrap();
                assert_eq!(supervisor.await.unwrap_err().to_string(), "transport ended");
            } else {
                let (tx, stop) = stop_signal();
                let supervisor = supervise_service_within(
                    &mut built,
                    || async { panic!("unexpected reconnect") },
                    stop,
                    deadline,
                );
                tokio::pin!(supervisor);
                assert!(futures::poll!(&mut supervisor).is_pending());
                if faulted {
                    // Let the probe expire first. Fault cleanup must finish
                    // before the supervisor receives a shutdown signal.
                    tokio::select! {
                        result = &mut supervisor => panic!("unexpected exit: {result:?}"),
                        () = async {
                            while !server.registered_session_ids().await.is_empty() {
                                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                            }
                        } => {}
                    }
                    tx.send(true).unwrap();
                    assert!(
                        supervisor
                            .await
                            .unwrap_err()
                            .to_string()
                            .contains("unresponsive")
                    );
                } else {
                    tx.send(true).unwrap();
                    supervisor.await.unwrap();
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), exit)
            .await
            .expect("terminal cleanup must complete without a second signal or service reply");
        assert!(server.registered_session_ids().await.is_empty());
        assert!(
            !stuck_finished.load(std::sync::atomic::Ordering::SeqCst),
            "cancelled work must not resume"
        );
        hold.store(false, std::sync::atomic::Ordering::Release);
        let probe = probe_service_within(&instance, std::time::Duration::from_secs(5)).await;
        if faulted {
            assert!(probe.unwrap_err().is_transient_service());
        } else {
            probe.expect("normal cleanup must leave the connection usable");
        }
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn blocked_shutdown_hook_requires_connection_retirement() {
        use std::{
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            time::Duration,
        };

        use crate::extension::{
            Extension, ExtensionHub, ExtensionInstance, HookKind, PeerHandles, ScopeCtx,
            handler::{HandlerFuture, HookHandlerSessionShutdown},
            instance::InstantiateFuture,
            manifest::ExtensionManifest,
        };
        use crate::hosted_index::HostedIndex;
        use crate::session::{SessionRegistry, roots::RootSetup};

        #[derive(Clone)]
        struct ShutdownRead {
            instance: Instance,
            hold: Arc<AtomicBool>,
            read_failed: Arc<AtomicBool>,
        }
        impl Extension for ShutdownRead {
            fn name(&self) -> &'static str {
                "shutdown_read"
            }
            fn supported_hooks(&self) -> &[HookKind] {
                &[HookKind::SessionShutdown]
            }
            fn instantiate<'a>(&'a self, _ctx: ScopeCtx<'a>) -> InstantiateFuture<'a> {
                Box::pin(async {
                    let instance = ShutdownInstance(self.manifest(), Arc::new(self.clone()));
                    Ok(Arc::new(instance) as Arc<dyn ExtensionInstance>)
                })
            }
        }
        struct ShutdownInstance(ExtensionManifest, Arc<ShutdownRead>);
        impl ExtensionInstance for ShutdownInstance {
            fn manifest(&self) -> &ExtensionManifest {
                &self.0
            }
            fn session_shutdown_hook(&self) -> Option<Arc<dyn HookHandlerSessionShutdown>> {
                Some(self.1.clone())
            }
        }
        impl HookHandlerSessionShutdown for ShutdownRead {
            fn on_session_shutdown(&self) -> HandlerFuture<'_, ()> {
                Box::pin(async {
                    // Let the server load the hook context, then withhold the
                    // hook's own reply until retirement fails the pending RPC.
                    self.hold.store(true, Ordering::Release);
                    let connection = self.instance.remote_connection().unwrap();
                    let read = connection.get_instance_metadata();
                    tokio::pin!(read);
                    assert!(futures::poll!(&mut read).is_pending());
                    self.read_failed.store(
                        read.await
                            .is_err_and(|err| ConnectError::Connection(err).is_transient_service()),
                        Ordering::Release,
                    );
                })
            }
        }

        struct HookGeneration(Arc<crate::server::Server>, String);
        impl ServiceGeneration for HookGeneration {
            fn instance(&self) -> Instance {
                self.0.registry().instance().clone()
            }
            async fn finished(&mut self) -> anyhow::Result<()> {
                std::future::pending().await
            }
            async fn shutdown(&mut self, cause: CleanupCause) -> Result<(), String> {
                assert_eq!(cause, CleanupCause::TerminalShutdown);
                self.0.deregister_session(&self.1).await;
                self.0.shutdown().await;
                Ok(())
            }
        }

        let (dir, shutdown, task, _owner, _) = service_fixture("shutdown-hook").await;
        let (url, hold) = stalling_proxy(dir.path().join("service.sock"), dir.path()).await;
        let connected = connect_with(&settings(url, "shutdown-hook"), ExecutionRole::Executor)
            .await
            .unwrap();
        let agents = Arc::new(crate::agent::AgentRegistry::default());
        let registry = Arc::new(
            SessionRegistry::open(
                connected.instance,
                connected.user,
                agents.clone(),
                RootSetup::Initialize,
            )
            .await
            .unwrap(),
        );
        let read_failed = Arc::new(AtomicBool::new(false));
        let read = ShutdownRead {
            instance: registry.instance().clone(),
            hold: hold.clone(),
            read_failed: read_failed.clone(),
        };
        let peer = Arc::new(PeerHandles {
            registry: registry.clone(),
            agent_index: HostedIndex::empty("agent"),
            memory_bank_index: HostedIndex::empty("bank"),
            skill_bank_index: HostedIndex::empty("skill_bank"),
            embedder: None,
            secrets: None,
            server_slot: Default::default(),
            mcp_registry: Arc::new(crate::mcp::McpRegistry::new()),
            agent_state_allowlist: Default::default(),
            tool_registry: Arc::default(),
        });
        let mut hub = ExtensionHub::new();
        hub.set_peer_handles(peer.clone());
        hub.install_all(vec![Arc::new(read)]).await.unwrap();
        let backend = crate::backends::BackendManager::new(
            &None,
            crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
        );
        let server = crate::server::Server::new(
            registry.clone(),
            agents,
            peer.agent_index.clone(),
            peer.memory_bank_index.clone(),
            peer.skill_bank_index.clone(),
            peer.tool_registry.clone(),
            Arc::new(crate::tool::ToolPolicyRegistry::empty()),
            crate::test_support::permissive_security(),
            Default::default(),
            Default::default(),
            Arc::new(crate::tool_host::NativeToolHost::new()),
            Arc::new(hub),
            backend.clone(),
            peer.mcp_registry.clone(),
            Some(executor_for_role(ExecutionRole::Executor).unwrap()),
        );
        let (id, db) = registry.create_session(Some("room")).await.unwrap();
        server.extensions().record_active(&db).await.unwrap();
        server
            .register_session(&db, backend, None, None)
            .await
            .unwrap();
        let mut generation = HookGeneration(server.clone(), id.0);
        tokio::time::timeout(
            Duration::from_secs(5),
            supervise_service_within(
                &mut generation,
                || async { panic!("unexpected reconnect") },
                || std::future::ready(Some(ShutdownSignal::Term)),
                Duration::from_millis(500),
            ),
        )
        .await
        .expect("retirement must unblock the shutdown hook")
        .unwrap();
        assert!(server.registered_session_ids().await.is_empty());
        assert!(
            read_failed.load(Ordering::Acquire),
            "the hook's stalled read must fail"
        );
        hold.store(false, Ordering::Release);
        assert!(
            probe_service_within(registry.instance(), Duration::from_secs(5))
                .await
                .unwrap_err()
                .is_transient_service()
        );
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    async fn restart_service(
        dir: &std::path::Path,
        username: &str,
    ) -> (
        watch::Sender<()>,
        tokio::task::JoinHandle<eidetica::Result<()>>,
    ) {
        let socket = dir.join("service.sock");
        let _ = std::fs::remove_file(&socket);
        let (owner, _) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password(username, "test-password"),
        )
        .await
        .unwrap();
        let server = ServiceServer::bind(owner, &socket).await.unwrap();
        let (shutdown, receiver) = watch::channel(());
        (shutdown, tokio::spawn(server.run(receiver)))
    }

    /// Kill the service, let one replacement build, kill it again. A
    /// replacement whose last adoption settles on EOF must not be rebuilt
    /// over; a replacement probed after reconciliation recovers as before.
    async fn second_disconnect_rebuilds(replacement_reconciles: bool) -> Vec<&'static str> {
        let (dir, shutdown, task, _owner, url) = service_fixture("epoch").await;
        let connected = connect_with(&settings(url.clone(), "epoch"), ExecutionRole::Client)
            .await
            .unwrap();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut generation = FinishingGeneration {
            instance: connected.instance,
            finish: None,
            cleanup_failures: 0,
            reconciled: true,
            events: events.clone(),
        };
        let (built, mut replacements) = tokio::sync::mpsc::unbounded_channel();
        let rebuild_events = events.clone();
        let (stop_tx, stop) = stop_signal();
        let supervisor = tokio::spawn(async move {
            supervise_service_within(
                &mut generation,
                move || {
                    let events = rebuild_events.clone();
                    let url = url.clone();
                    let built = built.clone();
                    async move {
                        let connected =
                            connect_with(&settings(url, "epoch"), ExecutionRole::Client).await?;
                        events.lock().unwrap().push("rebuilt");
                        built.send(connected.instance.clone()).unwrap();
                        Ok(FinishingGeneration {
                            instance: connected.instance,
                            finish: None,
                            cleanup_failures: 0,
                            reconciled: replacement_reconciles,
                            events,
                        })
                    }
                },
                stop,
                std::time::Duration::from_secs(5),
            )
            .await
        });

        drop(shutdown);
        task.await.unwrap().unwrap();
        let (shutdown, task) = restart_service(dir.path(), "epoch").await;
        let replacement =
            tokio::time::timeout(std::time::Duration::from_secs(10), replacements.recv())
                .await
                .unwrap()
                .unwrap();
        // On this current-thread runtime the rebuild polls the supervisor's
        // first probe before yielding. A second read on the FIFO connection
        // confirms that answer without waiting out the one-second sleep.
        probe_service(&replacement).await.unwrap();
        tokio::task::yield_now().await;
        drop(shutdown);
        task.await.unwrap().unwrap();
        if !replacement_reconciles {
            // Model the final pending adoption releasing its ticket on EOF.
            assert!(
                probe_service(&replacement)
                    .await
                    .unwrap_err()
                    .is_transient_service()
            );
            events.lock().unwrap().push("adoption-settled");
        }
        let (shutdown, task) = restart_service(dir.path(), "epoch").await;
        if replacement_reconciles {
            tokio::time::timeout(std::time::Duration::from_secs(10), replacements.recv())
                .await
                .unwrap()
                .unwrap();
        } else {
            tokio::select! {
                _ = wait_for_event(&events, "abandon") => {}
                _ = replacements.recv() => panic!("stale probe re-armed recovery"),
            }
            // Several reconnect backoffs elapse; no further rebuild happens.
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            assert!(
                !supervisor.is_finished(),
                "faulted supervision stays quiescent"
            );
        }
        stop_tx.send(true).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), supervisor)
            .await
            .unwrap()
            .unwrap();
        if replacement_reconciles {
            result.unwrap();
        } else {
            let error = result.unwrap_err();
            assert!(
                format!("{error:#}").contains("before a successful post-reconciliation probe"),
                "{error:#}"
            );
        }
        drop(shutdown);
        task.await.unwrap().unwrap();
        events.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn adoption_settled_on_eof_does_not_rearm_recovery() {
        let events = second_disconnect_rebuilds(false).await;
        assert_eq!(
            events.as_slice(),
            [
                "generation_replacement",
                "rebuilt",
                "adoption-settled",
                "abandon"
            ]
        );
    }

    #[tokio::test]
    async fn transport_disconnect_during_probe_cooldown_rebuilds() {
        use std::time::Duration;

        let (_dir, shutdown, task, _owner, url) = service_fixture("transport").await;
        let settings = settings(url, "transport");
        let instance = connect_with(&settings, ExecutionRole::Client)
            .await
            .unwrap()
            .instance;
        retire_service_connection(&instance);
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut installed = FinishingGeneration {
            instance,
            finish: None,
            events: events.clone(),
            cleanup_failures: 0,
            reconciled: true,
        };
        let (tx, mut replacements) = tokio::sync::mpsc::unbounded_channel();
        let supervisor = supervise_service(
            &mut installed,
            || {
                let events = events.clone();
                let tx = tx.clone();
                let settings = &settings;
                async move {
                    let instance = connect_with(settings, ExecutionRole::Client)
                        .await?
                        .instance;
                    let (finish, receiver) = tokio::sync::oneshot::channel();
                    tx.send((instance.clone(), finish)).unwrap();
                    Ok(FinishingGeneration {
                        instance,
                        finish: Some(receiver),
                        events,
                        cleanup_failures: 0,
                        reconciled: true,
                    })
                }
            },
            std::future::pending,
        );
        let transport = async {
            let (instance, finish) = replacements.recv().await.unwrap();
            // The supervisor has submitted its first probe before yielding.
            // A second FIFO response puts this failure in its cooldown.
            probe_service(&instance).await.unwrap();
            let eof = std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
            finish
                .send(Err(TransportStartupReadError(eof.into()).into()))
                .unwrap();
            tokio::select! {
                next = replacements.recv() => next.unwrap().1.send(Ok(())).unwrap(),
                _ = wait_for_event(&events, "abandon") => panic!("answered probe did not re-arm recovery"),
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(biased; supervisor, transport)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            [
                "generation_replacement",
                "generation_replacement",
                "generation_finished"
            ]
        );
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reconciled_replacement_recovers_from_a_second_disconnect() {
        let events = second_disconnect_rebuilds(true).await;
        assert_eq!(
            events.as_slice(),
            [
                "generation_replacement",
                "rebuilt",
                "generation_replacement",
                "rebuilt",
                "terminal_shutdown"
            ]
        );
    }
}
