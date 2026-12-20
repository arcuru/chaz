//! A local comparison, not a turn or an alternate route into the Jobs monitor.

use chaz_core::{
    agent_db::AgentDb,
    config::Config,
    db_kind::{KIND_AGENT, KIND_SESSION, read_marker_at},
    inspection::{ReadFailure, model_sources, open_local, paired},
    instance,
    security::approval_display::quarantine,
    session::{try_read_meta_at, workers::is_worker_source},
};
use eidetica::entry::ID;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Full Agent DB ID (from `chaz cmd '/agent hosted'`).
    #[arg(long, value_name = "ID")]
    agent_db: String,
    /// Full existing session DB ID (from `chaz cmd '/sessions'`).
    #[arg(long, value_name = "ID")]
    session_db: String,
}

pub(crate) async fn run(args: &Args, config: &Config) -> anyhow::Result<()> {
    let agent_id = db_id(&args.agent_db, "Agent")?;
    let session_id = db_id(&args.session_db, "Session")?;
    let connected = connect(config).await?;

    let (session, session_at) = open_local(&connected.user, &session_id)
        .await
        .map_err(|failure| read_error("Session", failure))?;
    let (kind, source) = read_marker_at(&session, &session_at)
        .await
        .map_err(|e| read_error("Session", e.into()))?;
    anyhow::ensure!(
        kind == KIND_SESSION,
        "Session unavailable: not a Chaz session DB"
    );
    anyhow::ensure!(
        !is_worker_source(Some(&source)),
        "Comparison unavailable: Worker invocation models are not ordinary Agent session settings"
    );
    let meta = try_read_meta_at(&session, &session_at)
        .await
        .map_err(|error| match error.downcast::<eidetica::Error>() {
            Ok(native) => read_error("Session", native.into()),
            Err(_) => anyhow::anyhow!("Session unavailable: invalid metadata"),
        })?;

    let (agent, agent_at) = open_local(&connected.user, &agent_id)
        .await
        .map_err(|failure| read_error("Agent", failure))?;
    let (kind, name) = read_marker_at(&agent, &agent_at)
        .await
        .map_err(|e| read_error("Agent", e.into()))?;
    anyhow::ensure!(
        kind == KIND_AGENT && !name.is_empty(),
        "Agent unavailable: not a named Chaz Agent DB"
    );
    anyhow::ensure!(
        paired(&meta, &name, &agent_id),
        "Comparison unavailable: selected Agent is not unambiguously recorded in the session roster"
    );
    let (accepted, _) = AgentDb::from_database(agent)
        .read_config_bound(&agent_at)
        .await
        .map_err(|error| read_error("Agent", error.into()))?;

    let models = model_sources(config, accepted.model.as_deref(), Some((&meta, &name)));
    let qualify = config.backends.as_ref().is_some_and(|b| b.len() > 1);
    println!("Agent DB: {agent_id} ({})", display(&name));
    println!("Session DB: {session_id}");
    println!(
        "Agent default model: {} ({})",
        models.default.render(qualify),
        models.default.source.label()
    );
    println!(
        "Effective session model: {} ({})",
        models.effective.render(qualify),
        models.effective.source.label()
    );
    println!("{JOBS_HINT}");
    Ok(())
}

pub(crate) const JOBS_HINT: &str =
    "Jobs: in the TUI, open /jobs (Ctrl+G) and look for these DB IDs where visible.";

pub(crate) async fn connect(config: &Config) -> anyhow::Result<instance::ConnectedInstance> {
    let (settings, execution) = instance::required_settings(config)?;
    // Use the configured account/connector but do not enable sync or start a
    // Chaz runtime (including when the normal executor config enables them).
    let mut settings = settings.clone();
    settings.sync = None;
    instance::connect_with(&settings, execution)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Local inspection unavailable: could not open the configured Eidetica login"
            )
        })
}

fn db_id(raw: &str, label: &str) -> anyhow::Result<ID> {
    ID::parse(raw)
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Invalid {label} DB ID: use a full database ID"))
}

fn read_error(label: &str, failure: ReadFailure) -> anyhow::Error {
    match failure {
        ReadFailure::Denied => anyhow::anyhow!("{label} read denied"),
        ReadFailure::Unavailable | ReadFailure::Invalid | ReadFailure::Stale => {
            anyhow::anyhow!("{label} unavailable to this login")
        }
    }
}

fn display(value: &str) -> String {
    let safe = quarantine(value);
    format!("{}{}", safe.text, safe.note())
}
