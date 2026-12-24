//! `chaz-matrix` — the standalone Matrix bridge.
//!
//! This is its own process and `fn main()`, linking `chaz-core` + the
//! `chaz-matrix-bridge` library. It connects to Eidetica through the shared
//! connector like every other Chaz process: its configuration names the
//! connection, the existing login, and the execution role explicitly. As a
//! direct owner it is its own Eidetica peer — its own backend, its own key —
//! and reaches each agent's DB through an access ticket (`/agent share` on the
//! executor → ticket bootstrap here). As a service client it shares the
//! Eidetica daemon's login with the executor and holds the agent DBs already.
//! Either way it is transport I/O: inbound Matrix messages are proxied into
//! the session DBs, and the configured executor runs the agents whose replies
//! are delivered to the room with durable per-room progress.
//!
//! Bring-up order is load-bearing for a direct owner: sync is configured by
//! the connector before access can be bootstrapped, and the agent DBs must be
//! ticket-bootstrapped before the `Server` is assembled (so the hosted index
//! discovers them rather than minting local copies).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chaz_core::bridge::Bridge;
use chaz_core::bridge::process::{self, BridgeGeneration, LoginOutcome, LoginSpec, SyncIdentity};
use chaz_core::bridge_db::{BridgeDb, create_bridge_db, find_bridge_db};
use chaz_core::bridge_identity::{BRIDGE_KEY_NAME, BridgeIdentity, ensure_bridge_key};
use chaz_core::config::Config;
use chaz_core::instance::{self, ConnectedInstance, InstanceOwnership};
use chaz_core::server;

use chaz_matrix_bridge::login_state::Resolution;
use chaz_matrix_bridge::service_settings;
use chaz_matrix_bridge::{MatrixBridge, MatrixBridgeConfig, MatrixCredentials};

use clap::Parser;
use eidetica::AccountSession;
use eidetica::auth::crypto::PublicKey;
use eidetica::entry::ID;
use tokio::sync::Notify;
use tracing::{info, warn};

#[cfg(all(test, unix))]
mod settings_tests;

#[derive(Parser)]
#[command(author, version, about = "Standalone Matrix bridge for chaz", long_about = None)]
struct Args {
    /// Path to the bridge config file. When unset, falls back to
    /// `$XDG_CONFIG_HOME/chaz/matrix-bridge.yaml`. The file carries both the
    /// bridge's own settings (`label`, `unlock_password`, `logins`) and the
    /// chaz config the runtime needs (`backends`, `security`).
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Print this bridge's public key and exit, generating it if this is the
    /// first run as a direct owner. Service clients use the identity already
    /// provisioned by `settings init`.
    ///
    /// This is the identity the owning peer authorizes — feed it to `chaz cmd
    /// '/agent invite <agent> <pubkey> write'` to pre-grant access, and the
    /// bridge bootstraps on its next start with no approval round-trip. Run it
    /// with the bridge stopped; it opens the bridge's own backend.
    #[arg(long)]
    print_pubkey: bool,

    /// Print the direct owner's sync device key for HTTP peer registration.
    /// This is not the database access key used by /agent invite.
    #[arg(long, conflicts_with = "print_pubkey")]
    print_device_key: bool,

    /// Maintenance subcommands that run once and exit instead of starting the
    /// bridge.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Inspect or leave rooms for a bridge login.
    Rooms(RoomsArgs),
    /// Manage encryption keys with the bridge stopped (no chaz database access).
    Keys(chaz_matrix_bridge::keys::KeysArgs),
    /// Provision or repair Matrix settings on an Eidetica service connection.
    #[command(subcommand)]
    Settings(SettingsCommand),
}

#[derive(clap::Subcommand)]
enum SettingsCommand {
    /// Adopt or create and seed settings. Stop all bridges sharing the account and label first.
    Init,
    /// Rebind to the verified original settings root without touching credentials or keys.
    Repair { full_id: String },
    /// Complete an interrupted legacy creation using the original logged root and owner key.
    FinishCreation { full_id: String, owner_key: String },
}

#[derive(clap::Args)]
struct RoomsArgs {
    #[command(subcommand)]
    command: RoomsCommand,
}

#[derive(clap::Subcommand)]
enum RoomsCommand {
    /// List every joined Matrix room without changing membership.
    List(RoomSelection),

    /// Preview leaving every joined room, or perform it with --execute.
    LeaveAll(LeaveAllArgs),
}

#[derive(clap::Args)]
struct RoomSelection {
    /// Operate on this login (MXID) when the bridge config has several.
    #[arg(long)]
    login: Option<String>,
}

#[derive(clap::Args)]
struct LeaveAllArgs {
    #[command(flatten)]
    selection: RoomSelection,

    /// Actually leave the rooms (the default is a dry-run preview).
    #[arg(long)]
    execute: bool,

    /// True reset: also reject every pending invite and forget each room
    /// after leaving it. Stop the bridge first so its invite auto-joiner
    /// cannot race the reset.
    #[arg(long)]
    reset: bool,

    /// Leave attempts per room before giving up.
    #[arg(long, default_value_t = 3, value_parser = parse_retries)]
    retries: u32,

    /// Delay between rooms, in milliseconds.
    #[arg(long, default_value_t = 250, value_parser = parse_delay_ms)]
    delay_ms: u64,
}

/// Clap value parser for `rooms leave-all --retries`: leave attempts per room, bounded to
/// 1..=10. Zero would be a no-op loop, and anything above the cap would stall a
/// reset indefinitely.
fn parse_retries(s: &str) -> Result<u32, String> {
    let retries: u32 = s
        .parse()
        .map_err(|_| format!("'{s}' is not a valid retry count"))?;
    if !(1..=10).contains(&retries) {
        return Err(format!("retries must be between 1 and 10, got {retries}"));
    }
    Ok(retries)
}

/// Clap value parser for `rooms leave-all --delay-ms`: delay between rooms, bounded to
/// 100..=60000 — a 100ms floor against hammering the homeserver, and a 60s
/// ceiling so a reset over many rooms cannot drag.
fn parse_delay_ms(s: &str) -> Result<u64, String> {
    let delay_ms: u64 = s
        .parse()
        .map_err(|_| format!("'{s}' is not a valid delay in milliseconds"))?;
    if !(100..=60_000).contains(&delay_ms) {
        return Err(format!(
            "delay_ms must be between 100 and 60000, got {delay_ms}"
        ));
    }
    Ok(delay_ms)
}

/// A login that bootstrapped access and has its credentials in hand, ready to
/// spawn a [`MatrixBridge`].
#[derive(Clone)]
struct ReadyLogin {
    spec: LoginSpec,
    creds: MatrixCredentials,
    /// This login's resolved per-login Matrix state directory.
    state_dir: PathBuf,
    history: Option<chaz_matrix_bridge::MatrixHistoryServing>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    anyhow::ensure!(
        !args.print_device_key || args.command.is_none(),
        "`--print-device-key` cannot be combined with a maintenance command"
    );
    anyhow::ensure!(
        !args.print_pubkey || !matches!(args.command, Some(Command::Settings(_))),
        "`--print-pubkey` cannot be combined with `settings`"
    );

    if let Some(Command::Keys(keys)) = &args.command {
        // SDK tracing may include secret-storage progress. Maintenance emits
        // only its explicit nonsecret diagnostics, regardless of RUST_LOG.
        let config_path = resolve_config_path(args.config.as_deref())?;
        let contents = std::fs::read_to_string(config_path)?;
        let cfg: MatrixBridgeConfig = serde_yaml::from_str(&contents)
            .map_err(|_| anyhow::anyhow!("cannot parse Matrix maintenance config"))?;
        return chaz_matrix_bridge::keys::run(&cfg, keys).await;
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let config_path = resolve_config_path(args.config.as_deref())?;

    // The `rooms` maintenance subcommand runs once and exits; it never starts
    // the bridge or opens the bridge's own backend.
    if let Some(Command::Rooms(rooms)) = &args.command {
        let (login, execute, reset, retries, delay_ms) = match &rooms.command {
            RoomsCommand::List(selection) => (selection.login.as_deref(), false, false, 3, 250),
            RoomsCommand::LeaveAll(args) => (
                args.selection.login.as_deref(),
                args.execute,
                args.reset,
                args.retries,
                args.delay_ms,
            ),
        };
        let contents = std::fs::read_to_string(&config_path)?;
        let bridge_cfg: MatrixBridgeConfig = match serde_yaml::from_str(&contents) {
            Ok(cfg) => cfg,
            Err(e) => {
                println!("cannot parse bridge config {}: {e}", config_path.display());
                std::process::exit(2);
            }
        };
        let code = chaz_matrix_bridge::rooms::run_rooms(
            &config_path,
            &bridge_cfg,
            login,
            execute,
            reset,
            retries,
            delay_ms,
        )
        .await;
        std::process::exit(i32::from(code));
    }

    let contents = std::fs::read_to_string(&config_path)?;

    // Parse the same bytes twice: once as the full chaz config (backends,
    // security) the runtime needs, and once for the bridge's own
    // section (label, unlock_password, logins).
    let mut config: Config = serde_yaml::from_str(&contents)?;
    // Agents live in their Agent DBs; refuse a legacy root `agents:` block
    // before connecting or bootstrapping anything.
    chaz_core::config::reject_legacy_agents(&config)?;
    if args.print_device_key
        && let Some(eidetica) = &config.eidetica
    {
        anyhow::ensure!(
            !instance::is_service_connection(&eidetica.connection),
            "--print-device-key requires a direct owner with eidetica.sync"
        );
    }
    if config.agent_config_dir.is_none() {
        config.agent_config_dir = Some(
            dirs::config_dir()
                .ok_or_else(|| anyhow::anyhow!("no user config directory; set agent_config_dir"))?
                .join("chaz/agents")
                .display()
                .to_string(),
        );
    }
    let bridge_cfg: MatrixBridgeConfig = serde_yaml::from_str(&contents)?;
    bridge_cfg.warn_literal_secret_permissions(&config_path);

    // Warn about unrecognised YAML keys — the known set is the union of
    // Config + MatrixBridgeConfig fields, so the double-parse doesn't
    // produce cross-noise.
    let unknown = chaz_core::config::check_unknown_config_keys(&contents);
    if !unknown.is_empty() {
        warn!(
            config = %config_path.display(),
            count = unknown.len(),
            keys = %unknown.join(", "),
            "Unrecognised config key(s)"
        );
    }

    info!(config = %config_path.display(), label = %bridge_cfg.label, "Starting chaz-matrix");

    // Resolve every login's Matrix state directory before anything else
    // touches disk. An ambiguous or unsafe directory refuses the whole bridge
    // here, having written nothing.
    let state_dirs = if matches!(args.command, Some(Command::Settings(_))) {
        Vec::new()
    } else {
        bridge_cfg.login_state_dirs()?
    };
    for (entry, resolution) in bridge_cfg.logins.iter().zip(&state_dirs) {
        match resolution {
            Resolution::New(path) => {
                info!(login = %entry.login.login_id(), dir = %path.display(), "Matrix login state")
            }
            Resolution::Adopted(path) => info!(
                login = %entry.login.login_id(),
                dir = %path.display(),
                "Matrix login state: using legacy-named directory in place"
            ),
            Resolution::Refused(_) => unreachable!("login_state_dirs refuses as a whole"),
        }
    }

    // The bridge's own state dir: the Matrix client's sync token and session
    // live here, and a direct owner's legacy store is expected at
    // `<state_dir>/eidetica.db`.
    let base = bridge_cfg
        .state_dir
        .clone()
        .or_else(|| config.state_dir.clone())
        .map(PathBuf::from)
        .or_else(|| dirs::state_dir().map(|d| d.join("chaz-matrix")))
        .ok_or_else(|| anyhow::anyhow!("could not determine a state directory"))?;

    if let Some(Command::Settings(settings)) = args.command {
        return run_settings(&config, &bridge_cfg, &base, settings).await;
    }

    // Use the same strict store open and login without applying any sync settings.
    let device_key_sync_configured = args.print_device_key
        && config
            .eidetica
            .as_mut()
            .is_some_and(|settings| settings.sync.take().is_some());

    // Connect through the shared connector. Nothing is created implicitly:
    // missing settings stop here with the exact example for this binary.
    let mut connected = process::connect(&config, process::MATRIX, &base).await?;
    let ownership = connected.capabilities.ownership();
    std::fs::create_dir_all(&base)?;

    if args.print_device_key {
        anyhow::ensure!(
            device_key_sync_configured,
            "--print-device-key requires a direct owner with eidetica.sync"
        );
        println!("{}", connected.instance.id());
        return Ok(());
    }

    // `--print-pubkey` resolves the bridge's identity and stops here.
    if args.print_pubkey {
        let key = match ownership {
            InstanceOwnership::Direct => {
                ensure_bridge_key(&mut connected.user, BRIDGE_KEY_NAME).await?
            }
            InstanceOwnership::Service => {
                service_settings::existing_identity(&connected.user, &bridge_cfg)?
            }
        };
        println!("{key}");
        return Ok(());
    }

    let (bridge_db_id, bridge_key, direct_settings, mut service_creds) = match ownership {
        InstanceOwnership::Direct => {
            let key = ensure_bridge_key(&mut connected.user, BRIDGE_KEY_NAME).await?;
            let (db, _) = match find_bridge_db(&connected.user, &bridge_cfg.label).await {
                Some(found) => found,
                None => create_bridge_db(&mut connected.user, &bridge_cfg.label).await?,
            };
            bridge_cfg.seed_into(&db).await?;
            let unlock = bridge_cfg.resolve_unlock_password()?;
            (
                db.id().to_string(),
                key,
                Some((db, unlock)),
                Vec::new().into_iter(),
            )
        }
        InstanceOwnership::Service => {
            let (id, key, creds) = service_settings::load(&connected.user, &bridge_cfg).await?;
            (id.to_string(), key, None, creds.into_iter())
        }
    };

    // Bring each configured login online. A direct owner ticket-bootstraps
    // Write on its agent DB and publishes where its sync identity is
    // reachable; a service client already holds the agent DB. Logins still
    // pending owner approval are skipped until a re-run.
    let sync_identity = SyncIdentity::of(&connected).await;
    info!(
        pubkey = ?sync_identity.peer_pubkey,
        addresses = ?sync_identity.sync_addresses,
        ownership = ?connected.capabilities.ownership(),
        "Bringing Matrix logins online"
    );
    let identity = BridgeIdentity {
        key: &bridge_key,
        key_name: BRIDGE_KEY_NAME,
    };
    let mut ready: Vec<ReadyLogin> = Vec::new();
    for (entry, resolution) in bridge_cfg.logins.iter().zip(&state_dirs) {
        let preloaded = service_creds.next();
        let spec = LoginSpec {
            login_id: entry.login.login_id().to_string(),
            agent: entry.agent.clone(),
            ticket: entry.ticket.clone(),
        };
        match process::bring_up_login(
            &mut connected,
            process::MATRIX,
            &bridge_db_id,
            &identity,
            &sync_identity,
            &spec,
        )
        .await?
        {
            LoginOutcome::Ready => {
                let creds = if let Some((db, unlock)) = &direct_settings {
                    db.read_credentials(&spec.login_id, unlock)
                        .await?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "no seeded credentials found for login {}",
                                spec.login_id
                            )
                        })?
                } else {
                    preloaded.expect("preloaded credentials for every service login")
                };
                let state_dir = resolution
                    .path()
                    .expect("resolved state directory")
                    .to_path_buf();
                ready.push(ReadyLogin {
                    history: bridge_cfg.matrix_history_serving.clone().filter(|history| {
                        history
                            .binding
                            .matrix_resource()
                            .is_some_and(|r| r.login == spec.login_id)
                    }),
                    spec,
                    creds,
                    state_dir,
                });
            }
            LoginOutcome::Pending(_) => {}
        }
    }
    if bridge_cfg.matrix_history_serving.is_some() {
        anyhow::ensure!(
            connected.capabilities.ownership() == InstanceOwnership::Direct
                && ready.iter().filter(|login| login.history.is_some()).count() == 1,
            "Matrix history serving requires one exact ready login on a direct peer"
        );
    }

    if ready.is_empty() {
        anyhow::bail!(
            "no Matrix logins are ready — none configured, or all are pending owner approval"
        );
    }

    let startup = instance::ServiceStartup::default();
    let mut generation = build_generation(
        &startup,
        &mut config,
        &config_path,
        connected,
        &bridge_key,
        &bridge_db_id,
        &ready,
    )
    .await?;

    match ownership {
        InstanceOwnership::Direct => process::run_direct(generation).await,
        InstanceOwnership::Service => {
            let context = Arc::new(RebuildContext {
                config,
                config_path,
                bridge_key,
                bridge_db_id,
                ready,
            });
            let reconnect_startup = startup.clone();
            instance::supervise_service(
                &mut generation,
                move || {
                    let context = context.clone();
                    let startup = reconnect_startup.clone();
                    async move {
                        let connected = startup.connect(&context.config).await?;
                        let mut config = context.config.clone();
                        build_generation(
                            &startup,
                            &mut config,
                            &context.config_path,
                            connected,
                            &context.bridge_key,
                            &context.bridge_db_id,
                            &context.ready,
                        )
                        .await
                    }
                },
                || startup.shutdown(),
            )
            .await
        }
    }
}

async fn run_settings(
    config: &Config,
    bridge_cfg: &MatrixBridgeConfig,
    base: &Path,
    command: SettingsCommand,
) -> anyhow::Result<()> {
    // Match the shared connector's Unix scheme check without opening a
    // direct backend or starting its configured sync transports.
    if let Some(eidetica) = &config.eidetica {
        anyhow::ensure!(
            instance::is_service_connection(&eidetica.connection),
            "`settings` requires an Eidetica service connection"
        );
    }
    let mut connected = process::connect(config, process::MATRIX, base).await?;
    anyhow::ensure!(
        connected.capabilities.ownership() == InstanceOwnership::Service,
        "`settings` requires an Eidetica service connection"
    );
    match command {
        SettingsCommand::Init => {
            anyhow::ensure!(
                bridge_cfg.matrix_history_serving.is_none(),
                "Matrix history serving requires a direct peer"
            );
            let id = service_settings::initialize(&mut connected.user, bridge_cfg).await?;
            println!("Matrix service settings initialized: {id}");
        }
        SettingsCommand::FinishCreation { full_id, owner_key } => {
            let id = ID::parse(&full_id)?;
            service_settings::finish_creation(&connected.user, &bridge_cfg.label, &id, &owner_key)
                .await?;
            println!("Matrix service settings marker restored: {id}; run `settings init`");
        }
        SettingsCommand::Repair { full_id } => {
            let id = ID::parse(&full_id)?;
            service_settings::repair(&connected.user, &bridge_cfg.label, &id).await?;
            println!("Matrix service settings reference repaired: {id}");
        }
    }
    Ok(())
}

/// Everything a service reconnect needs to rebuild the generation. The
/// credentials were read before the first generation; a rebuild reuses them
/// rather than reopening the bridge DB on the new connection.
struct RebuildContext {
    config: Config,
    config_path: PathBuf,
    bridge_key: PublicKey,
    bridge_db_id: String,
    ready: Vec<ReadyLogin>,
}

/// Open room settings on this generation's connection. Reconnect uses the
/// root selected at startup rather than an old handle or a fresh lookup.
async fn open_generation_settings(user: &AccountSession, root: &str) -> anyhow::Result<BridgeDb> {
    Ok(BridgeDb::from_database(
        user.open_database(&ID::parse(root)?).await?,
    ))
}

/// Assemble the runtime on a connection and start one [`MatrixBridge`] per
/// ready login against it. A service reconnect calls this again on a fresh
/// connection after the previous generation is fully torn down.
async fn build_generation(
    startup: &instance::ServiceStartup,
    config: &mut Config,
    config_path: &Path,
    connected: ConnectedInstance,
    bridge_key: &PublicKey,
    bridge_db_id: &str,
    ready: &[ReadyLogin],
) -> anyhow::Result<BridgeGeneration> {
    let capabilities = connected.capabilities;
    let mut bridge_db = None;
    let generation = startup
        .build(connected.instance.clone(), async {
            bridge_db = Some(open_generation_settings(&connected.user, bridge_db_id).await?);
            // The explicit execution role decides whether this process runs agents;
            // the bridge binary neither assumes nor forces client mode.
            let built = server::build(
                config,
                connected.instance,
                connected.user,
                server::BuildOptions::local(
                    config_path.to_path_buf(),
                    capabilities,
                    Vec::new(),
                    // Long-lived: MCP tools land whenever their servers finish.
                    server::McpReadiness::Deferred,
                ),
            )
            .await?;
            Ok(BridgeGeneration::new(built, Arc::new(Notify::new())))
        })
        .await?;
    let bridge_db = bridge_db.expect("successful build opened the bridge DB");
    startup
        .finish(generation, async |generation: &mut BridgeGeneration| {
            let server = generation.server();
            let secret_store = generation.secret_store();
            let shutdown = generation.shutdown_signal();

            if capabilities.ownership() == InstanceOwnership::Service {
                let identity = BridgeIdentity {
                    key: bridge_key,
                    key_name: BRIDGE_KEY_NAME,
                };
                for login in ready {
                    process::publish_service_login(
                        &server,
                        process::MATRIX,
                        bridge_db_id,
                        &identity,
                        &login.spec,
                    )
                    .await?;
                }
            }

            for login in ready {
                let login_state_dir = login.state_dir.to_string_lossy().into_owned();
                let mut bridge = MatrixBridge::new(
                    login.creds.clone(),
                    login.spec.login_id.clone(),
                    login.spec.agent.clone(),
                    Some(login_state_dir),
                    config.clone(),
                    secret_store.clone(),
                    bridge_db.clone(),
                    shutdown.clone(),
                    generation.outbound_scope(),
                )?;
                if let Some(history) = &login.history {
                    let user = server.registry().user_lock().await;
                    let endpoint =
                        chaz_core::session::fixed_call::FixedCall::open_matrix_fulfiller(
                            &user,
                            history.binding.clone(),
                            bridge_key,
                        )
                        .await?;
                    bridge = bridge.with_history(endpoint, history.journal.clone())?;
                }
                let server = server.clone();
                info!(
                    login = %login.spec.login_id,
                    agent = %login.spec.agent,
                    "Matrix login spawned"
                );
                generation.spawn(async move { bridge.run(server).await });
            }
            Ok(())
        })
        .await
}

/// Resolve the bridge config path: explicit `--config`, else
/// `$XDG_CONFIG_HOME/chaz/matrix-bridge.yaml`.
fn resolve_config_path(explicit: Option<&std::path::Path>) -> anyhow::Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let dir = dirs::config_dir()
        .ok_or_else(|| anyhow::anyhow!("could not determine config directory"))?;
    Ok(dir.join("chaz").join("matrix-bridge.yaml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_commands_require_an_explicit_operation_and_repair_id() {
        let init =
            Args::try_parse_from(["chaz-matrix", "-c", "bridge.yaml", "settings", "init"]).unwrap();
        assert!(matches!(
            init.command,
            Some(Command::Settings(SettingsCommand::Init))
        ));
        let id = ID::from_dagcbor_bytes(b"synthetic-id").to_string();
        let repair = Args::try_parse_from(["chaz-matrix", "settings", "repair", &id]).unwrap();
        assert!(
            matches!(repair.command, Some(Command::Settings(SettingsCommand::Repair { full_id })) if full_id == id)
        );
        assert!(Args::try_parse_from(["chaz-matrix", "settings"]).is_err());
        assert!(Args::try_parse_from(["chaz-matrix", "settings", "repair"]).is_err());
    }

    #[test]
    fn key_maintenance_requires_specific_targets_and_has_no_secret_argv_or_autoapproval() {
        assert!(
            Args::try_parse_from(["chaz-matrix", "keys", "reset", "--account", "@chaz:example"])
                .is_ok()
        );
        for args in [
            vec!["chaz-matrix", "keys", "reset"],
            vec!["chaz-matrix", "keys", "recovery-setup"],
            vec![
                "chaz-matrix",
                "keys",
                "verify",
                "--user",
                "@chaz:example",
                "--device",
                "DEV",
                "--timeout",
                "0",
            ],
            vec![
                "chaz-matrix",
                "keys",
                "reset",
                "--account",
                "@chaz:example",
                "--yes",
            ],
            vec![
                "chaz-matrix",
                "keys",
                "recovery-restore",
                "--key",
                "secret-not-an-accepted-argument",
            ],
        ] {
            assert!(Args::try_parse_from(args).is_err());
        }
    }

    /// Parse a `rooms leave-all` invocation through the real clap wiring,
    /// returning `(execute, reset, retries, delay_ms)` or `None` when clap
    /// rejects it.
    fn parse_leave_all(args: &[&str]) -> Option<(bool, bool, u32, u64)> {
        let argv = ["chaz-matrix", "rooms", "leave-all"]
            .into_iter()
            .chain(args.iter().copied())
            .collect::<Vec<_>>();
        let parsed = Args::try_parse_from(argv).ok()?;
        let Command::Rooms(rooms) = parsed.command? else {
            return None;
        };
        match rooms.command {
            RoomsCommand::LeaveAll(args) => {
                Some((args.execute, args.reset, args.retries, args.delay_ms))
            }
            RoomsCommand::List(_) => None,
        }
    }

    #[test]
    fn room_commands_have_the_requested_shape() {
        let parsed = Args::try_parse_from(["chaz-matrix", "rooms", "list"]).unwrap();
        let Some(Command::Rooms(RoomsArgs {
            command: RoomsCommand::List(_),
        })) = parsed.command
        else {
            panic!("rooms list parsed as the wrong command");
        };

        assert_eq!(parse_leave_all(&[]), Some((false, false, 3, 250)));
        assert_eq!(parse_leave_all(&["--execute"]), Some((true, false, 3, 250)));
        // --reset previews the true reset on its own and combines with
        // --execute; it exists only on leave-all.
        assert_eq!(parse_leave_all(&["--reset"]), Some((false, true, 3, 250)));
        assert_eq!(
            parse_leave_all(&["--execute", "--reset"]),
            Some((true, true, 3, 250))
        );
        assert!(Args::try_parse_from(["chaz-matrix", "rooms"]).is_err());
        assert!(Args::try_parse_from(["chaz-matrix", "rooms", "list", "--execute"]).is_err());
        assert!(Args::try_parse_from(["chaz-matrix", "rooms", "list", "--retries", "3"]).is_err());
        assert!(Args::try_parse_from(["chaz-matrix", "rooms", "list", "--reset"]).is_err());
    }

    #[test]
    fn leave_all_args_reject_zero_and_over_max() {
        assert!(parse_leave_all(&["--retries", "0"]).is_none());
        assert!(parse_leave_all(&["--delay-ms", "0"]).is_none());
        assert!(parse_leave_all(&["--retries", "11"]).is_none());
        assert!(parse_leave_all(&["--delay-ms", "60001"]).is_none());
        assert!(parse_leave_all(&["--retries", "many"]).is_none());
        assert!(parse_leave_all(&["--delay-ms", "soon"]).is_none());
    }

    #[test]
    fn leave_all_args_accept_boundaries_and_defaults() {
        assert_eq!(
            parse_leave_all(&["--retries", "1"]),
            Some((false, false, 1, 250))
        );
        assert_eq!(
            parse_leave_all(&["--retries", "10"]),
            Some((false, false, 10, 250))
        );
        assert_eq!(
            parse_leave_all(&["--delay-ms", "100"]),
            Some((false, false, 3, 100))
        );
        assert_eq!(
            parse_leave_all(&["--delay-ms", "60000"]),
            Some((false, false, 3, 60000))
        );
    }
}
