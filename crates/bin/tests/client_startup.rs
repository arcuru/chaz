//! Frontend bootstrap against a real, disposable authenticated service.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chaz_core::{
    agent::AgentRegistry,
    agent_db::{AgentDb, AgentDbConfig, AgentMeta, create_agent_db},
    backends::BackendManager,
    config::{Config, ExecutionRole},
    instance,
    server::{self, BuildOptions, BuiltServer, McpReadiness},
    session::SessionRegistry,
};
use eidetica::{
    Instance, NewAccount, backend::database::InMemory, crdt::Doc, service::ServiceServer,
};
use tokio::sync::watch;

#[derive(Debug, Default, PartialEq, Eq)]
struct CredentialWrites {
    web_search: usize,
    embedding: usize,
}

/// Each generation gets its own connection and counts. Forward the original
/// signed requests to the owner for authentication and persistence.
fn spawn_credential_probe(
    proxy_socket: &Path,
    socket: PathBuf,
) -> tokio::task::JoinHandle<eidetica::Result<CredentialWrites>> {
    let listener = tokio::net::UnixListener::bind(proxy_socket).unwrap();
    tokio::spawn(async move {
        use eidetica::service::protocol::{DatabaseOp, ServiceRequest, read_frame, write_frame};
        let (client, _) = listener.accept().await?;
        let service = tokio::net::UnixStream::connect(&socket).await?;
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_service, mut to_service) = service.into_split();
        let requests = async {
            let mut writes = CredentialWrites::default();
            loop {
                let frame = match read_frame::<_, serde_json::Value>(&mut from_client).await {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    // Eidetica retires the connection if shutdown cancels a
                    // write mid-frame. That tail was never a submitted entry.
                    Err(eidetica::Error::Io(error))
                        if error.kind() == std::io::ErrorKind::UnexpectedEof =>
                    {
                        break;
                    }
                    Err(error) => return Err(error),
                };
                if let Ok(ServiceRequest::AuthenticatedDb(request)) =
                    serde_json::from_value(frame.clone())
                    && let DatabaseOp::SubmitSignedEntry { entry } = request.op
                    && let Ok(data) = entry.data("credentials")
                {
                    // DocStore encodes a JSON delta with nested dotted paths.
                    let delta: Doc = serde_json::from_slice(data)
                        .unwrap_or_else(|_| panic!("invalid credentials delta"));
                    writes.web_search +=
                        usize::from(delta.get("secret:web_search.0.api_key").is_some());
                    writes.embedding += usize::from(
                        delta
                            .get("embedding:openai/text-embedding-3-small")
                            .is_some(),
                    );
                }
                write_frame(&mut to_service, &frame).await?;
            }
            Ok(writes)
        };
        tokio::select! {
            result = requests => result,
            result = tokio::io::copy(&mut from_service, &mut to_client) => {
                result?;
                Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "owner closed before startup connection").into())
            }
        }
    })
}

fn startup_config(proxy_socket: &Path) -> Config {
    serde_yaml::from_str(&format!(
        r#"
execution: client
eidetica:
  connection: unix://{}
  login: {{ username: startup, password: test-password }}
default_agents: [selected]
backends:
  - name: catalog
    type: openaicompatible
    api_key: catalog-key
    api_base: http://127.0.0.1:1/v1
    models: [{{ name: fallback-model }}, {{ name: display-model, context_window: 8192 }}]
agent_state_allowlist:
  schedule: [selected]
web_search:
  backends: [{{ type: brave, api_key: executor-search-key }}]
embedding:
  backend: openai
  api_key: executor-embedding-key
  model: text-embedding-3-small
"#,
        proxy_socket.display()
    ))
    .unwrap()
}

struct StartupFixture {
    dir: tempfile::TempDir,
    socket: PathBuf,
    agent_db: AgentDb,
    db: eidetica::Database,
    sid: String,
    shutdown: watch::Sender<()>,
    service_task: tokio::task::JoinHandle<eidetica::Result<()>>,
}

impl StartupFixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("owner.sock");
        let (owner, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("startup", "test-password"),
        )
        .await
        .unwrap();
        let (agent_db, pubkey) = create_agent_db(
            &mut user,
            "selected",
            &AgentDbConfig {
                model: Some("display-model".into()),
                ..Default::default()
            },
            &AgentMeta {
                display_name: Some("selected".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let registry =
            SessionRegistry::new(owner.clone(), user, Arc::new(AgentRegistry::default()))
                .await
                .unwrap();
        let (_, db) = registry.create_session(Some("fixture")).await.unwrap();
        let sid = db.root_id().to_string();
        registry
            .set_session_name(&sid, "selected-session".into())
            .await
            .unwrap();
        registry
            .attach_agent_to_session(
                &sid,
                &chaz_core::hosted_index::DbEntry {
                    db_id: agent_db.id(),
                    display_name: "selected".into(),
                    pubkey,
                },
            )
            .await
            .unwrap();
        let service = ServiceServer::bind(owner, &socket).await.unwrap();
        let (shutdown, receiver) = watch::channel(());
        let service_task = tokio::spawn(service.run(receiver));

        Self {
            dir,
            socket,
            agent_db,
            db,
            sid,
            shutdown,
            service_task,
        }
    }

    async fn build(&self, config: &mut Config, targeted_session: Option<String>) -> BuiltServer {
        let connected = instance::connect(config).await.unwrap();
        let mut opts = BuildOptions::local(
            self.dir.path().join("config.yaml"),
            connected.capabilities,
            Vec::new(),
            McpReadiness::Deferred,
        );
        opts.targeted_session = targeted_session;
        server::build(config, connected.instance, connected.user, opts)
            .await
            .unwrap()
    }

    async fn exercise_client(&self, mut client_config: Config) {
        let Self {
            agent_db, db, sid, ..
        } = self;
        let started = Instant::now();
        let built = self
            .build(&mut client_config, Some("selected-session".into()))
            .await;
        println!("client bootstrap: {:?}", started.elapsed());
        let backend = BackendManager::new(&client_config.backends, built.secret_store.clone());
        assert_eq!(backend.resolve_model_name(None), "fallback-model");
        assert_eq!(
            built.secret_store.get("backend:catalog").as_deref(),
            Some("catalog-key")
        );
        assert!(!built.server.is_executor_authorized());
        assert!(built.server.is_startup_ready());
        assert!(built.server.routine_engine().is_none());
        assert!(built.server.extensions().tools_for_registry().is_empty());
        let (_, observed) = built.registry.open_session(sid).await.unwrap();
        let ctx = chaz_core::commands::CommandContext {
            server: &built.server,
            secrets: &built.secret_store,
            backend: &backend,
            session_db_id: sid,
            session_db: &observed,
            current_agent: "selected",
            session_name: Some("selected-session"),
        };
        for name in ["memory", "skills", "schedule"] {
            let chaz_core::commands::Parsed::Command(command) =
                chaz_core::commands::parse(&format!("/extensions add {name}"))
            else {
                panic!("extension activation must parse");
            };
            // Commands retain ordinary per-session activation and attribution.
            assert!(matches!(
                chaz_core::commands::dispatch(command, &ctx).await,
                chaz_core::commands::CommandOutcome::Text(_)
            ));
            let command = chaz_core::commands::Command::Extension {
                name: name.into(),
                args: "list".into(),
            };
            assert!(
                matches!(
                    chaz_core::commands::dispatch(command, &ctx).await,
                    chaz_core::commands::CommandOutcome::Text(_)
                ),
                "client command /{name} must remain usable"
            );
        }
        // Client presentation follows the hosted Agent DB's persisted config.
        let model =
            chaz_core::commands::dispatch(chaz_core::commands::Command::Model(None), &ctx).await;
        assert!(
            matches!(model, chaz_core::commands::CommandOutcome::Text(text) if text.contains("Current Model: display-model (agent default)"))
        );
        let schedule = chaz_core::commands::Command::Extension {
            name: "schedule".into(),
            args: "add interval client-schedule 3600 selected client-command".into(),
        };
        assert!(matches!(
            chaz_core::commands::dispatch(schedule, &ctx).await,
            chaz_core::commands::CommandOutcome::Text(text) if text.contains("client-schedule")
        ));
        let saved = agent_db
            .find_schedule("client-schedule")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.prompt, "client-command");
        assert_eq!(
            saved.target,
            chaz_core::agent_db::ScheduleTarget::Pinned {
                session_db_id: sid.clone()
            }
        );
        assert!(
            built
                .server
                .register_session(db, backend, None, None)
                .await
                .is_err()
        );
        // Tear down this generation before the executor positive control.
        built.shutdown().await;
    }

    async fn exercise_executor(&self, mut executor_config: Config) {
        // Positive control: the executor writes both keys and registers the
        // schedule saved by the client. The fixture queues no turns and the
        // schedule is not due.
        executor_config.execution = Some(ExecutionRole::Executor);
        executor_config.web_search.as_mut().unwrap().backends[0].api_key =
            Some("positive-search-key".into());
        executor_config.embedding.as_mut().unwrap().api_key = Some("positive-embedding-key".into());
        let built = self.build(&mut executor_config, None).await;
        let routine_id = chaz_core::routine::RoutineId::new(format!(
            "agent:{}:client-schedule",
            self.agent_db.id()
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(engine) = built.server.routine_engine()
                    && engine.get(&routine_id).await.is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        built.shutdown().await;
    }

    async fn observe_credentials(&self, role: ExecutionRole) -> CredentialWrites {
        let socket = self.dir.path().join(match role {
            ExecutionRole::Client => "client.sock",
            ExecutionRole::Executor => "executor.sock",
        });
        let probe = spawn_credential_probe(&socket, self.socket.clone());
        let config = startup_config(&socket);
        match role {
            ExecutionRole::Client => self.exercise_client(config).await,
            ExecutionRole::Executor => self.exercise_executor(config).await,
        }
        // Drain requests through EOF after shutdown before sampling. A late
        // client frame stays on the client connection, not the executor's.
        tokio::time::timeout(Duration::from_secs(5), probe)
            .await
            .expect("startup connection did not close after shutdown")
            .unwrap()
            .unwrap()
    }

    async fn shutdown(self) {
        drop(self.shutdown);
        self.service_task.await.unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_readiness_skips_executor_credentials_and_schedule_engine() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let fixture = StartupFixture::new().await;
    let client_writes = fixture.observe_credentials(ExecutionRole::Client).await;
    let executor_writes = fixture.observe_credentials(ExecutionRole::Executor).await;
    fixture.shutdown().await;

    assert_eq!(
        client_writes,
        CredentialWrites::default(),
        "client wrote executor credentials"
    );
    assert_eq!(
        executor_writes,
        CredentialWrites {
            web_search: 1,
            embedding: 1,
        },
        "executor must write each credential once"
    );
}
