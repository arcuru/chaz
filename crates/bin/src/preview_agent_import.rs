//! Offline operator preview. The native SQLite opener and login can write
//! bookkeeping, so never use them on the selected source file.

use std::{ffi::OsString, fs, io, path::Path};

use anyhow::{Context, anyhow, ensure};
use chaz_core::{
    agent_db::AgentDb,
    config::{self, Config},
    inference::import_preview::{Selection, observe},
    instance,
};
use eidetica::{Database, Instance, backend::database::Sqlite, database::DatabaseKey, entry::ID};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Full existing Agent DB ID.
    #[arg(long, value_name = "ID")]
    agent_db: String,
    /// Public operator-supplied source label (not authenticated).
    #[arg(long)]
    source_peer: String,
    /// Exact legacy backend name.
    #[arg(long)]
    legacy_backend: String,
    /// Exact wire model name from that backend's model list.
    #[arg(long)]
    wire_model: String,
    /// Public portable backend ID.
    #[arg(long)]
    backend_id: String,
    /// Public portable alias ID.
    #[arg(long)]
    alias_id: String,
    /// Public display label for the alias.
    #[arg(long)]
    alias_label: String,
    /// Public portable candidate ID.
    #[arg(long)]
    candidate_id: String,
}

pub(crate) async fn run(args: &Args, config_path: Option<&Path>) -> anyhow::Result<()> {
    let path = config_path.context("Agent import preview requires an explicit --config")?;
    let agent_root = ID::parse(&args.agent_db)
        .ok()
        .filter(|id| !id.is_empty())
        .context("Invalid Agent DB ID: use a full database ID")?;
    let selection = Selection {
        source_peer: &args.source_peer,
        agent_root: &agent_root,
        legacy_backend: &args.legacy_backend,
        wire_model: &args.wire_model,
        backend_id: &args.backend_id,
        alias_id: &args.alias_id,
        alias_label: &args.alias_label,
        candidate_id: &args.candidate_id,
    };

    let contents =
        fs::read_to_string(path).map_err(|_| anyhow!("Could not read preview configuration"))?;
    let config: Config =
        serde_yaml::from_str(&contents).map_err(|_| anyhow!("Invalid preview configuration"))?;
    config::reject_legacy_agents(&config)
        .map_err(|_| anyhow!("Invalid preview configuration: legacy agents are not supported"))?;
    let (settings, _) = instance::required_settings(&config).map_err(|_| {
        anyhow!("Invalid preview configuration: explicit execution and Eidetica login required")
    })?;
    let source = sqlite_file(&settings.connection)
        .context("Agent import preview requires a direct SQLite file connection")?;

    let mut temp = tempfile::Builder::new();
    temp.prefix("chaz-preview-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.permissions(fs::Permissions::from_mode(0o700));
    }
    let temp = temp
        .tempdir()
        .map_err(|_| anyhow!("Could not prepare private SQLite preview workspace"))?;
    let copy = temp.path().join("preview.db");
    copy_closed_db(source, &copy)?;
    let store = Sqlite::open_with_memory_cache(&copy, Default::default())
        .await
        .map_err(|_| anyhow!("Could not open existing SQLite preview store"))?;
    let instance = Instance::open_backend(Box::new(store))
        .await
        .map_err(|_| anyhow!("Could not open existing SQLite preview store"))?;
    let login_error = |_| anyhow!("Could not open the configured Eidetica login");
    let account = instance
        .login_account(
            &settings.login.username,
            settings
                .login
                .password
                .as_deref()
                .context("Eidetica login password required")?,
        )
        .await
        .map_err(login_error)?;

    // Select only the existing per-database mapping. The handle itself has no
    // key; observe checks the mapped actor at the Agent's verified frontier.
    let denied = || anyhow!("Agent unavailable to the configured Eidetica login");
    let key = account
        .find_key(&agent_root)
        .map_err(|_| denied())?
        .ok_or_else(denied)?;
    let identity = account
        .key_mapping(&key, &agent_root)
        .map_err(|_| denied())?
        .ok_or_else(denied)?;
    let actor = DatabaseKey::with_identity(
        account.get_signing_key(&key).map_err(|_| denied())?,
        identity,
    );
    let agent = AgentDb::from_database(
        Database::open(&instance, &agent_root)
            .await
            .map_err(|_| denied())?,
    );
    let report = match observe(&config, &agent, &actor, &selection).await {
        Ok(report) => report,
        Err(refusal) => anyhow::bail!(
            "Agent import preview refused: {}",
            serde_json::to_string(&refusal)?
        ),
    };
    use io::Write;
    let json = serde_json::to_string_pretty(&report)?;
    writeln!(io::stdout().lock(), "{json}")
        .map_err(|_| anyhow!("Could not write Agent import preview"))?;
    Ok(())
}

/// Accept only plain file paths, not interpreted SQLite URI parameters (an
/// in-memory target, a custom VFS, or a differently encoded filename).
fn sqlite_file(connection: &str) -> Option<&Path> {
    let rest = connection.trim().strip_prefix("sqlite:")?;
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let path = path.strip_prefix("//").unwrap_or(path);
    (!path.is_empty()
        && !path.starts_with(':')
        && !path.starts_with("file:")
        && !path.contains(['%', '#', '\0'])
        && matches!(query, "" | "mode=ro" | "mode=rw" | "mode=rwc"))
    .then(|| Path::new(path))
}

fn copy_closed_db(source: &Path, copy: &Path) -> anyhow::Result<()> {
    let inaccessible = |_| anyhow!("Preview requires an existing, readable SQLite backup file");
    let source = source.canonicalize().map_err(inaccessible)?;
    ensure!(
        source.is_file(),
        "Preview requires an existing, readable SQLite backup file"
    );
    let no_journals = || -> anyhow::Result<()> {
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = OsString::from(source.as_os_str());
            sidecar.push(suffix);
            match fs::symlink_metadata(sidecar) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                _ => anyhow::bail!(
                    "Preview requires a closed, checkpointed SQLite backup without journal sidecars"
                ),
            }
        }
        Ok(())
    };
    no_journals()?;
    let mut source_file = fs::File::open(&source).map_err(inaccessible)?;
    // Do not inherit permissions from a read-only backup. The SQLite driver
    // needs to write to this copy, which is already inside a private directory.
    let mut copy = fs::File::create(copy)
        .map_err(|_| anyhow!("Could not prepare private SQLite preview workspace"))?;
    io::copy(&mut source_file, &mut copy)
        .map_err(|_| anyhow!("Could not copy SQLite backup for preview"))?;
    // The caller supplies a closed backup, but reject journals that appeared
    // during the copy rather than treating the main file alone as authoritative.
    no_journals()
}
