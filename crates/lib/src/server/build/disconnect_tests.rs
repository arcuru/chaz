use std::future::pending;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::{BuildOptions, BuiltServer, Config, McpReadiness, build};
use crate::backends::BackendManager;
use crate::config::{ExecutionRole, McpServerConfig, RuntimeMode};
use crate::extension::handler::{HandlerFuture, HookHandlerSessionShutdown};
use crate::extension::instance::{ExtensionInstance, InstantiateFuture, ScopeCtx};
use crate::extension::manifest::ExtensionManifest;
use crate::extension::{Extension, HookKind};
use crate::instance::tests::{service_fixture, settings};
use crate::instance::{
    ServiceGeneration, connect, probe_service, replace_service_generation, supervise_service,
};
use crate::mcp::{McpServerStatus, test_support::Fixture};
use crate::types::ConversationId;

const REBUILD: &str = "test reached rebuild";

tokio::task_local! {
    pub(super) static SHUTDOWN_HOOK: Arc<dyn Extension>;
}

struct ShutdownRecorder(Arc<AtomicUsize>);
struct ShutdownInstance(ExtensionManifest, Arc<AtomicUsize>);

impl Extension for ShutdownRecorder {
    fn name(&self) -> &'static str {
        "shutdown-recorder"
    }

    fn supported_hooks(&self) -> &[HookKind] {
        &[HookKind::SessionShutdown]
    }

    fn instantiate<'a>(&'a self, _: ScopeCtx<'a>) -> InstantiateFuture<'a> {
        Box::pin(async {
            Ok(Arc::new(ShutdownInstance(self.manifest(), self.0.clone()))
                as Arc<dyn ExtensionInstance>)
        })
    }
}

impl ExtensionInstance for ShutdownInstance {
    fn manifest(&self) -> &ExtensionManifest {
        &self.0
    }

    fn session_shutdown_hook(&self) -> Option<Arc<dyn HookHandlerSessionShutdown>> {
        Some(self.1.clone())
    }
}

impl HookHandlerSessionShutdown for AtomicUsize {
    fn on_session_shutdown(&self) -> HandlerFuture<'_, ()> {
        Box::pin(async {
            self.fetch_add(1, Ordering::SeqCst);
        })
    }
}

async fn daemon(
    dir: &Path,
    url: String,
    mcp: Option<McpServerConfig>,
) -> (BuiltServer, Arc<AtomicUsize>) {
    let mut config = Config {
        eidetica: Some(settings(url, "executor")),
        execution: Some(ExecutionRole::Executor),
        mcp_servers: mcp.map(|config| vec![config]),
        ..Config::default()
    };
    let connected = connect(&config).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let built = SHUTDOWN_HOOK
        .scope(
            Arc::new(ShutdownRecorder(calls.clone())),
            build(
                &mut config,
                connected.instance,
                connected.user,
                BuildOptions::local(
                    dir.join("config.yaml"),
                    connected.capabilities,
                    vec![],
                    McpReadiness::Deferred,
                ),
            ),
        )
        .await
        .unwrap();
    (built, calls)
}

async fn register_session(built: &BuiltServer) -> ConversationId {
    let (id, db) = built
        .registry
        .create_session(Some("registered"))
        .await
        .unwrap();
    let backend = BackendManager::new(&None, built.secret_store.clone());
    built
        .server
        .register_session(&db, backend, None, None)
        .await
        .unwrap();
    assert!(built.server.runtime_owner_of(&id.0).is_some());
    assert!(built.server.watched.lock().await.contains(&id.0));
    id
}

#[tokio::test]
async fn healthy_native_replacement_runs_database_backed_shutdown_hook() {
    timeout(
        Duration::from_secs(45),
        Box::pin(async {
            let (dir, shutdown, service, _owner, url) = service_fixture("executor").await;
            let (mut built, calls) = daemon(dir.path(), url, None).await;
            let id = register_session(&built).await;
            let instance = built.instance();
            probe_service(&instance).await.unwrap();
            let registry = built.registry.clone();
            let db_access = registry.user_lock().await;
            let replacement = replace_service_generation(&mut built, || async {
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    1,
                    "hook must run before rebuild"
                );
                anyhow::bail!(REBUILD)
            });
            tokio::pin!(replacement);
            assert!(futures::poll!(&mut replacement).is_pending());
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            drop(db_access);
            assert_eq!(replacement.await.unwrap_err().to_string(), REBUILD);
            assert!(registry.open_session(&id.0).await.is_ok());
            drop(shutdown);
            service.await.unwrap().unwrap();
        }),
    )
    .await
    .expect("healthy native replacement exceeded its deadline");
}

#[tokio::test]
async fn native_eof_joins_before_removal_and_retains_ownership_across_cleanup_retries() {
    let scenario = async {
        let (dir, shutdown, service, _owner, url) = service_fixture("executor").await;
        let socket = dir.path().join("proxy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let proxy = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut upstream = UnixStream::connect(url.strip_prefix("unix://").unwrap())
                .await
                .unwrap();
            tokio::io::copy_bidirectional(&mut client, &mut upstream)
                .await
                .unwrap();
        });
        let fixture = Fixture::new("term");
        let (mut built, calls) = daemon(
            dir.path(),
            format!("unix://{}", socket.display()),
            Some(fixture.config.clone()),
        )
        .await;
        let id = register_session(&built).await;
        let (unclaimed, db) = built
            .registry
            .create_session(Some("unclaimed"))
            .await
            .unwrap();
        let server = built.server.clone();
        let mcp = server.mcp_registry();
        mcp.wait_ready().await;
        let child = match &mcp.snapshot()[0].status {
            McpServerStatus::Running { server, .. } => server.clone(),
            _ => panic!("fixture did not run"),
        };
        let pid = child.process_id().await.expect("fixture child PID");
        child.inject_cleanup_failure(1);

        // An already-running blocking task cannot be aborted. This holds the
        // real generation join across polls without relying on scheduler timing.
        let (started, running) = oneshot::channel();
        let (release, released) = oneshot::channel();
        server
            .owned_tasks
            .lock()
            .unwrap()
            .push(tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = released.blocking_recv();
            }));
        running.await.unwrap();
        let instance = built.instance();
        let remote = instance.remote_connection().unwrap();
        assert!(!remote.is_closed());
        assert!(!proxy.is_finished());
        proxy.abort();
        assert!(proxy.await.unwrap_err().is_cancelled());
        // Let the SDK reader observe EOF before issuing another request.
        timeout(Duration::from_secs(5), async {
            while !remote.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the SDK did not observe EOF");
        assert!(
            probe_service(&instance)
                .await
                .unwrap_err()
                .is_transient_service()
        );

        {
            let supervisor = supervise_service(
                &mut built,
                || async { panic!("rebuilt during join") },
                pending,
            );
            tokio::pin!(supervisor);
            tokio::select! {
                biased;
                result = &mut supervisor => panic!("supervisor exited before join: {result:?}"),
                () = async {
                    while server.joining_tasks.try_lock().is_ok() {
                        tokio::task::yield_now().await;
                    }
                } => {}
            }
            assert!(server.is_session_open(&id.0).await);
            assert!(server.watched.lock().await.contains(&id.0));
            assert!(server.runtime_owner_of(&id.0).is_some());
            let error = server
                .claim_runtime(&db, "agent".into(), 0, RuntimeMode::Always)
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "service disconnected");
            assert!(server.runtime_owner_of(&unclaimed.0).is_none());
            // Drop the supervisor while it owns an unfinished join.
        }
        assert!(!server.joining_tasks.lock().await.is_empty());

        // Healthy hook preparation requires this lock. Holding it until rebuild
        // makes an attempted DB reopen observable even on an already-dead socket.
        let registry = built.registry.clone();
        let db_access = registry.user_lock().await;
        let rebuild = || async {
            assert!(server.joining_tasks.lock().await.is_empty());
            assert!(server.registered_session_ids().await.is_empty());
            assert!(server.runtime_owner_of(&id.0).is_none());
            assert!(!server.watched.lock().await.contains(&id.0));
            assert!(mcp.snapshot().is_empty());
            assert!(
                child.process_id().await.is_none(),
                "rebuild before explicit child reap"
            );
            anyhow::bail!(REBUILD)
        };
        let supervisor = supervise_service(&mut built, rebuild, pending);
        tokio::pin!(supervisor);
        assert!(futures::poll!(&mut supervisor).is_pending());
        assert!(
            server.joining_tasks.try_lock().is_err(),
            "retry did not resume the unfinished join"
        );
        assert!(server.is_session_open(&id.0).await);
        release.send(()).unwrap();

        // The injected failure closes stdin but leaves the child in the registry.
        // Wait for that observable boundary before allowing the next attempt.
        tokio::select! {
            biased;
            result = &mut supervisor => panic!("rebuild escaped injected MCP failure: {result:?}"),
            () = fixture.wait("eof") => {}
        }
        assert!(server.registered_session_ids().await.is_empty());
        assert!(server.runtime_owner_of(&id.0).is_none());
        assert_eq!(mcp.snapshot().len(), 1);
        assert_eq!(child.process_id().await, Some(pid));
        child.inject_cleanup_failure(0);
        assert_eq!(supervisor.await.unwrap_err().to_string(), REBUILD);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(db_access);
        drop(shutdown);
        service.await.unwrap().unwrap();
    };
    timeout(Duration::from_secs(45), Box::pin(scenario))
        .await
        .expect("native EOF cleanup exceeded its deadline");
}
