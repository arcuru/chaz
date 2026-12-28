//! A local comparison, not a turn or an alternate route into the Jobs monitor.

use chaz_core::{
    agent_db::{AgentDb, BoundConfigError},
    backends::BackendManager,
    config::Config,
    db_kind::{KIND_AGENT, KIND_SESSION, read_marker_at},
    instance,
    security::approval_display::quarantine,
    session::{Session, try_read_meta_at, workers::is_worker_source},
};
use eidetica::{AccountSession, Database, Snapshot, entry::ID};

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
    let (settings, execution) = instance::required_settings(config)?;
    // Use the configured account/connector but do not enable sync or start a
    // Chaz runtime (including when the normal executor config enables them).
    let mut settings = settings.clone();
    settings.sync = None;
    let connected = instance::connect_with(&settings, execution)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Local inspection unavailable: could not open the configured Eidetica login"
            )
        })?;

    let (session, session_at) = open(&connected.user, &session_id, "Session").await?;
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

    let (agent, agent_at) = open(&connected.user, &agent_id, "Agent").await?;
    let (kind, name) = read_marker_at(&agent, &agent_at)
        .await
        .map_err(|e| read_error("Agent", e.into()))?;
    anyhow::ensure!(
        kind == KIND_AGENT && !name.is_empty(),
        "Agent unavailable: not a named Chaz Agent DB"
    );
    // Session pins are name-keyed. Require an unambiguous binding of the
    // current name to the selected stable ID; never borrow another Agent's pin.
    let mut same_name = meta.agents.iter().filter(|a| a.display_name == name);
    anyhow::ensure!(
        same_name
            .next()
            .is_some_and(|a| a.db_id == agent_id.to_string())
            && same_name.next().is_none(),
        "Comparison unavailable: selected Agent is not unambiguously recorded in the session roster"
    );
    let (accepted, _) = AgentDb::from_database(agent)
        .read_config_bound(&agent_at)
        .await
        .map_err(|error| read_error("Agent", error))?;

    // Neither a missing Agent profile nor missing activation records make a
    // nonlegacy Session safe to interpret using its old model metadata.
    Session::history_at(&session, &session_at)
        .await
        .map_err(|error| match error.downcast::<eidetica::Error>() {
            Ok(native) => read_error("Session", native.into()),
            Err(_) => {
                anyhow::anyhow!("Comparison unavailable: could not verify Session history format")
            }
        })?
        .require_legacy()
        .map_err(|_| {
            anyhow::anyhow!("Comparison unavailable: inspect-model requires legacy session history")
        })?;
    anyhow::ensure!(
        accepted.inference.is_none(),
        "Comparison unavailable: Agent has an inference profile"
    );

    let backends = config.backends.as_deref().unwrap_or_default();
    let default = accepted.model.as_deref();
    let default_source = if default.is_some() {
        "Agent DB"
    } else {
        "backend default"
    };
    let session_pin = meta.resolve_model_for_agent(&name);
    let source = if meta.agent_models.contains_key(&name) {
        "per-agent session override"
    } else if session_pin.is_some() {
        "session pin"
    } else {
        default_source
    };
    let render = |input| match BackendManager::resolve_configured_model(backends, input) {
        Some((backend, model)) if !model.is_empty() => {
            if backends.len() > 1 {
                display(&format!("{}:{model}", backend.get_name()))
            } else {
                display(&model)
            }
        }
        _ => "Unavailable on this peer".into(),
    };
    println!("Agent DB: {agent_id} ({})", display(&name));
    println!("Session DB: {session_id}");
    println!(
        "Agent default model: {} ({default_source})",
        render(default)
    );
    println!(
        "Effective session model: {} ({source})",
        render(session_pin.or(default))
    );
    println!("Jobs: in the TUI, open /jobs (Ctrl+G) and look for these DB IDs where visible.");
    Ok(())
}

fn db_id(raw: &str, label: &str) -> anyhow::Result<ID> {
    ID::parse(raw)
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Invalid {label} DB ID: use a full database ID"))
}

async fn open(user: &AccountSession, id: &ID, label: &str) -> anyhow::Result<(Database, Snapshot)> {
    let db = user
        .open_database(id)
        .await
        .map_err(|error| read_error(label, error.into()))?;
    // Embedded store reads don't enforce access on each read like Unix-service
    // handles do. Check the existing key's current authority, not a roster row.
    if db.instance()?.remote_connection().is_none() {
        db.current_permission()
            .await
            .map_err(|error| read_error(label, error.into()))?;
    }
    let at = db
        .snapshot()
        .await
        .map_err(|error| read_error(label, error.into()))?;
    Ok((db, at))
}

// Reuse the native/remote authorization classification without exposing the
// free-form error (which can include data from the underlying source).
fn read_error(label: &str, error: BoundConfigError) -> anyhow::Error {
    match error {
        BoundConfigError::Unauthorized(_) => anyhow::anyhow!("{label} read denied"),
        _ => anyhow::anyhow!("{label} unavailable to this login"),
    }
}

fn display(value: &str) -> String {
    let safe = quarantine(value);
    format!("{}{}", safe.text, safe.note())
}
