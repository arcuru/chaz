use crate::{
    agent_db::BoundConfigError,
    backends::BackendManager,
    config::{Backend, Config},
    security::approval_display::quarantine,
    session::SessionMeta,
};
use eidetica::{AccountSession, Database, Snapshot, entry::ID};
/// Session pins are name-keyed: a duplicate name is ambiguous even if one ID matches.
pub fn paired(meta: &SessionMeta, name: &str, id: &ID) -> bool {
    let mut same_name = meta.agents.iter().filter(|a| a.display_name == name);
    same_name.next().is_some_and(|a| a.db_id == id.to_string()) && same_name.next().is_none()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelSource {
    AgentDb,
    BackendDefault,
    SessionPin,
    PerAgentOverride,
}

impl ModelSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::AgentDb => "Agent DB",
            Self::BackendDefault => "backend default",
            Self::SessionPin => "session pin",
            Self::PerAgentOverride => "per-agent session override",
        }
    }
}

pub struct ModelSelection<'a> {
    pub source: ModelSource,
    resolved: Option<(&'a Backend, String)>,
}

impl ModelSelection<'_> {
    pub fn available(&self) -> bool {
        self.resolved.is_some()
    }

    pub fn render(&self, qualify: bool) -> String {
        match &self.resolved {
            Some((backend, model)) if qualify => {
                display(&format!("{}:{model}", backend.get_name()))
            }
            Some((_, model)) => display(model),
            None => "Unavailable on this peer".into(),
        }
    }
}

pub struct ModelSources<'a> {
    pub default: ModelSelection<'a>,
    pub effective: ModelSelection<'a>,
}

impl ModelSources<'_> {
    /// Compare the selected backend and wire model, not the source or display label.
    /// Returns `None` if either route is unavailable.
    pub fn resolutions_differ(&self) -> Option<bool> {
        let (default_backend, default_model) = self.default.resolved.as_ref()?;
        let (effective_backend, effective_model) = self.effective.resolved.as_ref()?;
        Some(
            !std::ptr::eq(*default_backend, *effective_backend) || default_model != effective_model,
        )
    }
}

/// Resolve saved settings without constructing a client. Callers must validate
/// the session/Agent pair before passing it; `None` uses the Agent default path.
pub fn model_sources<'a>(
    config: &'a Config,
    default: Option<&str>,
    session: Option<(&SessionMeta, &str)>,
) -> ModelSources<'a> {
    let backends = config.backends.as_deref().unwrap_or_default();
    let default_source = if default.is_some() {
        ModelSource::AgentDb
    } else {
        ModelSource::BackendDefault
    };
    let (source, input) = match session {
        Some((meta, name)) => match meta.resolve_model_for_agent(name) {
            Some(pin) if meta.agent_models.contains_key(name) => {
                (ModelSource::PerAgentOverride, Some(pin))
            }
            Some(pin) => (ModelSource::SessionPin, Some(pin)),
            None => (default_source, default),
        },
        None => (default_source, default),
    };
    let resolve = |source, input| ModelSelection {
        source,
        resolved: BackendManager::resolve_configured_model(backends, input)
            .filter(|(_, model)| !model.is_empty()),
    };
    ModelSources {
        default: resolve(default_source, default),
        effective: resolve(source, input),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadFailure {
    Stale,
    Denied,
    Unavailable,
    Invalid,
}

impl From<BoundConfigError> for ReadFailure {
    fn from(error: BoundConfigError) -> Self {
        match error {
            BoundConfigError::Unauthorized(_) => Self::Denied,
            BoundConfigError::Missing | BoundConfigError::Unavailable(_) => Self::Unavailable,
            BoundConfigError::Unsupported(_)
            | BoundConfigError::InvalidScope(_)
            | BoundConfigError::Integrity(_) => Self::Invalid,
        }
    }
}

impl From<eidetica::Error> for ReadFailure {
    fn from(error: eidetica::Error) -> Self {
        // Use the same native/remote auth classification without retaining its text.
        BoundConfigError::from(error).into()
    }
}

/// Open the selected DB under this account and pin its current frontier.
pub async fn open_local(
    user: &AccountSession,
    id: &ID,
) -> Result<(Database, Snapshot), ReadFailure> {
    if id.is_empty() {
        return Err(ReadFailure::Invalid);
    }
    let db = user.open_database(id).await?;
    // Embedded store reads don't enforce access on each read like Unix-service
    // handles do. Check the existing key's current authority, not a roster row.
    if db.instance()?.remote_connection().is_none() {
        db.current_permission().await?;
    }
    let at = db.snapshot().await?;
    Ok((db, at))
}

fn display(value: &str) -> String {
    let safe = quarantine(value);
    format!("{}{}", safe.text, safe.note())
}
