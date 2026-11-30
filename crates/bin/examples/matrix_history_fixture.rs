//! Provision the two direct operators in the disposable Matrix E2E harness.
//! Never called by bridge/daemon startup or ordinary Matrix attach.
use anyhow::{Context, Result, ensure};
use chaz_core::{
    agent_db::{AgentDb, SessionRef},
    config::Config,
    extension::{ExtensionEvent, append_event},
    hosted_index, instance,
    session::{AgentRef, bind_conversational_transport, fixed_call, update_meta_on_db},
};
use eidetica::{PublicKey, account::SyncSettings, auth::types::Permission, sync::Address};
use std::path::Path;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [daemon_path, bridge_path, login, room, bridge_key, journal] = args.as_slice() else {
        anyhow::bail!(
            "expected the disposable daemon/bridge configs, Matrix login/room, bridge key and journal"
        );
    };
    let config =
        |path| -> Result<Config> { Ok(serde_yaml::from_str(&std::fs::read_to_string(path)?)?) };
    let daemon_config = config(daemon_path)?;
    let bridge_config = config(bridge_path)?;
    // The fixture has no live target or model invocation path. Never accept a
    // service connection, iroh, or a listener other than local fixture HTTP.
    for cfg in [&daemon_config, &bridge_config] {
        let eidetica = cfg
            .eidetica
            .as_ref()
            .context("missing fixture connection")?;
        let sync = eidetica
            .sync
            .as_ref()
            .context("missing fixture HTTP listener")?;
        ensure!(
            eidetica.connection.starts_with("sqlite://")
                && !sync.iroh
                && sync.tickets.is_empty()
                && sync
                    .http_listen
                    .as_deref()
                    .is_some_and(|s| s.starts_with("127.0.0.1:")),
            "history fixture requires direct loopback HTTP peers"
        );
    }
    let mut daemon = instance::connect(&daemon_config).await?;
    let mut bridge = instance::connect(&bridge_config).await?;
    let bridge_key = PublicKey::from_prefixed_string(bridge_key)?;
    let (agents, _, _) = hosted_index::build_from_user(&daemon.user).await?;
    let agent = agents
        .find_unique_by_name("chaz")?
        .context("missing fixture Agent")?;
    let agent_db = AgentDb::from_database(
        daemon
            .user
            .open_database_with_key(&agent.db_id, &agent.pubkey)
            .await?,
    );
    let admin = daemon.user.get_default_key()?;
    let root = fixed_call::allocate_root(&mut daemon.user, &admin).await?;
    let binding = fixed_call::Binding::provision(
        Path::new(journal),
        root.root_id().clone(),
        fixed_call::Resource {
            transport: "matrix".into(),
            login: login.clone(),
            channel: room.clone(),
            operation: "matrix__history".into(),
        },
        agent.pubkey.clone(),
        bridge_key.clone(),
    )?;
    fixed_call::install(&root, &binding).await?;
    bind_conversational_transport(&root, "matrix", login, room).await?;
    // This first disposable route never restores hook-local state, or
    // dispatches from an auxiliary compactor. Keep normal screening enabled.
    for name in [
        "memory",
        "skills",
        "path_normalizer",
        "security_warnings",
        "autocompact",
    ] {
        append_event(
            &root,
            ExtensionEvent::Deactivated {
                name: name.into(),
                timestamp: chrono::Utc::now(),
            },
        )
        .await?;
    }
    update_meta_on_db(&root, |meta| {
        meta.host_agent_db_id = Some(agent.db_id.to_string());
        meta.agents = vec![AgentRef {
            db_id: agent.db_id.to_string(),
            display_name: agent.display_name.clone(),
            home_pubkey: None,
        }];
    })
    .await?;
    daemon
        .user
        .track_database(
            root.root_id().clone(),
            &agent.pubkey,
            SyncSettings::on_commit(),
        )
        .await?;
    let daemon_sync = daemon.instance.sync().context("daemon sync unavailable")?;
    let bridge_sync = bridge.instance.sync().context("bridge sync unavailable")?;
    let addr = Address::http(daemon_sync.get_server_address().await?);
    let signer = bridge.user.get_signing_key(&bridge_key)?;
    bridge_sync
        .sync_with_peer_for_bootstrap_with_key(
            &addr,
            root.root_id(),
            &signer,
            "bridge",
            Permission::Write(10),
        )
        .await?;
    bridge
        .user
        .track_database(
            root.root_id().clone(),
            &bridge_key,
            SyncSettings::on_commit(),
        )
        .await?;
    fixed_call::FixedCall::open_matrix_fulfiller(&bridge.user, binding.clone(), &bridge_key)
        .await?;
    agent_db
        .register_session_ref(SessionRef {
            session_db_id: root.root_id().to_string(),
            exposed_on: vec![login.clone()],
        })
        .await?;
    println!("{}", serde_json::to_string(&binding)?);
    bridge_sync.stop_server().await?;
    daemon_sync.stop_server().await?;
    Ok(())
}
