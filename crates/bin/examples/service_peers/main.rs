//! Two independent service owners; run with `just e2e-service`.
mod fixture;

use std::{path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use chaz_core::{
    agent::AgentRegistry,
    agent_db::{AgentDbConfig, AgentMeta, create_agent_db},
    backends::BackendManager,
    config::Config,
    instance,
    server::{self, BuildOptions, BuiltServer, McpReadiness},
    session::{
        EntryType, Session, SessionEntry, SessionRegistry, set_session_description,
        try_read_meta_from_db,
    },
};
use eidetica::entry::ID;
use fixture::{Peer, share};
use tokio::time::{sleep, timeout};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

async fn setup(executor: &Peer, client: &Peer) -> Result<(ID, ID)> {
    let mut account = executor
        .owner
        .login_account("executor", "test-password")
        .await?;
    let observer = client
        .owner
        .login_account("client", "test-password")
        .await?;
    ensure!(account.get_default_key()? != observer.get_default_key()?);
    ensure!(executor.owner.id() != client.owner.id());
    let (agent, _) = create_agent_db(
        &mut account,
        "selected",
        &AgentDbConfig {
            model: Some("stub-model".into()),
            ..Default::default()
        },
        &AgentMeta {
            display_name: Some("selected".into()),
            ..Default::default()
        },
    )
    .await?;
    let agents = Arc::new(AgentRegistry::default());
    let registry = SessionRegistry::new(executor.owner.clone(), account, agents.clone()).await?;
    SessionRegistry::new(client.owner.clone(), observer, agents).await?;
    let (_, existing) = registry.create_session(Some("existing")).await?;
    set_session_description(&existing, Some("baseline")).await?;
    share(executor, client, &existing, None)
        .await
        .context("share existing session")?;
    share(executor, client, agent.database(), Some("agent:selected"))
        .await
        .context("share agent")?;
    let (connection, reader) = client.client().await?;
    let db = reader.open_database(existing.root_id()).await?;
    ensure!(try_read_meta_from_db(&db).await?.description.as_deref() == Some("baseline"));
    connection.remote_connection().unwrap().retire();
    println!("existing session: baseline visible");
    Ok((existing.root_id().clone(), agent.id()))
}

async fn background(executor: &Peer, client: &Peer, id: &ID, marker: &str) -> Result<()> {
    let (connection, writer) = client.client().await?;
    let db = writer.open_database(id).await?;
    let before = db.snapshot().await?;
    set_session_description(&db, Some(marker)).await?;
    let after = db.snapshot().await?;
    connection.remote_connection().unwrap().retire();
    let fresh = after
        .tips()
        .iter()
        .find(|tip| !before.tips().contains(tip))
        .context("no new tip")?;
    // Storage presence only. No receiving account, session open or sync request
    // until the exact new entry has arrived at the other service.
    timeout(Duration::from_secs(20), async {
        while !executor.owner.has_entry(fresh).await {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .with_context(|| format!("{marker}: no background transfer"))?;
    println!("{marker}: entry arrived before reader connected");
    let (connection, reader) = executor.client().await?;
    let db = reader.open_database(id).await?;
    ensure!(
        try_read_meta_from_db(&db).await?.description.as_deref() == Some(marker),
        "{marker}: not visible"
    );
    connection.remote_connection().unwrap().retire();
    println!("{marker}: visible by normal service read");
    Ok(())
}

async fn runtime(
    dir: &Path,
    peer: &Peer,
    role: &str,
    stub: &MockServer,
) -> Result<(BuiltServer, Config)> {
    let root = dir.join(&peer.name).join(role);
    let mut config: Config = serde_yaml::from_str(&format!(
        r#"
state_dir: {root}/state
agent_config_dir: {root}/agents
execution: {role}
eidetica:
  connection: unix://{socket}
  login: {{ username: {login}, password: test-password }}
default_agents: [selected]
backends:
  - name: stub
    type: openaicompatible
    api_base: {url}/v1
    api_key: fixture
    models: [{{name: stub-model, context_window: 65536}}]
mcp_servers: []
"#,
        root = root.display(),
        socket = peer.socket.display(),
        login = peer.name,
        url = stub.uri()
    ))?;
    let connected = instance::connect(&config).await?;
    let opts = BuildOptions::local(
        root.join("config.yaml"),
        connected.capabilities,
        vec![],
        McpReadiness::Deferred,
    );
    let built = server::build(&mut config, connected.instance, connected.user, opts).await?;
    ensure!(built.server.is_executor_authorized() == (role == "executor"));
    while !built.server.is_startup_ready() {
        sleep(Duration::from_millis(50)).await;
    }
    Ok((built, config))
}

async fn calls(stub: &MockServer) -> usize {
    stub.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method == "POST")
        .count()
}

async fn new_session(dir: &Path, executor: &Peer, client: &Peer, agent_id: &ID) -> Result<()> {
    let model = MockServer::start().await;
    let trap = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"fixture", "object":"chat.completion", "model":"stub-model", "created":1,
            "choices":[{"index":0,"message":{"role":"assistant","content":"fixture reply"},"finish_reason":"stop"}]
        }))).mount(&model).await;
    let (resident, _) = runtime(dir, executor, "executor", &model).await?;
    let (frontend, config) = runtime(dir, client, "client", &trap).await?;
    ensure!(frontend.server.extensions().tools_for_registry().is_empty());
    let (id, db) = frontend.registry.create_session(Some("cli")).await?;
    ensure!(
        frontend.server.auto_attach_default_agent(&id.0).await == ["selected"],
        "default agent not attached"
    );
    frontend.server.load_session_entities(&db).await?;
    frontend
        .server
        .watch_session(
            &db,
            BackendManager::new(&config.backends, frontend.secret_store.clone()),
            None,
            None,
        )
        .await?;
    let mut session = Session::try_new(id.clone(), db.clone()).await?;
    session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "fixture prompt".into(),
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await?;
    let agent = frontend
        .registry
        .open_agent_db(agent_id, None)
        .await?
        .context("client agent")?;
    ensure!(
        agent
            .find_session_ref(&id.0)
            .await?
            .context("client Agent DB missing session")?
            .exposed_on
            .is_empty()
    );
    println!("new session: queued and listed locally without bridge exposure");
    let remote = resident
        .registry
        .open_agent_db(agent_id, None)
        .await?
        .context("executor agent")?;
    let mut listed = false;
    let mut acquired = false;
    let mut adopted = false;
    let mut replies = 0;
    for _ in 0..100 {
        listed = remote.find_session_ref(&id.0).await?.is_some();
        acquired = executor.owner.has_database(db.root_id()).await;
        adopted = resident.server.is_watching_session(&id.0).await;
        let view = Session::try_new(id.clone(), db.clone()).await?;
        replies = view
            .entries()
            .iter()
            .filter(|e| {
                e.sender == "selected"
                    && e.entry_type == EntryType::Message
                    && e.content == "fixture reply"
            })
            .count();
        if replies > 0 {
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }
    let before = calls(&model).await;
    println!(
        "executor Agent DB listed: {listed}\nacquired: {acquired}\nadopted: {adopted}\nexecutor calls: {before}\nclient replies: {replies}"
    );
    resident.shutdown().await;
    drop(resident);
    let (reconnected, _) = runtime(dir, executor, "executor", &model).await?;
    sleep(Duration::from_secs(2)).await;
    let after = calls(&model).await;
    let client_calls = calls(&trap).await;
    let view = Session::try_new(id, db).await?;
    let tool_calls = view
        .entries()
        .iter()
        .filter(|e| e.entry_type == EntryType::ToolCall)
        .count();
    let final_replies = view
        .entries()
        .iter()
        .filter(|e| e.entry_type == EntryType::Message && e.sender == "selected")
        .count();
    println!(
        "executor calls after reconnect: {after}\nclient replies after reconnect: {final_replies}\nclient model calls: {client_calls}\ntool calls in session: {tool_calls}\nclient tool registry empty: {}",
        frontend.server.extensions().tools_for_registry().is_empty()
    );
    reconnected.shutdown().await;
    frontend.shutdown().await;
    ensure!(
        client_calls == 0
            && tool_calls == 0
            && final_replies == 1
            && listed
            && acquired
            && adopted
            && before == 1
            && replies == 1
            && after == 1,
        "new session handoff incomplete"
    );
    Ok(())
}

async fn exercise() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let executor = Peer::start(dir.path(), "executor").await?;
    let client = Peer::start(dir.path(), "client").await?;
    let (existing, agent) = setup(&executor, &client).await?;
    let first = background(&executor, &client, &existing, "after setup").await;
    println!("first transfer: {first:?}");
    let executor = executor.restart().await?;
    let second = background(&executor, &client, &existing, "after restart").await;
    println!("second transfer: {second:?}");
    println!("same-service control:");
    let control = new_session(dir.path(), &executor, &executor, &agent).await;
    println!("control: {control:?}\ncross-service handoff:");
    let handoff = new_session(dir.path(), &executor, &client, &agent).await;
    println!("handoff: {handoff:?}");
    client.stop().await;
    executor.stop().await;
    first.and(second).and(control).and(handoff)
}

#[tokio::main]
async fn main() -> Result<()> {
    timeout(Duration::from_secs(120), exercise()).await?
}
