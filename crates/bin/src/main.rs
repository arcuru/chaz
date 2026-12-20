mod bridge;
mod inspect_agent;
mod inspect_model;

use chaz_core::bridge::Bridge;
use chaz_core::commands::{self, Parsed};
use chaz_core::config::Config;
use chaz_core::{agent, config, instance, server, session};

use clap::Parser;
use std::sync::Arc;
use std::time::Instant;
use std::{fs::File, io::Read, path::PathBuf};
use tracing::{error, info, warn};

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct ChazArgs {
    /// Print the response and exit — non-interactive one-shot. By default
    /// each invocation creates a fresh ephemeral session; pass --session
    /// NAME to reuse one. Without --print, chaz launches the TUI, which
    /// opens on the session hub unless a prompt or --session is given.
    #[arg(short = 'p', long = "print")]
    print: bool,

    /// Path to config file. When unset, falls back to
    /// `$XDG_CONFIG_HOME/chaz/config.yaml` (typically
    /// `~/.config/chaz/config.yaml`).
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Named session to open (find-or-create). With --print the prompt runs
    /// there; otherwise the TUI opens it directly instead of the session hub.
    /// When omitted, --print creates a fresh session per invocation.
    #[arg(long, value_name = "NAME")]
    session: Option<String>,

    /// Initial prompt. With --print, sent as the one-shot message
    /// (required). Without --print, the TUI pre-fills it, unsent, in the
    /// --session conversation or in a newly created one.
    #[arg(required_if_eq("print", "true"))]
    prompt: Option<String>,

    #[command(subcommand)]
    subcommand: Option<Subcommand>,
}

#[derive(clap::Subcommand)]
enum Subcommand {
    /// Aggregate LLM usage and cost across all sessions, then exit.
    /// Reads the user-central session catalog; no bridge is started.
    Usage(UsageArgs),

    /// Run one `/command` non-interactively, print its result, and exit.
    ///
    /// Reaches the same command grammar as the TUI and the Matrix bridge, so
    /// peer administration is scriptable — notably the bridge bring-up
    /// sequence (`/pubkey`, `/agent invite`, `/agent share`, `/sharing
    /// approve`), which otherwise needs a human at a terminal.
    ///
    /// Exits non-zero when the command reports an error. Run it with the
    /// daemon stopped: it opens the same state directory, and two processes
    /// on one backend do not observe each other's writes.
    Cmd(CmdArgs),

    /// Compare one Agent's default and its effective model in an existing session.
    /// Reads local metadata only; does not create a session or run an Agent.
    InspectModel(inspect_model::Args),

    /// Inspect or compare accepted Agents and a recorded assignment, without running a turn.
    /// Shows authorized local metadata only; no prompt, skill, or transcript content.
    InspectAgent(inspect_agent::Args),

    /// Show or explicitly record this login's bookkeeping-root references.
    ///
    /// Without flags, prints the `chaz_group` and `chaz_peer` IDs this login
    /// references. `--group`/`--peer` record an existing database ID for an
    /// absent reference: state from an older Chaz, or a root whose reference
    /// write failed. A present reference is never changed. Run it with no
    /// other Chaz process using this login.
    Roots(RootsArgs),

    /// Run the agent peer with no user interface, until terminated.
    ///
    /// Same runtime as the TUI — sync, schedules, the routine engine, and the
    /// agent loop — minus the terminal. This is the process transport bridges
    /// (`chaz-matrix`, `chaz-discord`) sync against, and the form to run under
    /// systemd, a container, or a test harness, none of which can offer the
    /// TTY the TUI's raw mode requires.
    ///
    /// Logs to stdout. Stops cleanly on Ctrl-C or SIGTERM.
    Daemon,
}

#[derive(clap::Args)]
struct CmdArgs {
    /// The command to run, including its leading `/` — e.g. '/sharing requests'.
    #[arg(value_name = "COMMAND")]
    command: String,

    /// Named session to run the command against (find-or-create). Peer-scoped
    /// commands ignore it; session-scoped ones (`/info`, `/share`) need it to
    /// address anything but a fresh throwaway session.
    #[arg(long, value_name = "NAME")]
    session: Option<String>,
}

#[derive(clap::Args)]
struct RootsArgs {
    /// Existing `chaz_group` database ID to record.
    #[arg(long, value_name = "ID")]
    group: Option<String>,

    /// Existing `chaz_peer` database ID to record for this login.
    #[arg(long, value_name = "ID")]
    peer: Option<String>,
}

#[derive(clap::Args)]
struct UsageArgs {
    /// Emit the rollup as JSON for machine consumption.
    #[arg(long)]
    json: bool,

    /// Only include sessions originating from this bridge (cli, tui,
    /// matrix, spawn, other). Flag name kept as `--gateway` to preserve the
    /// existing CLI contract.
    #[arg(long = "gateway", value_name = "KIND")]
    bridge: Option<String>,

    /// Skip sessions marked closed.
    #[arg(long)]
    active_only: bool,
}

/// Resolve the config path: explicit `--config` wins; otherwise fall back to
/// `$XDG_CONFIG_HOME/chaz/config.yaml` (typically `~/.config/chaz/config.yaml`).
/// Errors with a helpful message when neither is available.
fn resolve_config_path(explicit: Option<&std::path::Path>) -> anyhow::Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let default = dirs::config_dir()
        .map(|d| d.join("chaz").join("config.yaml"))
        .ok_or_else(|| anyhow::anyhow!("could not determine user config directory"))?;
    if default.exists() {
        Ok(default)
    } else {
        anyhow::bail!(
            "no --config provided and no default config at {}\n\
             create that file or pass --config <path>",
            default.display()
        )
    }
}

/// The top-level `--session` selects the TUI or `--print` conversation. A
/// subcommand would silently ignore it (`cmd` has its own flag), so refuse it.
fn validate_session_scope(args: &ChazArgs) -> anyhow::Result<()> {
    if args.session.is_some() && args.subcommand.is_some() {
        anyhow::bail!(
            "--session applies to the TUI and --print; pass `chaz cmd --session NAME` for a command"
        );
    }
    Ok(())
}

/// Say once, at load, which reasoning control each configured model sends.
/// An explicit Chat-only format on a native API refuses to start.
fn log_reasoning_config(config: &Config) -> anyhow::Result<()> {
    let report = config::reasoning_report(config.backends.as_deref().unwrap_or_default());
    for line in &report.sent {
        info!("Reasoning: {line}; provider support is not verified");
    }
    for line in &report.not_sent {
        warn!("Reasoning: {line}");
    }
    if !report.conflicts.is_empty() {
        for line in &report.conflicts {
            error!("Reasoning: {line}");
        }
        anyhow::bail!("invalid reasoning config: {}", report.conflicts.join("; "));
    }
    Ok(())
}

/// Resolve the configured state directory, expanding a leading `~` when set.
/// Falls back to the platform XDG state directory when it is absent.
fn resolve_state_dir(config: &Config) -> Option<PathBuf> {
    config
        .state_dir
        .as_ref()
        .map(|path| agent::expand_home(std::path::Path::new(path)))
        .or_else(|| dirs::state_dir().map(|d| d.join("chaz")))
}

fn default_agent_config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("chaz/agents"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = ChazArgs::parse();
    validate_session_scope(&args)?;

    let config_path = resolve_config_path(args.config.as_deref())?;

    let mut file = File::open(&config_path)?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;

    let parsed = serde_yaml::from_str::<Config>(&contents);
    // Inspection must not initialize the runtime or create managed files.
    // Withhold parser details here: they can quote supplied config values.
    if let Some(sub @ (Subcommand::InspectModel(_) | Subcommand::InspectAgent(_))) =
        &args.subcommand
    {
        let config = parsed.map_err(|_| anyhow::anyhow!("Invalid Chaz configuration"))?;
        config::reject_legacy_agents(&config).map_err(|_| {
            anyhow::anyhow!("Invalid Chaz configuration: legacy agents are not supported")
        })?;
        return match sub {
            Subcommand::InspectModel(inspect) => inspect_model::run(inspect, &config).await,
            Subcommand::InspectAgent(inspect) => inspect_agent::run(inspect, &config).await,
            _ => unreachable!(),
        };
    }
    let mut config = parsed?;
    if config.agent_config_dir.is_none() {
        config.agent_config_dir = Some(
            default_agent_config_dir()
                .ok_or_else(|| anyhow::anyhow!("no user config directory; set agent_config_dir"))?
                .display()
                .to_string(),
        );
    }

    // Validate the connector contract before even creating log/state
    // directories. A missing or mixed migration config must be a read-only
    // failure, not the first mutation of a replacement layout.
    instance::required_settings(&config)?;
    // Agents live in their Agent DBs; a legacy root `agents:` block stops
    // here, read-only, with its migration steps.
    config::reject_legacy_agents(&config)?;

    // Warn about unrecognised YAML keys before proceeding.
    let unknown = config::check_unknown_config_keys(&contents);
    if !unknown.is_empty() {
        warn!(
            config = %config_path.display(),
            count = unknown.len(),
            keys = %unknown.join(", "),
            "Unrecognised config key(s)"
        );
    }

    // Resolve state directory for logs and other Chaz-local files. Eidetica
    // storage is selected only by the explicit connector configuration.
    let state_dir = resolve_state_dir(&config);
    if let Some(dir) = &state_dir {
        std::fs::create_dir_all(dir)?;
    }

    // Subcommand routing. `usage` is a read-only utility: it opens the DB,
    // does its work, and exits without a bridge, scheduler, MCP, or sync.
    // `cmd` needs the fully-wired server, so it falls through and is dispatched
    // as a bridge below.
    let mut cmd_args: Option<CmdArgs> = None;
    let mut daemon_mode = false;
    if let Some(sub) = args.subcommand.take() {
        match sub {
            Subcommand::Daemon => daemon_mode = true,
            Subcommand::Usage(usage_args) => {
                // Bare stderr logging — stdout is reserved for the subcommand's
                // own output (text or JSON) so it stays pipe-friendly.
                let filter = tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
                tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_writer(std::io::stderr)
                    .init();
                return run_usage_subcommand(usage_args, &config).await;
            }
            Subcommand::Roots(roots_args) => {
                let filter = tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
                tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_writer(std::io::stderr)
                    .init();
                return run_roots_subcommand(roots_args, &config).await;
            }
            Subcommand::Cmd(a) => cmd_args = Some(a),
            Subcommand::InspectModel(_) | Subcommand::InspectAgent(_) => {
                unreachable!("handled before runtime startup")
            }
        }
    }

    // Init tracing. Honour RUST_LOG; default to info when unset.
    //
    // - daemon: logs go to stdout, where systemd / docker / a test harness
    //   collect them via their usual mechanisms.
    // - TUI (default): stdout belongs to ratatui, so logs go to a rolling file
    //   (the alt-screen buffer gets corrupted by stray writes).
    // - --print / cmd: stdout is reserved for the model's reply (or the
    //   command's result) so it can be piped / captured cleanly. Logs go to a
    //   rolling file mirroring the TUI path.
    //
    // File-mode rotations: daily, keep the last 7 days. Tail the file in
    // another terminal to follow live.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _file_log_guard = if daemon_mode {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stdout)
            .init();
        None
    } else {
        let log_dir = state_dir.clone().unwrap_or_else(|| PathBuf::from("."));
        let prefix = match (args.print, cmd_args.is_some()) {
            (_, true) => "chaz-cmd",
            (true, _) => "chaz-cli",
            _ => "chaz-tui",
        };
        let appender = tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix(prefix)
            .filename_suffix("log")
            .max_log_files(7)
            .build(&log_dir)?;
        let (non_blocking, guard) = tracing_appender::non_blocking(appender);
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(non_blocking)
            .with_ansi(false)
            .init();
        eprintln!(
            "chaz logs: {}/{}.log (daily, keeps 7 days)",
            log_dir.display(),
            prefix,
        );
        Some(guard)
    };

    info!(
        config = %config_path.display(),
        print = args.print,
        cmd = cmd_args.is_some(),
        daemon = daemon_mode,
        "Starting chaz"
    );
    info!("Config loaded from {}", config_path.display());
    log_reasoning_config(&config)?;

    // Whole-startup wall clock: time from here to the gateway taking over.
    let startup_start = Instant::now();

    // The TUI owns its terminal before connecting or constructing runtime state.
    // One-shot and daemon startup retain their existing synchronous path.
    if !daemon_mode && cmd_args.is_none() && !args.print {
        return bridge::tui::TuiBridge::start(
            config,
            config_path,
            args.session,
            args.prompt,
            startup_start,
        )
        .await;
    }

    let t = Instant::now();
    let connected = instance::connect(&config).await?;
    let capabilities = connected.capabilities;
    info!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "eidetica opened"
    );

    if let Some(command) = cmd_args
        .as_ref()
        .and_then(|args| match commands::parse(&args.command) {
            Parsed::Command(command) if commands::is_session_independent(&command) => Some(command),
            _ => None,
        })
    {
        // Session listing reads only the catalog; it needs no runtime agents.
        let agents = std::sync::Arc::new(agent::AgentRegistry::default());
        let registry =
            session::SessionRegistry::new(connected.instance, connected.user, agents).await?;
        return bridge::cmd::CommandBridge::run_session_independent(command, &registry).await;
    }

    // In non-interactive --print mode there is no approval UI; pass the
    // configured (or default) CLI auto-approved tools so shell/write_file work
    // in the one-shot loop. Long-lived modes leave the set empty (interactive
    // approval governs).
    let extra_auto_approved_tools = if args.print {
        config
            .cli
            .as_ref()
            .map(|c| c.auto_approved_tools.clone())
            .unwrap_or_else(config::default_cli_auto_approved)
    } else {
        Vec::new()
    };

    // Assemble the fully-wired server. The explicit role is the authority
    // ceiling; one-shot command mode further suppresses all execution work.
    let t = Instant::now();
    let build_options = if cmd_args.is_some() || args.print {
        let mut options = server::BuildOptions::local_oneshot(
            config_path.clone(),
            capabilities,
            args.print,
            extra_auto_approved_tools,
            if args.print {
                server::McpReadiness::AwaitReady
            } else {
                server::McpReadiness::Deferred
            },
        );
        options.targeted_session = args
            .session
            .clone()
            .or_else(|| cmd_args.as_ref().and_then(|args| args.session.clone()))
            .or(options.targeted_session);
        options
    } else {
        server::BuildOptions::local(
            config_path.clone(),
            capabilities,
            extra_auto_approved_tools,
            server::McpReadiness::Deferred,
        )
    };
    let mut built = Some(
        server::build(
            &mut config,
            connected.instance,
            connected.user,
            build_options,
        )
        .await?,
    );
    let server = built.as_ref().unwrap().server.clone();
    let secret_store = built.as_ref().unwrap().secret_store.clone();
    info!(
        build_ms = t.elapsed().as_millis() as u64,
        time_to_gateway_ms = startup_start.elapsed().as_millis() as u64,
        "Server built; handing off to gateway"
    );

    // Bridge dispatch.
    //
    // - `cmd`     : one-shot slash command
    // - `--print` : one-shot CLI
    // - default   : TUI
    //
    // Transport bridges (Matrix, Discord) are their own standalone peer
    // binaries (`chaz-matrix`, `chaz-discord`) — this process no longer spawns
    // any in-process.
    let mode = match (args.print, cmd_args.is_some(), daemon_mode) {
        (_, _, true) => "daemon",
        (_, true, _) => "cmd",
        (true, ..) => "cli",
        _ => "tui",
    };
    info!(mode, "Starting bridge");

    let result = if daemon_mode {
        // No bridge: the server is already running sync, schedules, the
        // routine engine, and the agent loop. Hold the process open so that
        // work continues, then explicitly settle the owned runtime below.
        info!("chaz daemon ready; waiting for shutdown signal");
        if capabilities.ownership() == instance::InstanceOwnership::Service {
            supervise_daemon_service(config.clone(), config_path.clone(), built.take().unwrap())
                .await?;
            return Ok(());
        }
        let _ = instance::wait_for_shutdown().await;
        info!("Shutdown signal received; stopping");
        Ok(())
    } else if let Some(a) = cmd_args {
        let bridge = bridge::cmd::CommandBridge::new(config, secret_store, a.command, a.session);
        bridge.run(server).await
    } else if args.print {
        // One-shot: no background bridges; MCP cleanup still runs below.
        let prompt = args.prompt.clone().expect("--print requires PROMPT");
        let bridge = bridge::cli::CliBridge::new(config, secret_store, prompt, args.session);
        bridge.run(server).await
    } else {
        unreachable!("interactive startup is owned by the TUI")
    };

    // Propagate rather than swallow: the exit code is the only signal a calling
    // script gets, and a bridge that failed did not do the work it was asked to.
    if let Err(e) = &result {
        error!("Bridge error: {e}");
    }
    if let Some(built) = built {
        built.shutdown().await;
    }
    result
}

async fn supervise_daemon_service(
    config: Config,
    config_path: PathBuf,
    mut built: server::BuiltServer,
) -> anyhow::Result<()> {
    let config = Arc::new(config);
    instance::supervise_service(
        &mut built,
        move || {
            let config = config.clone();
            let config_path = config_path.clone();
            async move {
                let connected = instance::connect(&config).await?;
                // A rebuild applies the same first-boot reconcile to a fresh
                // copy of the parsed configuration; nothing here mutates the
                // file or the previous generation's view of it.
                let mut config = (*config).clone();
                let replacement = server::build(
                    &mut config,
                    connected.instance,
                    connected.user,
                    server::BuildOptions::local(
                        config_path,
                        connected.capabilities,
                        Vec::new(),
                        server::McpReadiness::Deferred,
                    ),
                )
                .await?;
                Ok(replacement)
            }
        },
        instance::wait_for_shutdown,
    )
    .await
}

/// Show or explicitly record bookkeeping-root IDs without starting the runtime.
async fn run_roots_subcommand(args: RootsArgs, config: &Config) -> anyhow::Result<()> {
    use session::roots::{self, RootKind};
    let requested = [(RootKind::Group, args.group), (RootKind::Peer, args.peer)]
        .into_iter()
        .filter_map(|(kind, id)| id.map(|id| (kind, id)))
        .map(|(kind, id)| {
            eidetica::entry::ID::parse(&id)
                .map(|id| (kind, id))
                .map_err(|e| anyhow::anyhow!("invalid {} ID `{id}`: {e}", kind.flag()))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let connected = instance::connect(config).await?;
    let user = &connected.user;
    for (kind, id) in &requested {
        roots::record(user, *kind, id).await?;
    }
    for kind in [RootKind::Group, RootKind::Peer] {
        let reference = format!(
            "{}.{}",
            roots::REFERENCE_NAMESPACE,
            kind.reference_name(user)
        );
        match roots::referenced(user, kind).await? {
            Some(id) => println!("{kind}  {id}  ({reference})"),
            None => println!("{kind}  not initialized  ({reference})"),
        }
    }
    Ok(())
}

/// Aggregate deduplicated call evidence and legacy summaries from the session
/// catalog, then print the rollup without bridge, sync or scheduler setup.
async fn run_usage_subcommand(args: UsageArgs, config: &Config) -> anyhow::Result<()> {
    let bridge_filter = match args.bridge.as_deref() {
        Some(s) => Some(session::BridgeKind::from_filter_str(s).ok_or_else(|| {
            anyhow::anyhow!(
                "Unknown --gateway value '{s}' (expected: cli, tui, matrix, spawn, other)"
            )
        })?),
        None => None,
    };

    let connected = instance::connect(config).await?;

    // Usage reads the session catalog and never initializes roots or runtime agents.
    let agent_registry = std::sync::Arc::new(agent::AgentRegistry::default());
    let registry = session::SessionRegistry::open(
        connected.instance,
        connected.user,
        agent_registry,
        session::roots::RootSetup::RequireExisting,
    )
    .await?;

    let filter = session::usage::UsageFilter {
        since: None,
        bridge: bridge_filter,
        active_only: args.active_only,
    };
    let rollup = session::usage::collect_usage(&registry, &filter).await?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&rollup)?);
    } else {
        print!("{}", session::usage::render_text(&rollup));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ChazArgs, log_reasoning_config, resolve_config_path, resolve_state_dir,
        validate_session_scope,
    };
    use chaz_core::config::Config;
    use clap::Parser;
    use std::path::PathBuf;

    #[test]
    fn explicit_chat_reasoning_format_on_native_api_refuses_startup() {
        let config = |yaml: &str| serde_yaml::from_str::<Config>(yaml).unwrap();
        // Unsent Anthropic effort only warns; a valid Chat format is accepted.
        log_reasoning_config(&config(
            "backends: [{type: anthropic, models: [{name: c, reasoning: {effort: low}}]}, \
             {type: openaicompatible, name: p, models: [{name: m, reasoning: {effort: low, format: openai}}]}]",
        ))
        .unwrap();
        let error = log_reasoning_config(&config(
            "backends: [{type: openaicompatible, models: [{name: m, api: responses, reasoning: {effort: low, format: openai}}]}]",
        ))
        .unwrap_err()
        .to_string();
        assert!(error.starts_with("invalid reasoning config:"), "{error}");
        assert!(error.contains("API is 'responses'"), "{error}");
    }

    #[test]
    fn session_flag_reaches_interactive_and_print_but_not_subcommands() {
        let parse = |argv: &[&str]| ChazArgs::try_parse_from(argv).unwrap();
        let tui = parse(&["chaz", "--session", "work"]);
        assert_eq!(tui.session.as_deref(), Some("work"));
        assert!(!tui.print && tui.prompt.is_none());
        validate_session_scope(&tui).unwrap();

        let prefilled = parse(&["chaz", "--session", "work", "draft"]);
        assert_eq!(prefilled.prompt.as_deref(), Some("draft"));
        validate_session_scope(&prefilled).unwrap();

        let print = parse(&["chaz", "-p", "--session", "work", "hi"]);
        assert!(print.print);
        validate_session_scope(&print).unwrap();
        assert!(
            ChazArgs::try_parse_from(["chaz", "-p"]).is_err(),
            "--print needs PROMPT"
        );

        let cmd = parse(&["chaz", "--session", "work", "cmd", "/info"]);
        assert!(validate_session_scope(&cmd).is_err());
        validate_session_scope(&parse(&["chaz", "cmd", "/info", "--session", "work"])).unwrap();
    }

    #[test]
    fn explicit_config_arg_wins() {
        let p = PathBuf::from("/tmp/whatever.yaml");
        let resolved = resolve_config_path(Some(&p)).unwrap();
        assert_eq!(resolved, p);
    }

    #[test]
    fn missing_default_errors_with_path_hint() {
        // Point XDG_CONFIG_HOME at a tmp dir with no chaz/config.yaml so the
        // fallback misses and we get the structured error.
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: single-threaded test process; `dirs::config_dir` reads
        // XDG_CONFIG_HOME without caching.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", tmp.path()) };
        let err = resolve_config_path(None).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("config.yaml") && msg.contains("--config"),
            "unhelpful error: {msg}"
        );
        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
    }

    #[test]
    fn resolve_state_dir_expands_tilde_and_preserves_other_paths() {
        let home = dirs::home_dir().expect("home dir in test env");
        let config = Config {
            state_dir: Some("~/.local/state/chaz".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_state_dir(&config),
            Some(home.join(".local/state/chaz"))
        );

        let config = Config {
            state_dir: Some("relative/state".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_state_dir(&config),
            Some(PathBuf::from("relative/state"))
        );

        let config = Config::default();
        assert_eq!(
            resolve_state_dir(&config),
            dirs::state_dir().map(|dir| dir.join("chaz"))
        );
    }

    #[test]
    fn invalid_connector_config_is_rejected_before_state_directory_creation() {
        let state = tempfile::tempdir().unwrap().path().join("must-not-exist");
        let config = Config {
            state_dir: Some(state.display().to_string()),
            ..Default::default()
        };
        assert!(chaz_core::instance::required_settings(&config).is_err());
        assert!(!state.exists());
    }
}
