//! Local, metadata-only inspection. No registry construction, runtime or observer.
//! Only validated database roots and verified Role digests cross as strings.
mod assignment;
mod model;
pub mod resources;

use crate::{
    agent_db::{AgentDb, AgentDbConfig},
    agent_folder::{AgentFolders, DraftStatus},
    config::Config,
    db_kind::{KIND_AGENT, read_marker_at},
    grants::Grants,
    role_db::{RoleBinding, RoleDb, RolePin},
};
pub use assignment::{Assignment, RecordedCeiling, SessionReport, SessionSettings, Target};
use eidetica::{AccountSession, entry::ID};
pub use model::{ModelSource, ReadFailure, model_sources, open_local, paired};

type Read<T> = Result<T, ReadFailure>;

fn record_error(error: anyhow::Error) -> ReadFailure {
    match error.downcast::<eidetica::Error>() {
        Ok(native) => native.into(),
        Err(_) => ReadFailure::Invalid,
    }
}

fn root(raw: &str) -> Read<ID> {
    ID::parse(raw)
        .ok()
        .filter(|id| !id.is_empty() && id.to_string() == raw)
        .ok_or(ReadFailure::Invalid)
}

#[derive(Debug)]
pub struct Report {
    pub primary: Read<Individual>,
    pub comparison: Option<Read<Individual>>,
}

#[derive(Debug)]
pub struct Individual {
    pub agent_id: ID,
    pub common: Option<Read<Adoption>>,
    pub individual: Addendum,
    pub draft: DraftStatus,
    pub default_model: Model,
    /// None means no explicit tool list, not zero tools.
    pub configured_tools: Option<usize>,
    pub profile_configured: bool,
    pub per_tool_grants: usize,
    pub ceiling: Ceiling,
    pub resources: resources::Resources,
    /// Only supplied for the primary Agent. Failure never replaces its defaults.
    pub session: Option<Read<SessionReport>>,
}

#[derive(Debug)]
pub struct Addendum {
    pub inline: bool,
    pub files: usize,
    pub bundled: bool,
}

#[derive(Debug)]
pub struct Model {
    pub source: ModelSource,
    pub resolved: bool,
}

impl From<&model::ModelSelection<'_>> for Model {
    fn from(value: &model::ModelSelection<'_>) -> Self {
        Self {
            source: value.source,
            resolved: value.available(),
        }
    }
}

/// Allowlist sizes, not actual tool availability. None means unrestricted at
/// this layer. No tool name, path, prefix, host or endpoint is returned.
#[derive(Debug, PartialEq, Eq)]
pub struct Ceiling {
    pub shell: Option<usize>,
    pub shell_denials: usize,
    pub network: Option<usize>,
    pub private_network: Option<bool>,
    pub file_read: Option<usize>,
    pub file_write: Option<usize>,
}

impl From<&Grants> for Ceiling {
    fn from(g: &Grants) -> Self {
        Self {
            shell: g
                .shell
                .as_ref()
                .and_then(|s| s.allow.entries())
                .map(<[_]>::len),
            shell_denials: g.shell.as_ref().map_or(0, |s| s.deny.len()),
            network: g
                .network
                .as_ref()
                .and_then(|n| n.endpoints.entries())
                .map(<[_]>::len),
            private_network: g.network.as_ref().map(|n| n.allow_private),
            file_read: g
                .fs
                .as_ref()
                .and_then(|f| f.allow_read.entries())
                .map(<[_]>::len),
            file_write: g
                .fs
                .as_ref()
                .and_then(|f| f.allow_write.entries())
                .map(<[_]>::len),
        }
    }
}

#[derive(Debug)]
pub struct Adoption {
    pub role: Revision,
    pub routing: bool,
    pub local: Read<Membership>,
}

#[derive(Debug)]
pub struct Revision {
    pub role_id: ID,
    pub selected: String,
    pub current: String,
    pub retired: bool,
}

async fn revision(user: &AccountSession, pin: &RolePin) -> Read<Revision> {
    let (role_id, key) = pin.identity().map_err(record_error)?;
    // Role history asks native current_permission, which cannot resolve
    // delegated service identities. Do not try another mapped key.
    if matches!(
        user.key_mapping(&key, &role_id)?,
        Some(eidetica::auth::SigKey::Delegation { .. })
    ) {
        return Err(ReadFailure::Unavailable);
    }
    let role = RoleDb::open(user, &role_id, &key)
        .await
        .map_err(record_error)?;
    let verified = role.read(Some(&pin.revision)).await.map_err(record_error)?;
    Ok(Revision {
        role_id,
        selected: verified.revision,
        current: verified.current,
        retired: verified.retired,
    })
}

#[derive(Debug, Default)]
pub struct Membership {
    /// Only locally readable accepted bindings, never a dispatch order.
    pub members: Vec<ID>,
    pub incomplete: bool,
}

async fn membership(user: &AccountSession, role: &ID) -> Read<Membership> {
    const LIMIT: usize = 64;
    let mut tracked = user.databases().await?;
    tracked.sort_by_key(|row| row.database_id.to_string());
    let mut result = Membership {
        incomplete: tracked.len() > LIMIT,
        ..Default::default()
    };
    for row in tracked.into_iter().take(LIMIT) {
        let id = row.database_id;
        let check = async {
            let (db, at) = open_local(user, &id).await?;
            let (kind, name) = read_marker_at(&db, &at).await?;
            if kind != KIND_AGENT {
                return Ok(false);
            }
            if name.is_empty() {
                return Err(ReadFailure::Invalid);
            }
            let (cfg, _) = AgentDb::from_database(db).read_config_bound(&at).await?;
            let Some(binding) = cfg
                .role_binding
                .filter(|b| b.pin().role_id == role.to_string())
            else {
                return Ok(false);
            };
            // A matching ID alone doesn't prove access with this binding's reader.
            revision(user, binding.pin()).await?;
            Ok(true)
        };
        match check.await {
            Ok(true) => result.members.push(id),
            Ok(false) => (),
            Err(_) => result.incomplete = true,
        }
    }
    Ok(result)
}

async fn adoption(user: &AccountSession, binding: &RoleBinding) -> Read<Adoption> {
    let RoleBinding::V1 { pin, routing } = binding;
    let role = revision(user, pin).await?;
    let local = membership(user, &role.role_id).await;
    Ok(Adoption {
        role,
        routing: *routing,
        local,
    })
}

struct Inspector<'a> {
    user: &'a AccountSession,
    config: &'a Config,
    folders: Option<&'a AgentFolders>,
}

impl Inspector<'_> {
    async fn individual(&self, raw: &str, session: Option<&str>) -> Read<Individual> {
        let agent_id = root(raw)?;
        let (db, at) = open_local(self.user, &agent_id).await?;
        let (kind, name) = read_marker_at(&db, &at).await?;
        if kind != KIND_AGENT || name.trim().is_empty() {
            return Err(ReadFailure::Invalid);
        }
        let agent = AgentDb::from_database(db);
        let (cfg, _) = agent.read_config_bound(&at).await?;
        let common = match &cfg.role_binding {
            Some(binding) => Some(Box::pin(adoption(self.user, binding)).await),
            None => None,
        };
        let session = match session {
            Some(id) => Some(Box::pin(self.session(id, &agent_id, &name, &cfg)).await),
            None => None,
        };
        let draft = self.folders.map_or(DraftStatus::Unknown, |folders| {
            folders.draft_status(&name, raw, &cfg)
        });
        let resources =
            Box::pin(resources::resources(self.user, agent.database(), &at, &cfg)).await;
        let models = model_sources(self.config, cfg.model.as_deref(), None);
        Ok(Individual {
            agent_id,
            common,
            draft,
            resources,
            session,
            individual: Addendum {
                inline: !cfg.system_prompt.is_empty(),
                files: cfg.system_prompt_files.len(),
                bundled: cfg.prompt_sources.is_some(),
            },
            default_model: (&models.default).into(),
            configured_tools: cfg.tools.as_ref().map(Vec::len),
            profile_configured: cfg.tool_profile.is_some(),
            per_tool_grants: cfg.grants.len(),
            ceiling: (&cfg.capabilities).into(),
        })
    }
}

/// Inspect existing local roots with the supplied login, without enabling sync.
/// Reads are independent, not an atomic snapshot across databases. `folders`
/// must be the trusted local projection root, never a path supplied by a DB.
pub async fn inspect_agents(
    user: &AccountSession,
    config: &Config,
    folders: Option<&AgentFolders>,
    primary: &str,
    comparison: Option<&str>,
    session: Option<&str>,
) -> Report {
    let inspector = Inspector {
        user,
        config,
        folders,
    };
    let primary = Box::pin(inspector.individual(primary, session)).await;
    let comparison = match comparison {
        Some(id) => Some(Box::pin(inspector.individual(id, None)).await),
        None => None,
    };
    Report {
        primary,
        comparison,
    }
}
