//! Assembling a fully-wired [`Server`] from a [`Config`] — the shared bootstrap
//! path for every chaz binary.
//!
//! All entry points share connection-backed session registries, backend model
//! metadata, command providers and a [`Server`]. Only executor-role processes
//! initialize tool credentials, embedding, runtime extensions and deferred
//! agent/schedule work. Clients retain the extension catalog and command
//! surface without installing those execution facilities.
//!
//! The caller opens eidetica (choosing the backend/path) and hands in the
//! `Instance` + `AccountSession`; [`build`] does everything else and returns the wired
//! [`Server`] plus the handles a bridge needs alongside it ([`BuiltServer`]).
//! Mode-specific behavior the config can't express is passed via
//! [`BuildOptions`].

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use tracing::{error, info, warn};

use crate::config::{self, Config};
use crate::instance::CleanupCause;
use crate::server::Server;
use crate::{
    agent, agent_db, backends, commands, db_kind, embedding, extension, extensions, grants,
    hosted_index, keyed_sync, mcp, routine, security, session, tool, tool_host, tools,
};

/// Which sessions an agent loop discovers beyond direct registration.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SessionDiscovery {
    /// Recover eligible catalog and bridge sessions, including after restart.
    Resident,
    /// Only follow Agent jobs published by this invocation.
    LocalJobs,
}

/// Knobs [`build`] can't infer from [`Config`] — behavior a one-shot CLI run and
/// a long-lived bridge decide differently.
pub struct BuildOptions {
    /// Path the config was loaded from; recorded on the server so `/agent
    /// reload` (and config reconcile) can re-read it.
    pub config_path: PathBuf,
    /// Spawn the routine engine (heartbeats + schedulers). Off for one-shot CLI runs.
    pub run_routine_engine: bool,
    /// Start the processing loop with this discovery scope. Clients, command
    /// mode and standalone transport bridges never run agents (`None`).
    pub agent_loop: Option<SessionDiscovery>,
    /// Tools to add to the auto-approved set on top of `config.security`. The
    /// CLI passes its non-interactive allowlist here so `shell`/`write_file`
    /// work under `--print` where there is no interactive approval.
    pub extra_auto_approved_tools: Vec<String>,
    /// Whether a turn may run before the configured MCP servers have
    /// finished starting. See [`McpReadiness`].
    pub mcp_readiness: McpReadiness,
    /// Limit hosted-index loading to the agents referenced by this session, or
    /// to configured defaults when the session will be created by the gateway.
    /// Used only by service-client TUI and one-shot paths.
    pub targeted_session: Option<String>,
}

impl BuildOptions {
    /// Options for a long-lived local executable (daemon or TUI). The mode may
    /// reduce what an executor starts, but can never grant work the connector
    /// capability denied.
    pub fn local(
        config_path: PathBuf,
        capabilities: crate::instance::InstanceCapabilities,
        extra_auto_approved_tools: Vec<String>,
        mcp_readiness: McpReadiness,
    ) -> Self {
        let executor = capabilities.runs_agents();
        Self {
            config_path,
            run_routine_engine: executor,
            agent_loop: executor.then_some(SessionDiscovery::Resident),
            extra_auto_approved_tools,
            mcp_readiness,
            targeted_session: (capabilities.ownership()
                == crate::instance::InstanceOwnership::Service
                && !executor)
                .then_some(String::new()),
        }
    }

    /// Options for one-shot local entry points. `--print` needs one agent
    /// turn; `cmd` must never start queued turns or autonomous work.
    pub fn local_oneshot(
        config_path: PathBuf,
        capabilities: crate::instance::InstanceCapabilities,
        run_agent_loop: bool,
        extra_auto_approved_tools: Vec<String>,
        mcp_readiness: McpReadiness,
    ) -> Self {
        let executor = capabilities.runs_agents();
        Self {
            config_path,
            run_routine_engine: false,
            agent_loop: (executor && run_agent_loop).then_some(SessionDiscovery::LocalJobs),
            extra_auto_approved_tools,
            mcp_readiness,
            targeted_session: (capabilities.ownership()
                == crate::instance::InstanceOwnership::Service
                && !executor)
                .then_some(String::new()),
        }
    }
}

#[cfg(test)]
mod build_options_tests {
    use super::*;
    use crate::config::{EideticaConfig, EideticaLoginConfig, ExecutionRole};

    fn capabilities(role: ExecutionRole) -> crate::instance::InstanceCapabilities {
        let config = EideticaConfig {
            connection: "unix:///tmp/chaz-test.sock".into(),
            login: EideticaLoginConfig {
                username: "chaz".into(),
                password: Some("test-password".into()),
            },
            sync: None,
        };
        crate::instance::capabilities_for_test(&config, role)
    }

    #[tokio::test]
    async fn missing_role_cannot_reach_runtime_build() {
        use eidetica::NewAccount;
        use eidetica::backend::database::InMemory;

        let (instance, user) = eidetica::Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("fixture", "test-password"),
        )
        .await
        .unwrap();
        let mut config = Config {
            eidetica: Some(EideticaConfig {
                connection: "memory://fixture".into(),
                login: EideticaLoginConfig {
                    username: "fixture".into(),
                    password: Some("test-password".into()),
                },
                sync: None,
            }),
            ..Default::default()
        };
        let opts = BuildOptions::local(
            PathBuf::from("config.yaml"),
            capabilities(ExecutionRole::Executor),
            Vec::new(),
            McpReadiness::Deferred,
        );
        let error = build(&mut config, instance, user, opts)
            .await
            .err()
            .expect("runtime build must reject an absent role before opening state");
        assert!(
            error.to_string().contains("missing required `execution:"),
            "unexpected build error: {error:#}"
        );
    }

    #[test]
    fn command_mode_never_installs_execution_work() {
        let options = BuildOptions::local_oneshot(
            PathBuf::from("config.yaml"),
            capabilities(ExecutionRole::Executor),
            false,
            Vec::new(),
            McpReadiness::Deferred,
        );
        assert!(options.agent_loop.is_none());
        assert!(!options.run_routine_engine);
    }

    #[test]
    fn client_mode_cannot_gain_execution_from_print_mode() {
        let options = BuildOptions::local_oneshot(
            PathBuf::from("config.yaml"),
            capabilities(ExecutionRole::Client),
            true,
            Vec::new(),
            McpReadiness::AwaitReady,
        );
        assert!(options.agent_loop.is_none());
        assert!(!options.run_routine_engine);
    }

    #[tokio::test]
    async fn incomplete_mcp_cleanup_keeps_built_generation_and_blocks_reconnect() {
        use crate::mcp::{McpServerStatus, test_support::Fixture};
        let f = Fixture::new("eof");
        let (instance, user) = crate::test_support::fresh_eidetica().await;
        let mut config: Config = serde_yaml::from_str("execution: executor\neidetica:\n  connection: sqlite:///tmp/unused-fixture.db\n  login: {username: test, password: test-password}\n").unwrap();
        config.mcp_servers = Some(vec![f.config.clone()]);
        let mut built = build(
            &mut config,
            instance,
            user,
            BuildOptions {
                config_path: f.dir.path().join("config.yaml"),
                run_routine_engine: false,
                agent_loop: Some(SessionDiscovery::Resident),
                extra_auto_approved_tools: Vec::new(),
                mcp_readiness: McpReadiness::Deferred,
                targeted_session: None,
            },
        )
        .await
        .unwrap();
        built.server.mcp_registry().wait_ready().await;
        let server = match &built.server.mcp_registry().snapshot()[0].status {
            McpServerStatus::Running { server, .. } => server.clone(),
            _ => panic!("fixture did not run"),
        };
        let pid = server.process_id().await;
        server.inject_cleanup_failure(1);
        assert!(
            built
                .try_shutdown()
                .await
                .unwrap_err()
                .contains("incomplete")
        );
        assert_eq!(server.process_id().await, pid);
        assert_eq!(built.server.mcp_registry().snapshot().len(), 1);
        let reconnected = std::sync::atomic::AtomicBool::new(false);
        {
            let replacement = crate::instance::replace_service_generation(&mut built, || async {
                assert!(
                    server.process_id().await.is_none(),
                    "old child must be reaped before reconnect"
                );
                reconnected.store(true, std::sync::atomic::Ordering::SeqCst);
                anyhow::bail!("fixture reconnect stopped")
            });
            tokio::pin!(replacement);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), &mut replacement)
                    .await
                    .is_err()
            );
            assert!(!reconnected.load(std::sync::atomic::Ordering::SeqCst));
            // Cancelling the owner-borrowing operation leaves built intact.
        }
        assert_eq!(built.server.mcp_registry().snapshot().len(), 1);
        server.inject_cleanup_failure(0);
        let result = crate::instance::replace_service_generation(&mut built, || async {
            assert!(server.process_id().await.is_none());
            reconnected.store(true, std::sync::atomic::Ordering::SeqCst);
            anyhow::bail!("fixture reconnect stopped")
        })
        .await;
        assert!(result.is_err());
        assert!(reconnected.load(std::sync::atomic::Ordering::SeqCst));
        assert!(built.server.mcp_registry().snapshot().is_empty());
        built.shutdown().await;
    }

    #[tokio::test]
    async fn only_executor_deferred_startup_registers_stored_schedules() {
        let (instance, mut user) = crate::test_support::fresh_eidetica().await;
        let agent_db = agent_db::ensure_agent_db(&mut user, "chaz")
            .await
            .unwrap()
            .db;
        let mut config: Config = serde_yaml::from_str(
            r#"
execution: executor
eidetica:
  connection: sqlite:///tmp/unused-fixture.db
  login: { username: test, password: test-password }
"#,
        )
        .unwrap();
        let built = build(
            &mut config,
            instance,
            user,
            BuildOptions {
                config_path: PathBuf::from("config.yaml"),
                run_routine_engine: false,
                agent_loop: Some(SessionDiscovery::Resident),
                extra_auto_approved_tools: Vec::new(),
                mcp_readiness: McpReadiness::Deferred,
                targeted_session: None,
            },
        )
        .await
        .unwrap();
        let (_, db) = built
            .registry
            .create_session(Some("fixture"))
            .await
            .unwrap();
        let schedule = agent_db::Schedule::new(
            "executor-schedule",
            routine::Trigger::Cron {
                expr: "0 0 0 1 1 *".into(),
            },
            "executor-only",
            agent_db::ScheduleTarget::Pinned {
                session_db_id: db.root_id().to_string(),
            },
        );
        agent_db.upsert_schedule(schedule.clone()).await.unwrap();
        let routine_id =
            routine::RoutineId::new(format!("agent:{}:{}", agent_db.id(), schedule.id));
        // Use one executor-capable server to exercise the role guard directly.
        // Await deferred startup, not the processing gate that opens before schedules.
        for execution in [ExecutionRole::Client, ExecutionRole::Executor] {
            config.execution = Some(execution);
            run_deferred_startup(
                built.server.clone(),
                built.registry.clone(),
                config.clone(),
                backends::BackendManager::new(&None, built.secret_store.clone()),
                true,
                None,
                McpReadiness::Deferred,
                built.server.mcp_registry().clone(),
            )
            .await;
            assert_eq!(
                agent_db.find_schedule(&schedule.id).await.unwrap().as_ref(),
                Some(&schedule)
            );
            match execution {
                ExecutionRole::Client => assert!(built.server.routine_engine().is_none()),
                ExecutionRole::Executor => {
                    let engine = built.server.routine_engine().unwrap();
                    assert!(engine.get(&routine_id).await.is_some());
                }
            }
        }
        built.shutdown().await;
    }

    /// `chaz --print --session NAME` targets one session and loads only its
    /// Agents. A second named session whose latest entry is some other
    /// Agent's reply is not queued work: adopting it ran a billed turn with
    /// the default Agent, wrote a stranger's reply into it, and re-armed the
    /// same misread for the next launch under the other Agent.
    #[tokio::test]
    async fn print_discovers_only_its_own_jobs() {
        use crate::session::{EntryType, Session, SessionEntry};
        let (instance, mut user) = crate::test_support::fresh_eidetica().await;
        for name in ["alice", "bob"] {
            agent_db::ensure_agent_db(&mut user, name).await.unwrap();
        }
        let login = || async {
            instance
                .login_account("test", "test-password")
                .await
                .unwrap()
        };
        let oneshot = |print| {
            BuildOptions::local_oneshot(
                PathBuf::from("config.yaml"),
                capabilities(ExecutionRole::Executor),
                print,
                Vec::new(),
                McpReadiness::AwaitReady,
            )
        };
        let mut config: Config = serde_yaml::from_str(
            r#"
execution: executor
default_agents: [bob]
eidetica:
  connection: sqlite:///tmp/unused-fixture.db
  login: { username: test, password: test-password }
"#,
        )
        .unwrap();

        // A previous process left `target` with bob and `done` with alice's
        // completed reply as its last entry.
        let seed = build(&mut config, instance.clone(), user, oneshot(false))
            .await
            .unwrap();
        let (target, _) = seed.registry.create_session(Some("cli")).await.unwrap();
        let bob = seed.server.agent_index().find_by_name("bob").unwrap();
        seed.registry
            .set_session_name(&target.0, "target".into())
            .await
            .unwrap();
        seed.registry
            .attach_agent_to_session(&target.0, &bob)
            .await
            .unwrap();
        let (done, done_db) = seed.registry.create_session(Some("cli")).await.unwrap();
        let alice = seed.server.agent_index().find_by_name("alice").unwrap();
        seed.registry
            .attach_agent_to_session(&done.0, &alice)
            .await
            .unwrap();
        let mut done_session = Session::new(done.clone(), done_db.clone()).await;
        done_session
            .add_entry(SessionEntry {
                sender: "alice".into(),
                content: "alice's completed reply".into(),
                timestamp: chrono::Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        // Even a pending job of the same parent from an earlier invocation
        // belongs to resident recovery, not the next print.
        let pending = seed
            .server
            .submit_agent_job(&target.0, "bob", "old")
            .await
            .unwrap();
        let (queued, queued_db) = seed.registry.create_session(Some("cli")).await.unwrap();
        seed.registry
            .attach_agent_to_session(&queued.0, &bob)
            .await
            .unwrap();
        Session::new(queued.clone(), queued_db.clone())
            .await
            .add_entry(SessionEntry {
                sender: "user".into(),
                content: "hello".into(),
                timestamp: chrono::Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        let (_, pending_db) = seed.registry.open_session(&pending).await.unwrap();
        let mut untouched = Vec::new();
        for db in [done_db, queued_db, pending_db] {
            untouched.push((db.clone(), db.snapshot().await.unwrap()));
        }
        seed.shutdown().await;

        for name in [Some("target"), None] {
            let mut opts = oneshot(true);
            opts.targeted_session = name.map(str::to_owned);
            let print = build(&mut config, instance.clone(), login().await, opts)
                .await
                .unwrap();
            assert!(print.server.agents().get("bob").is_some());
            assert_eq!(print.server.agents().get("alice").is_some(), name.is_none());
            let child = print
                .server
                .submit_agent_job(&target.0, "bob", "new")
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !print.server.recovery_ready()
                    || !print.server.is_watching_session(&child).await
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("print did not adopt its own job");
            for (db, before) in &untouched {
                let id = db.root_id().to_string();
                assert!(!print.server.is_watching_session(&id).await);
                assert!(print.server.runtime_owner_of(&id).is_none());
                assert_eq!(&db.snapshot().await.unwrap(), before, "changed {id}");
            }
            assert_eq!(
                print.server.job_status(&pending).await.unwrap().state,
                crate::session::jobs::JobState::Pending
            );
            print.shutdown().await;
        }

        // A resident executor recovers both kinds of queued work.
        let full = build(
            &mut config,
            instance.clone(),
            login().await,
            BuildOptions::local(
                PathBuf::from("config.yaml"),
                capabilities(ExecutionRole::Executor),
                Vec::new(),
                McpReadiness::Deferred,
            ),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !full.server.is_watching_session(&queued.0).await
                || !full.server.is_watching_session(&pending).await
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("untargeted executor must adopt the queued prompt");
        assert!(!full.server.is_watching_session(&done.0).await);
        full.shutdown().await;
    }
}

/// When MCP tools have to exist, relative to the first turn.
///
/// MCP servers always start off the critical path — [`build`] returns
/// without waiting on any of them. This decides only whether the *turn*
/// gate waits, and the answer differs by how long the process lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpReadiness {
    /// Don't wait. Tools appear in the tool list of whichever turn starts
    /// after their server finishes. Correct for anything long-lived — the
    /// peer is interactive from the first frame, and a user who does need
    /// an MCP tool in the first second is far rarer than one who wants to
    /// type immediately.
    Deferred,
    /// Hold the first turn until every server has settled. Correct for a
    /// one-shot run, which gets exactly one turn: deferring a load it
    /// immediately needs would silently produce an answer with no MCP
    /// tools, which is a wrong answer rather than a fast one. Costs no more
    /// than the previous blocking boot did, since startup is concurrent.
    AwaitReady,
}

/// A fully-wired [`Server`] plus the handles a bridge needs beside it.
pub struct BuiltServer {
    pub server: Arc<Server>,
    pub registry: Arc<session::SessionRegistry>,
    pub secret_store: security::SecretStore,
    tasks: Vec<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    server_slot: crate::instance::ServerSlot,
}

impl BuiltServer {
    /// Stop this runtime without consuming its cleanup ownership. Incomplete
    /// MCP cleanup is observable and retryable; replacement must not proceed.
    pub async fn try_shutdown(&self) -> Result<(), String> {
        self.try_shutdown_with_cause(CleanupCause::Explicit).await
    }

    pub(crate) async fn try_shutdown_with_cause(&self, cause: CleanupCause) -> Result<(), String> {
        self.server.mcp_registry().begin_close()?;
        self.server_slot.clear();
        let cause = cause.as_str();
        let start = Instant::now();
        info!(cause, "Registered-session cleanup begin");
        let sessions = self.server.registered_session_ids().await;
        for session in sessions {
            self.server.deregister_session(&session).await;
        }
        info!(
            cause,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "Registered-session cleanup end"
        );
        self.server.shutdown().await;
        for slot in &self.tasks {
            let mut slot = slot.lock().await;
            if let Some(task) = slot.as_mut() {
                task.abort();
                let _ = task.await;
                slot.take();
            }
        }
        self.server.mcp_registry().shutdown().await?;
        info!("Runtime cleanup complete");
        Ok(())
    }

    /// Terminal callers keep this generation in place until explicit cleanup
    /// succeeds. Child cleanup attempts each have a bounded budget, not an
    /// overall runtime deadline; no detached reaper takes ownership.
    pub async fn shutdown(&self) {
        while let Err(error) = self.try_shutdown().await {
            warn!(%error, "Runtime cleanup incomplete; retaining generation for retry");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
}

/// Assemble a fully-wired [`Server`] from `config` and an opened eidetica
/// `instance`/`user`. See the module docs for the invariants this preserves.
///
/// `config` is taken by `&mut` because backend API keys are moved into the
/// secret store and replaced with refs. Executors also resolve web-search and
/// embedding keys; clients leave those settings untouched.
pub async fn build(
    config: &mut Config,
    instance: eidetica::Instance,
    user: eidetica::AccountSession,
    opts: BuildOptions,
) -> anyhow::Result<BuiltServer> {
    let mut tasks = Vec::new();
    let execution = crate::instance::required_settings(config)?.1;
    crate::config::reject_legacy_agents(config)?;
    let executor_components = execution == crate::config::ExecutionRole::Executor;
    let run_agent_loop = opts.agent_loop.is_some();
    if !executor_components && (run_agent_loop || opts.run_routine_engine) {
        anyhow::bail!(
            "execution role and runtime options disagree: clients cannot run agents, tools, routines, or schedules"
        );
    }
    // Wall-clock instrumentation for the critical-path build. Individual
    // heavy steps log their own `elapsed_ms`; this bounds the whole
    // gateway-blocking prefix so regressions are visible in the log.
    let build_start = Instant::now();

    // Hosted Agent DBs are the only agent authority; the registry is filled
    // from them once the hosted index is built below.
    let agent_registry = std::sync::Arc::new(agent::AgentRegistry::default());

    let t = Instant::now();
    // The executor of a service login, or a direct owner, is the designated
    // writer that may initialize absent bookkeeping roots.
    let root_setup = session::roots::RootSetup::for_connection(&instance, executor_components);
    let registry =
        session::SessionRegistry::open(instance, user, agent_registry.clone(), root_setup).await?;
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Session registry initialized"
    );
    let chaz_peer = registry.chaz_peer().clone();

    // Build the peer-local Agent and Memory Bank indices in-memory by
    // walking eidetica's tracked-DBs list. Each entry's `meta.kind` marker
    // classifies it. `/agent new`, `/memory new`, `/agent delete`, etc.
    // mutate these caches at runtime.
    let t = Instant::now();
    let targeted_agents = if let Some(identifier) = opts
        .targeted_session
        .as_deref()
        .filter(|identifier| !identifier.is_empty())
    {
        let session_db_id = registry.find_by_name(identifier).await?.or_else(|| {
            eidetica::entry::ID::parse(identifier)
                .ok()
                .map(|id| id.to_string())
        });
        if let Some(session_db_id) = session_db_id {
            let (_, db) = registry.open_session(&session_db_id).await?;
            let meta = session::read_meta_from_db(&db).await;
            meta.agents
                .into_iter()
                .filter_map(|agent| {
                    eidetica::entry::ID::parse(&agent.db_id)
                        .ok()
                        .map(|id| (id, agent.display_name))
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Startup: selected-session agent references loaded"
    );
    let t = Instant::now();
    let peer_default_agents = registry.load_peer_default_agents().await;
    let configured_defaults = peer_default_agents
        .clone()
        .or_else(|| config.default_agents.clone())
        .unwrap_or_default();
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Startup: peer defaults loaded"
    );
    let t = Instant::now();
    let targeted_indices = opts.targeted_session.is_some()
        && (!targeted_agents.is_empty() || !configured_defaults.is_empty());
    let indexed_sessions = if targeted_indices {
        Default::default()
    } else {
        registry.indexed_session_ids().await?
    };
    let (agent_index_store, memory_bank_index_store, skill_bank_index_store) = {
        let user = registry.user_lock().await;
        if targeted_indices {
            let (agents, memory_banks, skill_banks, _) =
                hosted_index::build_targeted(&user, &targeted_agents, &configured_defaults).await?;
            (agents, memory_banks, skill_banks)
        } else {
            hosted_index::build_excluding_sessions(&user, &indexed_sessions).await?
        }
    };
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Startup: hosted indices loaded"
    );

    // Surface pre-existing co-owned agents whose `home_pubkey` is
    // still unset (legacy default). These keep working as before — any
    // keyholder may run — but on co-owned agents that's the multi-peer
    // race the home-peer system exists to fix. WARN with the recovery
    // command so operators see actionable migration guidance instead of
    // silent forks.
    if executor_components && opts.targeted_session.is_none() {
        warn_unset_home_pubkey_on_coowned(&registry, &agent_index_store).await;
    }

    // Frontends still need backend credentials for explicit model-catalog
    // requests. Keep their hydration here; web search and embedding below are
    // execution-only and must not delay a client or write its tool credentials.
    let t = Instant::now();
    let secret_store = security::SecretStore::new(chaz_peer.clone()).await;
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Startup: stored secrets loaded"
    );
    let t = Instant::now();
    if let Some(backends) = &mut config.backends {
        for backend in backends.iter_mut() {
            if let Some(raw_key) = backend.api_key.take() {
                let resolved = security::SecretStore::resolve_env(&raw_key).unwrap_or_else(|e| {
                    tracing::warn!(
                        "Failed to resolve API key for backend '{}': {e}",
                        backend.get_name()
                    );
                    raw_key
                });
                let ref_id = backend.secret_key();
                secret_store.insert(ref_id.clone(), resolved).await;
                backend.api_key_ref = Some(ref_id);
            }
        }
    }
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Startup: backend credentials resolved"
    );

    // Resolve the web_search API key (if any) into the secret store, same
    // `${VAR}` handling as LLM backend keys.
    let t = Instant::now();
    let web_search_backends = if executor_components {
        build_web_search_backends(config, &secret_store).await
    } else {
        Vec::new()
    };
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        executor_components, "Startup: web search configured"
    );
    let t = Instant::now();

    // Same env-resolution dance for the embedding API key, then build the
    // shared `Arc<dyn Embedder>` (None when no embedding section configured).
    if executor_components
        && let Some(emb) = &mut config.embedding
        && let Some(raw_key) = emb.api_key.take()
    {
        let resolved = security::SecretStore::resolve_env(&raw_key).unwrap_or_else(|e| {
            tracing::warn!("Failed to resolve API key for embedding: {e}");
            raw_key
        });
        let ref_id = emb.secret_key();
        secret_store.insert(ref_id.clone(), resolved).await;
        emb.api_key_ref = Some(ref_id);
    }
    let embedder = if executor_components {
        match embedding::build_embedder(config.embedding.as_ref(), &secret_store) {
            Ok(e) => e,
            Err(err) => {
                tracing::warn!("Embedding config invalid; falling back to lexical-only: {err}");
                None
            }
        }
    } else {
        None
    };
    if let Some(e) = embedder.as_ref() {
        info!(model_id = %e.model_id(), "Embedder configured");
    }
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        executor_components, "Startup: embedding configured"
    );
    let t = Instant::now();

    // Build security context from config
    let sec = config.security.clone().unwrap_or_default();
    let leak_policy = match sec.leak_policy.as_deref() {
        Some("block") => security::LeakPolicy::Block,
        _ => security::LeakPolicy::Redact,
    };
    let leak_detector = security::LeakDetector::new(leak_policy);
    let mut auto_approved: std::collections::HashSet<String> = sec
        .auto_approved_tools
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();

    // Caller-supplied extras (the CLI's non-interactive allowlist under
    // `--print`, where shell/write_file have no interactive approval).
    auto_approved.extend(opts.extra_auto_approved_tools);

    let security_ctx = security::SecurityContext {
        leak_detector,
        auto_approved_tools: auto_approved,
        approval_callback: None, // set per-session by server
    };

    // Build tool policy registry from config, merging legacy SecurityConfig
    // fields (shell_allowlist/denylist, allowed_endpoints) into per-tool grants.
    let policy_overrides =
        grants::merge_legacy_security(sec.tool_policies.clone().unwrap_or_default(), &sec);
    let policies = std::sync::Arc::new(tool::ToolPolicyRegistry::new(policy_overrides));
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Startup: security policies configured"
    );
    let t = Instant::now();

    let registry = std::sync::Arc::new(registry);

    // Build the extension hub and reserve built-in slash command names so
    // extensions can't shadow them.
    let mut extension_hub = extension::ExtensionHub::new();
    extension_hub.reserve_builtin_commands(commands::BUILTIN_COMMAND_NAMES.iter().copied());

    // SpawnAgent / SpawnWorker route through the server — a single OnceLock
    // is shared; it's set once after Server::new below. The core extension
    // takes ownership of the cell and constructs the spawn tools.
    let server_slot = crate::instance::ServerSlot::default();

    // Shared MCP server directory — populated by McpExtension::instantiate
    // below, exposed to readers (TUI Peer→MCP settings) via Server.
    let mcp_registry = Arc::new(mcp::McpRegistry::new());

    // Default backend used for schedule-fired Fresh sessions and as a
    // fallback when a Pinned session has no registered SessionRuntime.
    let default_backend = backends::BackendManager::new(&config.backends, secret_store.clone());

    // Create the ToolRegistry early — before extension install — so
    // MCP extensions can register tools asynchronously off the critical
    // path via their `PeerHandles::tool_registry` handle.
    let tool_registry = Arc::new(tool::ToolRegistry::new());
    if executor_components {
        tool_registry.register(crate::tools::MatrixSend {
            registry: registry.clone(),
        });
        tool_registry.register(crate::tools::MatrixRoomInfo {
            registry: registry.clone(),
        });
        tool_registry.register(crate::tools::MatrixRename {
            registry: registry.clone(),
        });
    }

    // Set up extension hub infrastructure before install_all.
    // Tools and commands flow through per-extension caps;
    // install_all drains them into owner-attributed registries.
    extension_hub.set_session_registry(registry.clone());
    extension_hub.set_hosted_index(agent_index_store.clone());
    extension_hub.set_agent_state_allowlist(config.agent_state_allowlist.clone());
    extension_hub
        .set_context_projection_grants(&config.context_projection)
        .map_err(anyhow::Error::msg)?;
    extension_hub
        .set_context_strategy_grant(&config.context_strategy)
        .map_err(anyhow::Error::msg)?;
    extension_hub
        .set_durable_context_grants(&config.durable_context)
        .map_err(anyhow::Error::msg)?;
    extension_hub.set_peer_handles(Arc::new(extension::PeerHandles {
        registry: registry.clone(),
        agent_index: agent_index_store.clone(),
        memory_bank_index: memory_bank_index_store.clone(),
        skill_bank_index: skill_bank_index_store.clone(),
        embedder: embedder.clone(),
        secrets: Some(Arc::new(secret_store.clone())),
        server_slot: server_slot.clone(),
        mcp_registry: mcp_registry.clone(),
        agent_state_allowlist: config.agent_state_allowlist.clone(),
        tool_registry: tool_registry.clone(),
    }));

    // Collect MCP server configs from inline config + directory scanning.
    let mut mcp_configs: Vec<config::McpServerConfig> = if run_agent_loop {
        config.mcp_servers.clone().unwrap_or_default()
    } else {
        Vec::new()
    };
    if run_agent_loop && let Some(dir) = &config.mcp_server_dir {
        let dir_path = std::path::Path::new(dir);
        let dir_configs = mcp::load_server_configs_from_dir(dir_path);
        if !dir_configs.is_empty() {
            info!(
                count = dir_configs.len(),
                dir = %dir,
                "Loaded MCP server configs from directory"
            );
        }
        mcp_configs.extend(dir_configs);
    }

    // Build the extension list: builtins + one McpExtension per MCP server.
    // MCP servers are data-driven at startup, not compile-time builtins,
    // but they participate in the same extension lifecycle — tool
    // attribution, per-session filtering, hook surface.
    let mut extensions = extensions::all_builtins(extensions::BuiltinDeps {
        agent_index: agent_index_store.clone(),
        memory_bank_index: memory_bank_index_store.clone(),
        skill_bank_index: skill_bank_index_store.clone(),
        session_registry: registry.clone(),
        embedder: embedder.clone(),
        web_search_backends,
        server_slot: server_slot.clone(),
        backend_manager: default_backend.clone(),
        security: security_ctx.clone(),
        tool_policies: policies.clone(),
    });
    if run_agent_loop && !mcp_configs.is_empty() {
        for config in &mcp_configs {
            extensions.push(Arc::new(extensions::mcp::McpExtension::new(config.clone())));
        }
    }

    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Startup: extension dependencies constructed"
    );
    let t = Instant::now();
    if executor_components {
        extension_hub.install_all(extensions).await?;
    } else {
        extension_hub.install_commands(extensions).await?;
    }
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        executor_components,
        mcp_servers = mcp_configs.len(),
        "Extensions installed"
    );
    let extension_names = extension_hub.extension_names();
    if !extension_names.is_empty() {
        info!(?extension_names, "Extensions registered");
    }

    // Drain extension-contributed tools (builtins) into the shared
    // ToolRegistry. MCP tools register asynchronously via background
    // tasks spawned by McpExtension::instantiate.
    let t = Instant::now();
    for (owner, _name, tool) in extension_hub.tools_for_registry() {
        tool_registry.register_arc_owned(tool, Some(owner));
    }

    let extension_hub = std::sync::Arc::new(extension_hub);

    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Tool registry initialized"
    );
    let t = Instant::now();

    // Build tool profiles from config
    let tool_profiles: std::collections::HashMap<String, tool::ToolProfile> = config
        .tool_profiles
        .as_ref()
        .map(|profiles| {
            profiles
                .iter()
                .map(|(name, cfg)| {
                    let profile = tool::ToolProfile {
                        default_mode: cfg.default.clone().unwrap_or_default(),
                        tool_modes: cfg.tools.clone().unwrap_or_default(),
                    };
                    (name.clone(), profile)
                })
                .collect()
        })
        .unwrap_or_default();

    // Create the callback-driven server
    let context_config = config.context.clone().unwrap_or_default();
    let folder_root = config
        .agent_config_dir
        .as_deref()
        .map(|p| crate::agent::expand_home(std::path::Path::new(p)));
    let tool_host = std::sync::Arc::new(tool_host::NativeToolHost::new())
        as std::sync::Arc<dyn tool_host::ToolHost>;

    let executor = if run_agent_loop {
        Some(crate::instance::executor_for_role(execution)?)
    } else {
        None
    };
    let server = Server::new(
        registry.clone(),
        agent_registry,
        agent_index_store,
        memory_bank_index_store,
        skill_bank_index_store.clone(),
        tool_registry,
        policies,
        security_ctx,
        tool_profiles,
        context_config,
        tool_host,
        extension_hub,
        default_backend.clone(),
        mcp_registry.clone(),
        executor,
    );
    if let Some(binding) = &config.matrix_history {
        anyhow::ensure!(
            run_agent_loop
                && binding.matrix_session().is_some()
                && !crate::instance::is_service_connection(
                    &crate::instance::required_settings(config)?.0.connection
                ),
            "matrix_history requires a direct executor and an explicit Matrix binding"
        );
        server
            .matrix_history
            .set(binding.clone())
            .expect("fresh server");
    }
    if !targeted_indices {
        server.mark_hosted_indices_complete();
    }
    // Build the runtime registry from accepted Agent DB configuration before
    // any command, frontend or turn reads it.
    let agents_start = Instant::now();
    Box::pin(server.load_hosted_agents(server.agent_index().list(), &configured_defaults)).await;
    info!(
        agents = server.agents().names().len(),
        elapsed_ms = agents_start.elapsed().as_millis() as u64,
        "Startup: hosted agents registered"
    );
    if server.agents().is_empty() && !targeted_indices {
        info!("No hosted agents yet; create one with `/agent new NAME` or `/agent import TICKET`");
    }
    // Close the processing gate before the first await below can schedule the
    // resident session-adoption watcher. On restart that watcher scans durable
    // queued turns immediately; none may run until agent config is reconciled.
    if executor_components {
        server.mark_startup_pending();
    }
    server_slot.set(server.clone());

    // Apply operator multi-agent tuning before the bridge starts
    // delivering messages (set_agent_burst_budget is read by
    // process_session, which only fires on the first inbound notify).
    if let Some(mc) = &config.multi_agent {
        server.set_agent_burst_budget(mc.burst_budget);
        info!(burst_budget = mc.burst_budget, "Applied multi_agent config");
    }

    // Retain the global config path separately from managed Agent folders.
    server.set_config_path(opts.config_path.clone());
    if let Some(root) = folder_root {
        server.set_agent_config_root(root);
    }

    // Apply the approval ceiling before any exposed session registers, so
    // every proxy this daemon spawns denies on the same schedule.
    server.set_approval_timeout(crate::bridge::approval_timeout_or_default(
        config.approvals.as_ref(),
    ));

    // Apply default_agents list: which agents auto-attach to new
    // sessions. First entry is the routing host. Set before any
    // session-creation path runs.
    //
    // Precedence: peer-DB override (Settings → Defaults) beats yaml so
    // runtime edits survive restart. Falling back to yaml when the DB
    // hasn't been written keeps fresh installs honouring config.
    if let Some(default_agents) = peer_default_agents {
        info!(
            agents = ?default_agents,
            "Applied default_agents (peer DB override) — these will auto-attach to new sessions"
        );
        server.set_default_agents(default_agents);
    } else if let Some(default_agents) = config.default_agents.clone() {
        info!(
            agents = ?default_agents,
            "Applied default_agents (yaml) — these will auto-attach to new sessions"
        );
        server.set_default_agents(default_agents);
    }

    // Named agent groups: alternative rosters a session can be created
    // with (`/new <group>`). yaml-only — there is no runtime editor for
    // them, so unlike `default_agents` there is no peer-DB override to
    // consult.
    if let Some(groups) = config.agent_groups.clone() {
        let mut names: Vec<&String> = groups.keys().collect();
        names.sort();
        info!(
            groups = ?names,
            "Applied agent_groups — selectable with /new <group>"
        );
        server.set_agent_groups(groups);
    }
    // Default and group names are runner preferences resolved against hosted
    // Agent DBs. A name with no hosted agent never attaches, and auto-attach
    // only debug-logs the skip, so say it once here where it is actionable.
    if !targeted_indices {
        warn_unhosted_agent_references(&server);
    }

    // Fast-start: the server is now fully constructed and the spawn-tool
    // cell is wired, so the gateway can draw and accept input immediately.
    // Warm model windows and register stored routines off the render path.
    // The processing gate gives one-shot runs time to load MCP tools.
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Startup: server and frontend settings configured"
    );
    info!(
        critical_path_ms = build_start.elapsed().as_millis() as u64,
        "Critical-path build complete; deferring at-startup work to background"
    );
    {
        let server = server.clone();
        let registry = registry.clone();
        let default_backend = default_backend.clone();
        let deferred_config = config.clone();
        let run_routine_engine = opts.run_routine_engine;
        let mcp_readiness = opts.mcp_readiness;
        let mcp_registry = mcp_registry.clone();
        tasks.push(tokio::spawn(async move {
            run_deferred_startup(
                server,
                registry,
                deferred_config,
                default_backend,
                run_routine_engine,
                opts.agent_loop,
                mcp_readiness,
                mcp_registry,
            )
            .await;
        }));
    }

    // Sync every tracked database under the key it was actually granted, which
    // eidetica's background engine does not do (it always signs with the device
    // key). Without this, any database this peer reached by bootstrapping with a
    // named user key — every bridge's agent DB — is refused on every pull.
    // Delete this call with the module when eidetica signs with the tracked key.
    if let Some(task) = keyed_sync::spawn(registry.clone()) {
        tasks.push(task);
    }

    Ok(BuiltServer {
        server,
        registry,
        secret_store,
        tasks: tasks
            .into_iter()
            .map(|task| tokio::sync::Mutex::new(Some(task)))
            .collect(),
        server_slot,
    })
}

/// The deferred at-startup work, run in a background task off the
/// critical path so the gateway draws/serves immediately (see the
/// fast-start block at the end of [`build`]). Clients stop after step 1;
/// the remaining steps belong to executors. Order matters:
///
/// 1. `warm_model_windows` — best-effort; the per-turn budget falls back
///    to the static default until this lands, so a miss is tolerated.
/// 2. `mark_startup_ready` — after MCP readiness when a one-shot needs it,
///    so held turns release before the (slower) schedule + routine work
///    below. Hosted agents were already registered from their Agent DBs.
/// 3. Routine engine registration — loads existing schedules from Agent DBs
///    without blocking the frontend.
///
/// Errors are logged, not propagated: the gateway is already live, so a
/// failure here degrades a feature rather than aborting the process.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_deferred_startup(
    server: Arc<Server>,
    registry: Arc<session::SessionRegistry>,
    config: Config,
    default_backend: backends::BackendManager,
    run_routine_engine: bool,
    discovery: Option<SessionDiscovery>,
    mcp_readiness: McpReadiness,
    mcp_registry: Arc<mcp::McpRegistry>,
) {
    let deferred_start = Instant::now();

    // 1. Seed the context-window overlay from the persisted in-use model
    //    store. No-op on a fresh machine until a model is used or picked.
    let t = Instant::now();
    server.warm_model_windows().await;
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "Deferred: warmed model windows"
    );

    // Model-window metadata is also presentation data. Clients warm it in the
    // background, but never install routines or open an
    // executor readiness gate. Their command/observation surface is ready now.
    if config.execution == Some(crate::config::ExecutionRole::Client) {
        server.queue_agent_folders().await;
        return;
    }

    // 2b. A one-shot run gets a single turn, so it must not start that turn
    //     against a half-loaded tool list. Reuse the turn gate rather than
    //     adding a second one: `process_session` already parks here, so the
    //     one-shot bridge needs no readiness logic of its own. Each server's
    //     startup timeout bounds this wait.
    if mcp_readiness == McpReadiness::AwaitReady {
        let t = Instant::now();
        let pending = mcp_registry.pending_count();
        if pending > 0 {
            info!(pending, "Deferred: holding startup gate for MCP servers");
            mcp_registry.wait_ready().await;
            info!(
                elapsed_ms = t.elapsed().as_millis() as u64,
                "Deferred: MCP servers settled"
            );
        }
    }

    server.mark_startup_ready();
    info!(
        ready_after_ms = deferred_start.elapsed().as_millis() as u64,
        "Startup gate released — message processing enabled"
    );

    // The per-agent watchers handle exports independently of startup and
    // each other. They do not import pending edits.
    server.queue_agent_folders().await;

    // 3. Load global and Agent-owned routines. The resident watcher loads
    //     legacy session routines from the same frontier it checks for work.
    if run_routine_engine {
        let chaz_peer = registry.chaz_peer().clone();
        let engine =
            match routine::RoutineEngine::new(chaz_peer, Some(server.extensions().clone())).await {
                Ok(e) => e,
                Err(e) => {
                    error!("Failed to start routine engine: {e}");
                    return;
                }
            };
        // Hand the engine to the server so each `HookContext` / `ToolContext`
        // built for a session can resync the live schedule after a committed
        // mutation (the `/schedule` command, `schedule_*` tools, `schedule_once`,
        // and `agent_delete`'s sweep).
        server.set_routine_engine(engine.clone());
        // Register every hosted agent's own schedules (Agent-Owned
        // Schedules). The agent is the unit of ownership; chaz is the
        // runtime that loads it and fires the callback. Schedules persist
        // in the agent's DB, so this picks up whatever synced/created
        // since last boot.
        for entry in server.agent_index().list() {
            let opened = {
                let user = registry.user_lock().await;
                user.open_database(&entry.db_id).await
            };
            let db = match opened {
                Ok(db) => db,
                Err(e) => {
                    error!(agent = %entry.display_name, "open agent DB for schedules failed: {e}");
                    continue;
                }
            };
            let adb = agent_db::AgentDb::from_database(db);
            if let Err(e) = engine.register_agent(&entry.db_id.to_string(), &adb).await {
                error!(agent = %entry.display_name, "engine.register_agent failed: {e}");
            }
        }

        let engine_clone = engine.clone();
        server.track_task(tokio::spawn(async move {
            engine_clone.run().await;
        }));
    }

    // Print registers its conversation directly. Only residents also follow
    // bridge exposure and recover work published by other invocations.
    if let Some(scope) = discovery {
        server.start_resident_session_watcher(scope);
    }
    if discovery == Some(SessionDiscovery::Resident) {
        watch_agent_session_registries(server.clone(), registry.clone(), default_backend.clone())
            .await;
    }

    info!(
        total_ms = deferred_start.elapsed().as_millis() as u64,
        "Deferred at-startup work complete"
    );
}

/// Production [`Acquire`](super::exposed_sessions::Acquire): reads Agent DB
/// registries, pulls session trees from the agent DB's peers and registers
/// sessions on this daemon.
pub(crate) struct RegistryAcquirer {
    pub(crate) server: Arc<Server>,
    pub(crate) registry: Arc<session::SessionRegistry>,
    pub(crate) default_backend: backends::BackendManager,
}

impl super::exposed_sessions::Acquire for RegistryAcquirer {
    async fn exposed(
        &self,
        exposer: &super::exposed_sessions::Exposer,
        snapshot: &eidetica::Snapshot,
    ) -> anyhow::Result<std::collections::BTreeSet<String>> {
        // A synchronized login pointer is not local consent to dial (or
        // discard) a route. Use only Eidetica's registered tree peers.
        let rows = exposer.adb.list_session_refs_at(snapshot).await?;
        let mut exposed: std::collections::BTreeSet<_> = rows
            .iter()
            .filter(|row| !row.exposed_on.is_empty())
            .map(|row| row.session_db_id.clone())
            .collect();
        for row in rows.iter().filter(|row| row.exposed_on.is_empty()) {
            exposed.remove(&row.session_db_id);
        }
        Ok(exposed)
    }

    async fn register_local(
        &self,
        exposer: &super::exposed_sessions::Exposer,
        session_db_id: &str,
    ) -> super::exposed_sessions::LocalOutcome {
        register_exposed_session_from_local(
            &self.server,
            &self.registry,
            &self.default_backend,
            exposer,
            session_db_id,
        )
        .await
    }

    async fn pull(
        &self,
        exposer: &super::exposed_sessions::Exposer,
        session_db_id: &str,
    ) -> super::exposed_sessions::PullOutcome {
        pull_session_tree_from_agent_peers(
            &self.registry,
            &exposer.entry,
            &exposer.adb,
            session_db_id,
        )
        .await
    }
}

/// Run the agent on sessions that a dumb bridge created and exposed.
///
/// Starts one registry watcher per hosted Agent DB and a single acquisition
/// coordinator; see [`super::exposed_sessions`]. Agents created after startup
/// aren't watched; restart the daemon after creating or importing an agent to
/// watch its bridge-exposed sessions.
async fn watch_agent_session_registries(
    server: Arc<Server>,
    registry: Arc<session::SessionRegistry>,
    default_backend: backends::BackendManager,
) {
    let mut exposers = Vec::new();
    for entry in server.agent_index().list() {
        match registry
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await
        {
            Ok(Some(adb)) => exposers.push(super::exposed_sessions::Exposer { entry, adb }),
            _ => warn!(agent = %entry.display_name, "Could not open agent DB for registry watch"),
        }
    }
    let shutdown = server.shutdown_notify.clone();
    let acquirer = Arc::new(RegistryAcquirer {
        server: server.clone(),
        registry,
        default_backend,
    });
    server.track_task(super::exposed_sessions::spawn(
        acquirer,
        exposers,
        super::exposed_sessions::RetryPolicy::default(),
        shutdown,
    ));
}

/// One synchronous discovery-and-acquisition pass over every hosted agent,
/// for tests that need a deterministic point at which adoption has happened.
#[cfg(test)]
pub(crate) async fn register_exposed_sessions(
    server: &Arc<Server>,
    registry: &Arc<session::SessionRegistry>,
    default_backend: &backends::BackendManager,
) {
    use super::exposed_sessions::{Acquire as _, LocalOutcome, PullOutcome};
    let acquirer = RegistryAcquirer {
        server: server.clone(),
        registry: registry.clone(),
        default_backend: default_backend.clone(),
    };
    for entry in server.agent_index().list() {
        let Ok(Some(adb)) = registry
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await
        else {
            continue;
        };
        let exposer = super::exposed_sessions::Exposer { entry, adb };
        let snapshot = exposer.adb.database().snapshot().await.unwrap();
        for id in acquirer.exposed(&exposer, &snapshot).await.unwrap() {
            if acquirer.register_local(&exposer, &id).await == LocalOutcome::Missing
                && acquirer.pull(&exposer, &id).await == PullOutcome::Pulled
            {
                acquirer.register_local(&exposer, &id).await;
            }
        }
    }
}

/// Register one bridge-exposed session on this daemon from local data.
///
/// Never dials a peer: a session whose tree or signer is not here yet reports
/// [`LocalOutcome::Missing`](super::exposed_sessions::LocalOutcome::Missing)
/// and the coordinator decides whether and when to pull.
async fn register_exposed_session_from_local(
    server: &Arc<Server>,
    registry: &Arc<session::SessionRegistry>,
    default_backend: &backends::BackendManager,
    exposer: &super::exposed_sessions::Exposer,
    session_db_id: &str,
) -> super::exposed_sessions::LocalOutcome {
    use super::exposed_sessions::LocalOutcome;
    let entry = &exposer.entry;
    let adb = &exposer.adb;
    if !server.is_executor_authorized() || server.runtime_mode() == config::RuntimeMode::Never {
        return LocalOutcome::Denied;
    }
    // A transport watch alone does not make a session answer.
    if server.runtime_owner_of(session_db_id).is_some()
        && server.is_watching_session(session_db_id).await
    {
        return LocalOutcome::Registered;
    }
    if let Err(outcome) = check_exposure(adb, session_db_id).await {
        return outcome;
    }
    // The registry entry is only a *pointer* to the session; its own tree is
    // separate and, for a bridge-created session, may not be here yet.
    let (conv_id, sdb, signing_key) = match registry.open_session_with_signer(session_db_id).await {
        Ok(opened) => opened,
        Err(e) => {
            tracing::debug!(session_db_id, "Exposed session not openable locally: {e}");
            return if acquisition_denied(&e) {
                LocalOutcome::Denied
            } else {
                LocalOutcome::Missing
            };
        }
    };
    if session::jobs::is_job_session(&sdb).await {
        warn!(
            session_db_id,
            "Exposed session is a job session; it needs executor admission, not bridge adoption"
        );
        return LocalOutcome::Denied;
    }
    let agent_db_id = entry.db_id.to_string();
    let bridge_pubkeys = published_bridge_pubkeys(adb).await;
    let registration = server.registration_lock(session_db_id).await;
    let _registration = registration.lock().await;
    if server.runtime_owner_of(session_db_id).is_some()
        && server.is_watching_session(session_db_id).await
    {
        return LocalOutcome::Registered;
    }
    // Use the latest exposure after waiting for local data and the per-session
    // registration lock. There is no transaction spanning both databases.
    if let Err(outcome) = check_exposure(adb, session_db_id).await {
        return outcome;
    }
    if let Err(outcome) = check_session_attachment(&sdb, &agent_db_id).await {
        return outcome;
    }
    // Before anything else: a session the bridge created names the bridge as
    // its home peer, and a bridge runs no agent loop. Take it over now, while
    // adopting it, rather than registering a session that can only ever stay
    // silent.
    migrate_bridge_home_to_this_peer(&sdb, entry, &bridge_pubkeys).await;
    // Push the agent's replies straight back to the exposing bridge on every
    // commit, not just the 300s tick. The session arrived via sync and may not
    // be in the daemon's tracked list, so provide the hosting agent's key
    // explicitly.
    if let Err(e) = registry
        .enable_on_commit_sync_with_key(sdb.root_id(), &entry.pubkey)
        .await
    {
        warn!(
            session_db_id,
            "enable on-commit sync for exposed session failed: {e}"
        );
        // Registering before its signer is discoverable can cache an empty
        // extension set and leave replies without on-commit sync.
        return if acquisition_denied(&e) {
            LocalOutcome::Denied
        } else {
            LocalOutcome::Retry
        };
    }
    if let Err(error) = server.prepare_session_registration(&sdb).await {
        warn!(session_db_id, %error, "Could not prepare exposed session registration");
        return if acquisition_denied(&error) {
            LocalOutcome::Denied
        } else {
            LocalOutcome::Retry
        };
    }
    // Proxy tool approvals over the session DB: the runtime blocks on this
    // channel, the proxy writes a request entry, and the exposing bridge
    // renders it + writes the decision.
    let (approval_tx, approval_tasks) = super::approval_proxy::spawn_session_db_approval_proxy(
        sdb.clone(),
        entry.display_name.clone(),
        server.approval_timeout(),
        signing_key,
    )
    .await;
    let approval_aborts: Vec<_> = approval_tasks
        .iter()
        .map(|task| task.abort_handle())
        .collect();
    for task in approval_tasks {
        server.track_task(task);
    }
    let admission = async {
        check_session_attachment(&sdb, &agent_db_id).await?;
        check_exposure(adb, session_db_id).await
    };
    let registered = match admission.await {
        Ok(()) => match server
            .claim_and_watch_session(&sdb, default_backend.clone(), None, Some(approval_tx))
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => {
                warn!(session_db_id, "register exposed session failed: {e}");
                Err(if acquisition_denied(&e) {
                    LocalOutcome::Denied
                } else {
                    LocalOutcome::Retry
                })
            }
        },
        Err(outcome) => Err(outcome),
    };
    if let Err(outcome) = registered {
        for task in approval_aborts {
            task.abort();
        }
        return outcome;
    }
    drop(_registration);
    info!(
        session_db_id,
        agent = %entry.display_name,
        "Daemon registered bridge-exposed session"
    );
    // Also register in the daemon's local session catalog so the TUI
    // `/sessions` list picks it up. Both the source tag (for `BridgeKind`) and
    // the creation time have to come from the session itself: this peer did
    // not create it, and its own clock only knows when it adopted it.
    //
    // The transport-bindings store is the direct answer but is not always
    // populated by the time a pulled session first registers, and an empty
    // read there is what leaves a Matrix conversation labelled `[other]`. The
    // session's entries carry the same routing provenance and arrive with the
    // tree, so they back-stop the bindings and supply the real start time in
    // the same pass.
    let adopted = session::Session::new(conv_id.clone(), sdb.clone()).await;
    let (started_at, routed_source) = session::session_origin(adopted.entries());
    let source = session::transport_bindings(&sdb)
        .await
        .ok()
        .and_then(|b| b.first().map(|(t, _l, c)| format!("{t}:{c}")))
        .or(routed_source);
    if let Err(e) = registry
        .upsert_session_catalog(session_db_id, source.as_deref(), started_at)
        .await
    {
        warn!(session_db_id, "Failed to upsert session catalog: {e}");
    }
    // A bridge-exposed session that names some other peer as home will never
    // run: the only other peer holding it is the exposing bridge, which has no
    // agent loop. The session still syncs and registers, so it looks healthy
    // while being permanently mute — worth a WARN naming the repair rather
    // than a DEBUG on each skipped turn.
    if !server
        .peer_is_home_for(session_db_id, &entry.display_name)
        .await
    {
        warn!(
            session_db_id,
            agent = %entry.display_name,
            "Bridge-exposed session's home peer is not this daemon; no peer \
             will run its turns. Repair with `/agent rehost` on that session."
        );
    }
    LocalOutcome::Registered
}

async fn check_session_attachment(
    db: &eidetica::Database,
    agent_db_id: &str,
) -> Result<(), super::exposed_sessions::LocalOutcome> {
    use super::exposed_sessions::LocalOutcome;
    // A pointer in one registry does not authorize adoption on its own.
    let agents = session::read_meta_from_db(db).await.agents;
    if agents.iter().any(|agent| agent.db_id == agent_db_id) {
        return Ok(());
    }
    if agents.is_empty() {
        // Metadata may still be missing. Do not switch exposers on this read.
        return Err(LocalOutcome::Retry);
    }
    tracing::debug!(session_db_id = %db.root_id(), %agent_db_id, "Exposing agent is not attached to this session");
    Err(LocalOutcome::NotAttached)
}

fn acquisition_denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<eidetica::Error>()
        .is_some_and(eidetica::Error::is_permission_denied)
}

async fn check_exposure(
    adb: &agent_db::AgentDb,
    session_db_id: &str,
) -> Result<(), super::exposed_sessions::LocalOutcome> {
    use super::exposed_sessions::LocalOutcome;
    match adb.is_session_exposed(session_db_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(LocalOutcome::Revoked),
        Err(e) if acquisition_denied(&e) => {
            warn!(
                session_db_id,
                "Session acquisition denied while reading exposure: {e}"
            );
            Err(LocalOutcome::Denied)
        }
        Err(e) => {
            tracing::debug!(session_db_id, "re-reading exposure failed: {e}");
            Err(LocalOutcome::Retry)
        }
    }
}

/// The keys of every bridge that has registered a login in this agent DB, in
/// the key space session home pubkeys are written in.
///
/// A bridge publishes its own identity alongside its logins, which makes "that
/// peer is a bridge" something this daemon can read rather than guess. Logins
/// predating that field carry no key and simply do not contribute — a smaller
/// set costs a missed migration, which is the status quo, whereas guessing
/// costs seizing a session from a legitimate remote host.
pub(super) fn bridge_pubkeys_from_logins(
    logins: Vec<crate::agent_db::LoginRef>,
) -> std::collections::HashSet<String> {
    logins.into_iter().filter_map(|l| l.agent_pubkey).collect()
}

pub(super) async fn published_bridge_pubkeys(
    adb: &crate::agent_db::AgentDb,
) -> std::collections::HashSet<String> {
    bridge_pubkeys_from_logins(adb.list_logins().await.unwrap_or_default())
}

/// Re-host a bridge-created session onto this daemon, if that is what it is.
///
/// Runs on the adoption path only. Re-attach preserves an existing home pubkey
/// on purpose — that is what makes `/agent rehost` stick — so the repair has to
/// live here, where the session is being taken on and the bridge identity is
/// known, rather than in the attach path.
///
/// Redeploying a bridge with a fresh identity recreates the same situation, so
/// this is a standing correction rather than a one-shot data migration.
async fn migrate_bridge_home_to_this_peer(
    sdb: &eidetica::Database,
    entry: &crate::hosted_index::DbEntry,
    bridge_pubkeys: &std::collections::HashSet<String>,
) {
    if bridge_pubkeys.is_empty() {
        return;
    }
    let meta = session::read_meta_from_db(sdb).await;
    let agent_db_id = entry.db_id.to_string();
    let Some(stale) =
        super::bridge_home_to_migrate(&meta.agents, &agent_db_id, &entry.pubkey, bridge_pubkeys)
    else {
        return;
    };
    let mine = entry.pubkey.to_string();
    match session::update_meta_on_db(sdb, |m| {
        if let Some(a) = m.agents.iter_mut().find(|a| a.db_id == agent_db_id)
            && a.home_pubkey.as_deref() == Some(stale.as_str())
        {
            a.home_pubkey = Some(mine.clone());
        }
    })
    .await
    {
        Ok(()) => info!(
            session_db_id = %sdb.root_id(),
            agent = %entry.display_name,
            was = %stale,
            "Session was hosted on a bridge, which runs no agents; re-hosted onto this daemon"
        ),
        Err(e) => warn!(
            session_db_id = %sdb.root_id(),
            agent = %entry.display_name,
            "Failed to re-host a bridge-hosted session onto this daemon: {e}"
        ),
    }
}

/// Pull a bridge-exposed session's own tree onto this daemon.
///
/// The agent-DB registry only carries a *pointer* (the session root id); the
/// session's data lives in a separate eidetica tree that a dumb bridge created
/// and never established a sync-peer relationship for with the daemon. So the
/// daemon can see the session exists (the agent DB syncs) but never receives its
/// contents. Pull that tree from the peers we already sync the *agent* DB with —
/// the exposing bridge is one of them — over the connection that already exists.
/// The session DB is auth-gated, so a plain sync is rejected outright
/// (`database requires authentication`). The pull presents the hosting agent's
/// credentials instead: the session delegates to the agent DB, where that key
/// holds authority, and eidetica's bootstrap path resolves the delegation. Any
/// failure just leaves the session unopenable for the coordinator to retry.
async fn pull_session_tree_from_agent_peers(
    registry: &Arc<session::SessionRegistry>,
    agent: &crate::hosted_index::DbEntry,
    adb: &crate::agent_db::AgentDb,
    session_db_id: &str,
) -> super::exposed_sessions::PullOutcome {
    use super::exposed_sessions::PullOutcome;
    let session_id = match eidetica::entry::ID::parse(session_db_id) {
        Ok(id) => id,
        Err(e) => {
            tracing::debug!(session_db_id, "invalid session id, cannot pull: {e}");
            return PullOutcome::Denied;
        }
    };
    let Some(sync) = registry.instance().sync() else {
        return PullOutcome::Unavailable;
    };
    // The session DB is auth-gated, so a plain sync is rejected. Present the
    // hosting agent's credentials: its pubkey was granted `Write(10)` on the
    // session at attach time under the name `agent:<display_name>`
    // (see `attach_agent_to_session`), so this authorizes the pull without any
    // new grant/approval.
    // The request is signed with the agent's own key — eidetica authorizes
    // entry-serving against a *proven* key, so naming the pubkey is no longer
    // enough to be served.
    let signing_key = match registry.signing_key_for(&agent.pubkey).await {
        Ok(k) => k,
        Err(e) => {
            tracing::debug!(
                session_db_id,
                agent = %agent.display_name,
                "this peer holds no signing key for the agent; cannot pull: {e}"
            );
            return PullOutcome::Denied;
        }
    };
    let key_name = format!("agent:{}", agent.display_name);
    let permission = eidetica::auth::types::Permission::Write(10);
    let agent_root = adb.database().root_id();
    let peers = match sync.get_tree_peers(agent_root).await {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!(session_db_id, "get_tree_peers failed: {e}");
            return PullOutcome::Unavailable;
        }
    };
    if peers.is_empty() {
        tracing::debug!(session_db_id, "no peers sync this agent DB; cannot pull");
        return PullOutcome::Unavailable;
    }
    // Ask the peer most likely to answer first, and ask one at a time.
    //
    // Eidetica races each peer's addresses concurrently and runs the transfer
    // once on the selected route, but these peer attempts remain sequential so
    // a successful peer ends the search without starting redundant transfers.
    //
    // Ordering by most recent contact puts the peer that is actually serving
    // this agent DB first, so the common case succeeds on the first attempt and
    // never pays for the dead ones at all.
    //
    // Ranking runs on `last_seen`: the stronger "last successful sync" signal
    // eidetica once carried on `PeerInfo` (`last_successful_sync`) is gone —
    // nothing ever wrote it, so it was permanently `None` anyway. Eidetica now
    // exposes a real per-tree/peer `SyncStatus::last_sync`, but it is in-memory
    // only (gone after a restart) and lives on the tree handle rather than on
    // `PeerInfo`, so it is not available at this ranking site. `last_seen` is a
    // weaker signal — it records registration and status updates rather than
    // whether the peer has served anything — but it does separate a live bridge
    // from long-retired identities, which is what this needs.
    let mut ranked: Vec<(String, eidetica::PublicKey)> = Vec::with_capacity(peers.len());
    for peer in &peers {
        let peer_key = peer.public_key().clone();
        match sync.get_peer_info(&peer_key).await {
            Ok(Some(info)) => {
                // A peer we have been told to stop talking to is not a candidate.
                if matches!(info.status, eidetica::sync::PeerStatus::Blocked) {
                    continue;
                }
                ranked.push((info.last_seen, peer_key));
            }
            // No stored info is not a reason to skip it — it just sorts last.
            _ => ranked.push((String::new(), peer_key)),
        }
    }
    if ranked.is_empty() {
        tracing::debug!(session_db_id, "no eligible peers to pull from");
        return PullOutcome::Unavailable;
    }
    // ISO-8601 timestamps sort lexicographically, so reversing puts the most
    // recently contacted peer at the front.
    ranked.sort_by(|a, b| b.0.cmp(&a.0));

    info!(
        session_db_id,
        peer_count = ranked.len(),
        peers = ?ranked.iter().map(|(_, k)| k.to_string()).collect::<Vec<_>>(),
        "Pulling exposed session tree; trying peers in order of most recent contact"
    );

    let mut winner = None;
    let mut tried = Vec::with_capacity(ranked.len());
    for (_, peer_key) in &ranked {
        if check_exposure(adb, session_db_id).await.is_err() {
            return PullOutcome::Unavailable;
        }
        tried.push(peer_key.to_string());
        match sync
            .sync_tree_with_peer_auth(
                peer_key,
                &session_id,
                Some(&signing_key),
                Some(&key_name),
                Some(permission),
                None,
            )
            .await
        {
            Ok(()) => {
                winner = Some(peer_key.clone());
                break;
            }
            Err(e) if pull_denied(&e) => {
                warn!(peer = %peer_key, session_db_id, "Session acquisition denied: {e}");
                return PullOutcome::Denied;
            }
            Err(e) => {
                info!(peer = %peer_key, session_db_id, "Peer did not serve session tree: {e}")
            }
        }
    }
    let Some(winner) = winner else {
        warn!(
            session_db_id,
            peers_tried = tried.len(),
            peers = ?tried,
            "No peer served the session tree"
        );
        return PullOutcome::Unavailable;
    };

    if check_exposure(adb, session_db_id).await.is_err() {
        return PullOutcome::Unavailable;
    }
    // The pull moves entries at the sync layer but establishes no User-layer
    // SigKey mapping, so `open_session` would still fail "No key found for
    // database". Track the session under the key we just authenticated with —
    // the same call that turns on push-on-commit, so the agent's replies flow
    // straight back to the exposing bridge once it starts running turns.
    if let Err(e) = registry
        .enable_on_commit_sync_with_key(&session_id, &agent.pubkey)
        .await
    {
        if acquisition_denied(&e) {
            warn!(
                session_db_id,
                "Session acquisition denied while tracking the pulled tree: {e}"
            );
            return PullOutcome::Denied;
        }
        tracing::debug!(
            session_db_id,
            "tracking pulled session under the agent key failed: {e}"
        );
    }
    // A successful `sync_tree_with_peer_auth` records the (peer, tree) pair for
    // the peer that answered, but a session can be exposed on more than one
    // bridge and only one of them wins the race. Register the session against
    // every peer of the agent DB and let the sync engine decide what to exchange
    // with whom, rather than tracking exposures ourselves.
    //
    // This grants nothing: the relationship only asserts that we will exchange
    // this tree with that peer. Every peer of the agent DB already holds
    // authority over its sessions through the delegation the session carries, so
    // there is nothing here they could not already read. Peers that are gone
    // simply fail in the background, off the critical path.
    for peer in &peers {
        if let Err(e) = sync.add_tree_sync(peer.public_key(), &session_id).await {
            tracing::debug!(
                session_db_id,
                peer = %peer,
                "registering session sync relationship failed: {e}"
            );
        }
    }
    info!(session_db_id, peer = %winner, "Pulled exposed session tree from peer");
    PullOutcome::Pulled
}

fn pull_denied(error: &eidetica::Error) -> bool {
    use eidetica::sync::SyncError;
    error.is_permission_denied()
        || match error {
            eidetica::Error::Sync(e) => match &**e {
                SyncError::AuthenticationRequired(_)
                | SyncError::AuthenticationFailed(_)
                | SyncError::PermissionDenied(_)
                | SyncError::InsufficientPermission { .. }
                | SyncError::BootstrapRejected { .. }
                | SyncError::BootstrapPending { .. } => true,
                // The current wire protocol collapses serving denials and missing
                // trees into string errors. Do not mistake known denials for an
                // offline peer until the protocol carries typed outcomes.
                SyncError::Network(message) => message
                    .strip_prefix("Peer returned error: ")
                    .is_some_and(|reason| {
                        [
                            "Authentication required ",
                            "Authentication required:",
                            "Authentication failed:",
                            "Permission denied:",
                        ]
                        .iter()
                        .any(|prefix| reason.starts_with(prefix))
                    }),
                _ => false,
            },
            _ => false,
        }
}

/// Warn once for each runner default/group member with no hosted Agent DB.
fn warn_unhosted_agent_references(server: &Server) {
    let hosted = server.agent_index();
    let missing = |names: &[String]| -> Vec<String> {
        names
            .iter()
            .filter(|name| hosted.find_by_name(name).is_none())
            .cloned()
            .collect()
    };
    let unknown = missing(&server.default_agents());
    if !unknown.is_empty() {
        warn!(
            agents = %unknown.join(", "),
            "default_agents name(s) with no hosted Agent DB will not attach; create them with /agent new or /agent import"
        );
    }
    for group in server.agent_group_names() {
        let unknown = missing(&server.agent_group(&group).unwrap_or_default());
        if !unknown.is_empty() {
            warn!(
                group = %group,
                members = %unknown.join(", "),
                "agent_groups member(s) with no hosted Agent DB will not attach"
            );
        }
    }
}

/// Startup migration WARN: any locally-hosted agent that is co-owned
/// (more than one active AuthKey) but has no agent-level `home_pubkey` set is still
/// running on the legacy multi-peer "any keyholder runs" path that the
/// home-peer system exists to fix. WARN with the exact `/agent rehost`
/// command the operator should run.
///
/// Solo agents (single AuthKey) are skipped: there's only one peer that
/// can run them anyway, so the lack of `home_pubkey` causes no fork.
async fn warn_unset_home_pubkey_on_coowned(
    registry: &session::SessionRegistry,
    agent_index: &hosted_index::HostedIndex,
) {
    let agents = agent_index.list();
    for entry in &agents {
        // Count active AuthKeys on the agent DB.
        let active_count = match registry
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await
        {
            Ok(Some(adb)) => {
                let Ok(settings) = adb.database().get_settings().await else {
                    continue;
                };
                let Ok(snap) = settings.auth_snapshot().await else {
                    continue;
                };
                let Ok(all) = snap.get_all_keys() else {
                    continue;
                };
                all.values()
                    .filter(|k| matches!(k.status(), eidetica::auth::types::KeyStatus::Active))
                    .count()
            }
            _ => continue,
        };

        if active_count <= 1 {
            continue; // Solo agent, no race possible.
        }

        // Agent-level home_pubkey check.
        let agent_level_home = match registry
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await
        {
            Ok(Some(adb)) => db_kind::read_agent_home_pubkey(adb.database()).await,
            _ => None,
        };
        if agent_level_home.is_none() {
            warn!(
                agent = %entry.display_name,
                active_keys = active_count,
                "Co-owned agent has no agent-level home_pubkey set — Fresh schedule \
                 fires may run on multiple peers. Run `/agent rehost --agent {}` \
                 from the peer that should own them.",
                entry.display_name
            );
        }
    }
}

/// Resolve the configured web-search backends: extract each API key (if any)
/// into the SecretStore, then materialize the `SearchBackend` enum. Falls
/// back to DuckDuckGo HTML scraping when no config or no key is present.
/// Missing keys for API-backed providers log a warning and also fall back to
/// DuckDuckGo rather than failing startup.
async fn build_web_search_backends(
    config: &mut Config,
    secrets: &security::SecretStore,
) -> Vec<tools::SearchBackend> {
    use config::WebSearchBackendKind as Kind;
    let Some(ws_config) = config.web_search.as_mut() else {
        info!(chain = ?["duckduckgo"], "web_search backends (default)");
        return vec![tools::SearchBackend::DuckDuckGo];
    };

    let mut built: Vec<tools::SearchBackend> = Vec::with_capacity(ws_config.backends.len());
    for (idx, entry) in ws_config.backends.iter_mut().enumerate() {
        // Resolve `${VAR}` in api_key, then stash the secret under a unique
        // per-entry ref ID. Same env-resolution pattern as LLM backend keys.
        let resolved_key = entry.api_key.take().and_then(|raw| {
            let resolved = security::SecretStore::resolve_env(&raw).unwrap_or_else(|e| {
                tracing::warn!("Failed to resolve web_search.backends[{idx}] api_key: {e}");
                raw
            });
            if resolved.is_empty() {
                None
            } else {
                Some(resolved)
            }
        });
        if let Some(ref key) = resolved_key {
            let ref_id = format!("secret:web_search.{idx}.api_key");
            secrets.insert(ref_id.clone(), key.clone()).await;
            entry.api_key_ref = Some(ref_id);
        }

        let needs_key = matches!(
            entry.kind,
            Kind::Kagi | Kind::Tavily | Kind::Brave | Kind::Serper
        );
        if needs_key && resolved_key.is_none() {
            tracing::warn!(
                index = idx,
                backend = ?entry.kind,
                "web_search backend requires an api_key — skipping"
            );
            continue;
        }
        match entry.kind {
            Kind::Kagi => built.push(tools::SearchBackend::Kagi {
                api_key: resolved_key.expect("needs_key guard"),
            }),
            Kind::Tavily => built.push(tools::SearchBackend::Tavily {
                api_key: resolved_key.expect("needs_key guard"),
            }),
            Kind::Brave => built.push(tools::SearchBackend::Brave {
                api_key: resolved_key.expect("needs_key guard"),
            }),
            Kind::Serper => built.push(tools::SearchBackend::Serper {
                api_key: resolved_key.expect("needs_key guard"),
            }),
            Kind::Searxng => {
                let Some(base_url) = entry.url.clone() else {
                    tracing::warn!(
                        index = idx,
                        "web_search searxng entry missing required `url:` — skipping"
                    );
                    continue;
                };
                built.push(tools::SearchBackend::Searxng { base_url });
            }
            Kind::DuckDuckGo => built.push(tools::SearchBackend::DuckDuckGo),
        }
    }

    if built.is_empty() {
        tracing::warn!(
            "web_search: no usable backends after resolution — falling back to duckduckgo"
        );
        built.push(tools::SearchBackend::DuckDuckGo);
    }

    let chain: Vec<&'static str> = built
        .iter()
        .map(|b| match b {
            tools::SearchBackend::Kagi { .. } => "kagi",
            tools::SearchBackend::Tavily { .. } => "tavily",
            tools::SearchBackend::Brave { .. } => "brave",
            tools::SearchBackend::Serper { .. } => "serper",
            tools::SearchBackend::Searxng { .. } => "searxng",
            tools::SearchBackend::DuckDuckGo => "duckduckgo",
        })
        .collect();
    info!(chain = ?chain, "web_search backends");

    // Configuring a backend does not authorize it: the host judges each
    // request against web_search's grants. Flag a private SearxNG instance
    // that the policy tier already refuses, so the operator sees the fix at
    // startup rather than as a failover at search time.
    let policy_grants = config
        .security
        .as_ref()
        .and_then(|s| s.tool_policies.as_ref())
        .and_then(|p| p.get("web_search"))
        .and_then(|p| p.grants.clone())
        .unwrap_or_default();
    tools::warn_unauthorized_private_backends(&built, &policy_grants);
    built
}
