//! Operator-only configuration transactions and portable folder lifecycle.

use super::SpawnContext;
use super::{ProcessingCommand, Server};
use crate::agent::Agent;
use crate::agent_db::{AgentDb, AgentDbConfig};
use crate::agent_folder::AgentFolders;
use crate::hosted_index::DbEntry;
use crate::role_db::{RoleBinding, RoleDb, RolePin, RoleRevision};
use anyhow::{Context, ensure};
use eidetica::entry::ID;
use futures::FutureExt;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

/// How long a turn for an unmigrated agent waits on its migration before the
/// hold is reported. A notice only: the wait itself continues.
const MIGRATION_HOLD_NOTICE: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug, Default)]
pub struct AgentConfigOutcome {
    pub changed: bool,
    pub flattened: bool,
    /// A DB commit can succeed while its outward projection fails. Returning
    /// that separately prevents callers from claiming the active state rolled
    /// back or suggesting a stale-file reload as recovery.
    pub projection_error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProjectionMode {
    Changed,
    Force,
    Import,
    BindingChange,
}

enum BindingChange {
    Adopt(RolePin),
    Routing(bool),
    Unbind,
}

impl Server {
    /// Bind or explicitly adopt an exact revision. Switching Roles resets consent.
    pub async fn bind_role(
        &self,
        agent_id: &ID,
        role_id: &ID,
        revision: &str,
        reader_key: &eidetica::PublicKey,
    ) -> anyhow::Result<AgentConfigOutcome> {
        let pin = RolePin {
            role_id: role_id.to_string(),
            revision: revision.into(),
            reader_key: reader_key.to_string(),
        };
        self.edit_config(
            agent_id,
            false,
            false,
            Some(BindingChange::Adopt(pin)),
            |_| Ok(()),
        )
        .await
    }

    /// Record consent only; direct dispatch never routes by Role.
    pub async fn set_role_routing(
        &self,
        agent_id: &ID,
        enabled: bool,
    ) -> anyhow::Result<AgentConfigOutcome> {
        self.edit_config(
            agent_id,
            false,
            false,
            Some(BindingChange::Routing(enabled)),
            |_| Ok(()),
        )
        .await
    }

    pub async fn unbind_role(&self, agent_id: &ID) -> anyhow::Result<AgentConfigOutcome> {
        self.edit_config(agent_id, false, false, Some(BindingChange::Unbind), |_| {
            Ok(())
        })
        .await
    }

    pub fn set_agent_config_root(&self, root: PathBuf) {
        *self.agent_config_root.write().expect("agent root lock") = Some(root.clone());
        *self.agent_folders.write().expect("agent folders lock") =
            Some(Arc::new(AgentFolders::new(root)));
    }

    pub fn agent_folders(&self) -> Option<Arc<AgentFolders>> {
        self.agent_folders
            .read()
            .expect("agent folders lock")
            .clone()
    }

    /// Resolve operator folder references without using the name-only routing
    /// winner. Full IDs take precedence over display names.
    pub(crate) fn resolve_agent_folder_ref(&self, reference: &str) -> anyhow::Result<DbEntry> {
        if let Ok(id) = ID::parse(reference)
            && !id.is_empty()
        {
            return self.config_entry(&id);
        }
        self.resolve_agent_folder_name(reference)
    }

    /// Resolve a display name (for example, the name on a Peer Settings row).
    pub fn resolve_agent_folder_name(&self, name: &str) -> anyhow::Result<DbEntry> {
        let mut matches = self.agent_index.entries_named(name).into_iter();
        let entry = matches
            .next()
            .with_context(|| format!("No hosted agent matches '{name}' (see /agent hosted)"))?;
        ensure!(
            matches.next().is_none(),
            "Agent name '{name}' is ambiguous; use an Agent DB ID from /agent hosted"
        );
        Ok(entry)
    }

    /// Cached presentation only: drawing the TUI must not read the filesystem.
    pub fn agent_folder_status(&self, db_id: &ID) -> String {
        let Some(entry) = self.agent_index.find_by_id(db_id) else {
            return "agent DB is not hosted on this peer".into();
        };
        if let Some((name, status)) = self
            .agent_folder_statuses
            .read()
            .expect("folder status lock")
            .get(db_id)
            && *name == entry.display_name
        {
            return status.clone();
        }
        match self.agent_folders() {
            Some(folders) => format!(
                "{} (not initialized; /agent project {db_id})",
                folders
                    .folder(&entry.display_name, &db_id.to_string())
                    .display()
            ),
            None => "agent folder interface not configured on this peer".into(),
        }
    }

    fn record_folder_status(&self, entry: &DbEntry, error: Option<&str>) {
        if let Some(folders) = self.agent_folders() {
            let id = entry.db_id.to_string();
            let name = &entry.display_name;
            let status = match error {
                Some(error) => format!(
                    "{} (projection/migration blocked: {error}; retry /agent project {id})",
                    folders.folder(name, &id).display()
                ),
                None => folders.status(name, &id),
            };
            self.set_folder_status(entry, status);
        }
    }

    /// A configured folder peer must not run a guessed legacy prompt when
    /// migration reported missing saved content. Without folders, a hosted
    /// definition still has to be readable: it might contain a Role binding.
    pub(super) async fn agent_for_execution(&self, agent: Agent) -> anyhow::Result<Agent> {
        let Some((entry, db, mut cfg)) = self.execution_config(&agent.name).await? else {
            return Ok(agent);
        };
        if cfg.prompt_sources.is_none() && self.agent_folders().is_some() {
            cfg = self.migrate_for_execution(&entry, &db).await?;
        }
        self.execution_agent(&entry, &cfg, None).await
    }

    async fn execution_config(
        &self,
        agent_name: &str,
    ) -> anyhow::Result<Option<(DbEntry, AgentDb, AgentDbConfig)>> {
        let Some(entry) = self.agent_index.find_by_name(agent_name) else {
            ensure!(
                self.agent_folders().is_none(),
                "no hosted agent with that name"
            );
            return Ok(None);
        };
        let db = self.config_db(&entry).await?;
        let cfg = db.read_config().await?;
        Ok(Some((entry, db, cfg)))
    }

    pub(super) async fn read_role(&self, pin: &RolePin) -> anyhow::Result<RoleRevision> {
        let (root, key) = pin.identity()?;
        let role = {
            let account = self.registry.user_lock().await;
            Box::pin(RoleDb::open(&account, &root, &key)).await?
        };
        Box::pin(role.read(Some(&pin.revision))).await
    }

    pub(super) async fn execution_agent(
        &self,
        entry: &DbEntry,
        cfg: &AgentDbConfig,
        spawn: Option<&SpawnContext>,
    ) -> anyhow::Result<Agent> {
        let mut rebuilt = self.agents.build_from_db_config(&entry.display_name, cfg);
        rebuilt.system_prompt = self.resolve_db_prompt(cfg).await;
        let pin = match spawn {
            Some(SpawnContext {
                job_authority: Some(job),
                worker_prompt,
                worker_role_suffix,
                ..
            }) => {
                ensure!(
                    worker_prompt.is_none()
                        && worker_role_suffix.is_none()
                        && job.definition.target == entry.display_name
                        && job.definition.executor_pubkey == entry.pubkey.to_string()
                        && job
                            .pin
                            .as_ref()
                            .is_none_or(|pin| pin.agent_id == entry.db_id.to_string()),
                    "accepted job identity differs"
                );
                // Historical v1 jobs were accepted without a Role, even if the
                // Agent has since adopted one.
                job.pin.as_ref().map(|p| &p.role)
            }
            Some(s) if s.worker_prompt.is_some() => None,
            _ => cfg.role_binding.as_ref().map(RoleBinding::pin),
        };
        // Never install assignment-specific content in the global registry.
        if self
            .agent_index
            .find_by_name(&entry.display_name)
            .is_some_and(|routed| routed.db_id == entry.db_id)
        {
            self.agents.upsert(rebuilt.clone());
        }
        if let Some(pin) = pin {
            let role = self.read_role(pin).await?;
            rebuilt.system_prompt = format!(
                "# Common Role instructions\n{}\n\n# Individual Agent addendum\n{}",
                role.instructions, rebuilt.system_prompt
            );
        }
        Ok(rebuilt)
    }

    /// The shared wake loop cannot wait on this agent's legacy folder. Keep
    /// the session reservation, but no captured turn or durable attempt.
    /// After migration a normal wake revalidates the request and its authority.
    pub(super) async fn session_agent_for_execution(
        self: &Arc<Self>,
        agent: Agent,
        sid: &str,
        spawn: &SpawnContext,
        suspended: bool,
    ) -> anyhow::Result<Option<Agent>> {
        let Some((entry, db, mut cfg)) = self.execution_config(&agent.name).await? else {
            ensure!(spawn.job_authority.is_none(), "job Agent unavailable");
            return Ok(Some(agent));
        };
        if suspended && cfg.prompt_sources.is_none() && self.agent_folders().is_some() {
            cfg = self.migrate_for_execution(&entry, &db).await?;
        }
        if cfg.prompt_sources.is_some() || self.agent_folders().is_none() {
            return self
                .execution_agent(&entry, &cfg, Some(spawn))
                .await
                .map(Some);
        }
        let mut pending = self.agent_migration_sessions.lock().await;
        let sessions = pending.entry(entry.db_id.clone()).or_default();
        let start = sessions.is_empty();
        sessions.insert(sid.to_owned());
        if start {
            let server = self.clone();
            self.track_task(tokio::spawn(async move {
                let result = AssertUnwindSafe(server.migrate_for_execution(&entry, &db))
                    .catch_unwind()
                    .await;
                let sessions = server.agent_migration_sessions.lock().await.remove(&entry.db_id).unwrap_or_default();
                {
                    let mut processing = server.processing.lock().await;
                    for sid in &sessions {
                        processing.remove(sid);
                    }
                }
                match result {
                    Ok(Ok(_)) => {
                        for sid in sessions {
                            let _ = server.notify_tx.send(ProcessingCommand::Wake(sid)).await;
                        }
                    }
                    Ok(Err(error)) => tracing::warn!(agent = %entry.display_name, %error, "holding queued turns for unmigrated agent"),
                    Err(_) => tracing::error!(agent = %entry.display_name, "configuration migration panicked; holding queued turns"),
                }
            }));
        }
        Ok(None)
    }

    /// Wait for the existing serialized projector without timing out a write.
    /// Re-read accepted state even if projection or the write reply failed.
    async fn migrate_for_execution(
        &self,
        entry: &DbEntry,
        db: &AgentDb,
    ) -> anyhow::Result<AgentDbConfig> {
        let migration = self.project_agent_config(&entry.db_id, false);
        tokio::pin!(migration);
        let result = match tokio::time::timeout(MIGRATION_HOLD_NOTICE, &mut migration).await {
            Ok(result) => result,
            Err(_) => {
                if let Some(folders) = self.agent_folders() {
                    let id = entry.db_id.to_string();
                    let lock = folders.lock_path(&id);
                    self.set_folder_status(
                        entry,
                        format!(
                            "{} (migration waiting; folder lock: {}; this agent's turns are held until migration finishes)",
                            folders.folder(&entry.display_name, &id).display(),
                            lock.display()
                        ),
                    );
                    tracing::warn!(
                        agent = %entry.display_name,
                        lock = %lock.display(),
                        "agent turns held until configuration migration finishes; if another process is stuck holding this folder lock, restart that process (do not delete the lock file)"
                    );
                }
                migration.await
            }
        };
        if let Err(error) = result {
            self.record_folder_status(entry, Some(&format!("{error:#}")));
            tracing::warn!(agent = %entry.display_name, %error, "agent folder migration did not complete normally");
        }
        let cfg = db.read_config().await?;
        ensure!(
            cfg.prompt_sources.is_some(),
            "agent '{}' configuration migration blocked: {}; recover saved prompt sources before execution",
            entry.display_name,
            self.agent_folder_status(&entry.db_id)
        );
        Ok(cfg)
    }

    fn set_folder_status(&self, entry: &DbEntry, status: String) {
        self.agent_folder_statuses
            .write()
            .expect("folder status lock")
            .insert(entry.db_id.clone(), (entry.display_name.clone(), status));
    }

    async fn config_lock(&self, id: &str) -> Arc<Mutex<()>> {
        self.agent_config_locks
            .lock()
            .await
            .entry(id.into())
            .or_default()
            .clone()
    }

    fn config_entry(&self, id: &ID) -> anyhow::Result<DbEntry> {
        self.agent_index
            .find_by_id(id)
            .with_context(|| format!("Agent DB {id} is not hosted on this peer"))
    }

    async fn config_db(&self, entry: &DbEntry) -> anyhow::Result<AgentDb> {
        self.registry
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await?
            .context("this peer holds no writable agent key")
    }

    async fn portable_config(
        &self,
        current: &AgentDbConfig,
    ) -> anyhow::Result<(AgentDbConfig, bool)> {
        if current.prompt_sources.is_some() {
            crate::agent_bundle::validate(current)?;
            return Ok((current.clone(), false));
        }
        let saved = if let Some(snapshot) = &current.system_prompt_ref {
            self.fetch_resolved_prompt(snapshot).await.context("saved prompt snapshot unavailable on this peer; preserve legacy config and recover the original snapshot before migration")?
        } else if current.system_prompt_files.is_empty() {
            current.system_prompt.clone()
        } else {
            // With no saved snapshot the legacy runtime uses these files.
            // Every source must be available to establish its effective text.
            let mut copy = current.clone();
            crate::agent_bundle::import_sources(&mut copy)?;
            crate::agent_bundle::assemble(
                &copy.system_prompt,
                &copy.system_prompt_files,
                copy.prompt_sources.as_ref().unwrap(),
            )?
        };
        crate::agent_bundle::migrate(current, &saved)
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_and_project(
        &self,
        entry: &DbEntry,
        db: &AgentDb,
        old: &AgentDbConfig,
        cfg: &AgentDbConfig,
        folders: Option<&AgentFolders>,
        flattened: bool,
        mode: ProjectionMode,
    ) -> anyhow::Result<AgentConfigOutcome> {
        let name = &entry.display_name;
        let id = entry.db_id.to_string();
        crate::agent_bundle::validate(cfg)?;
        if mode == ProjectionMode::Import
            && let Some(folders) = folders
        {
            folders.prepare_import_locked(name, &id, cfg).context(
                "reload recovery intent could not be recorded; configuration not committed",
            )?;
        }
        let changed = cfg != old;
        if changed {
            if mode == ProjectionMode::BindingChange {
                db.write_config_with_expected_binding(cfg, old.role_binding.as_ref())
                    .await?;
            } else {
                db.write_config(cfg).await?;
            }
        }
        let mut runtime = self.agents.build_from_db_config(name, cfg);
        runtime.system_prompt = self.resolve_db_prompt(cfg).await;
        // Do not replace the name-keyed runtime snapshot when projecting or
        // editing a different DB with the same display name.
        if self
            .agent_index
            .find_by_name(name)
            .is_some_and(|routed| routed.db_id == entry.db_id)
        {
            self.agents.upsert(runtime);
        }
        let projection_error = folders
            .and_then(|folders| {
                let project = || -> anyhow::Result<()> {
                    folders.project_locked(name, &id, cfg, mode == ProjectionMode::Force)?;
                    Ok(())
                };
                project().err()
            })
            .map(|e| format!("{e:#}"));
        self.record_folder_status(entry, projection_error.as_deref());
        Ok(AgentConfigOutcome {
            changed,
            flattened,
            projection_error,
        })
    }

    /// All scalar/list operator edits share validation, commit and projection.
    /// Only an explicit source-list import reads files; ordinary setting and
    /// inline edits reuse synchronized text, including pending local drafts.
    pub async fn update_agent_config<F>(
        &self,
        db_id: &ID,
        import_parent_files: bool,
        prompt_edit: bool,
        edit: F,
    ) -> anyhow::Result<AgentConfigOutcome>
    where
        F: FnOnce(&mut AgentDbConfig) -> anyhow::Result<()>,
    {
        Box::pin(self.edit_config(db_id, import_parent_files, prompt_edit, None, edit)).await
    }

    async fn edit_config(
        &self,
        db_id: &ID,
        import_parent_files: bool,
        prompt_edit: bool,
        change: Option<BindingChange>,
        edit: impl FnOnce(&mut AgentDbConfig) -> anyhow::Result<()>,
    ) -> anyhow::Result<AgentConfigOutcome> {
        let entry = self.config_entry(db_id)?;
        let db = self.config_db(&entry).await?;
        let id = db_id.to_string();
        let lock = self.config_lock(&id).await;
        let _guard = lock.lock().await;
        let folders = self.agent_folders();
        let _file_lock = if let Some(folders) = &folders {
            Some(folders.lock_wait(&id).await?)
        } else {
            None
        };
        let old = db.read_config().await?;
        let (mut cfg, flattened) = if folders.is_some() {
            self.portable_config(&old).await?
        } else {
            (old.clone(), false)
        };
        edit(&mut cfg)?;
        ensure!(
            cfg.role_binding == old.role_binding,
            "use the Role binding operations"
        );
        let mode = if let Some(change) = change {
            ensure!(
                db.database().current_permission().await?.can_write(),
                "Agent Write required"
            );
            match change {
                BindingChange::Adopt(pin) => {
                    ensure!(!self.read_role(&pin).await?.retired, "Role retired");
                    let routing = matches!(&cfg.role_binding, Some(RoleBinding::V1 {pin: prior, routing: true}) if prior.role_id == pin.role_id);
                    cfg.role_binding = Some(RoleBinding::V1 { pin, routing });
                }
                BindingChange::Routing(enabled) => {
                    let RoleBinding::V1 { routing, .. } = cfg
                        .role_binding
                        .as_mut()
                        .context("Agent has no adopted Role")?;
                    *routing = enabled;
                }
                BindingChange::Unbind => cfg.role_binding = None,
            }
            ProjectionMode::BindingChange
        } else {
            ProjectionMode::Changed
        };
        if cfg.prompt_sources.is_some() {
            if import_parent_files {
                crate::agent_bundle::import_parent_sources(
                    &mut cfg,
                    folders
                        .as_ref()
                        .map(|f| f.folder(&entry.display_name, &id))
                        .as_deref(),
                )?;
            }
        } else if prompt_edit {
            self.refresh_prompt_ref(&mut cfg).await?;
        }
        self.commit_and_project(&entry, &db, &old, &cfg, folders.as_deref(), flattened, mode)
            .await
    }

    pub async fn reload_agent_folder(&self, db_id: &ID) -> anyhow::Result<AgentConfigOutcome> {
        let folders = self
            .agent_folders()
            .context("agent folder interface not configured on this peer")?;
        let entry = self.config_entry(db_id)?;
        let db = self.config_db(&entry).await?;
        let id = db_id.to_string();
        let lock = self.config_lock(&id).await;
        let _guard = lock.lock().await;
        let _file_lock = folders.lock_wait(&id).await?;
        let old = db.read_config().await?;
        ensure!(
            old.prompt_sources.is_some(),
            "agent has not migrated; use /agent project {id} first"
        );
        let cfg = folders.read_locked(&entry.display_name, &id, &old)?;
        self.commit_and_project(
            &entry,
            &db,
            &old,
            &cfg,
            Some(&folders),
            false,
            ProjectionMode::Import,
        )
        .await
    }

    /// Initial migration, ordinary config notifications and explicit outward
    /// repair use the same path. Nothing imports local folder contents here.
    pub async fn project_agent_config(
        &self,
        db_id: &ID,
        force: bool,
    ) -> anyhow::Result<AgentConfigOutcome> {
        let folders = self
            .agent_folders()
            .context("agent folder interface not configured on this peer")?;
        let entry = self.config_entry(db_id)?;
        let db = self.config_db(&entry).await?;
        let id = db_id.to_string();
        let lock = self.config_lock(&id).await;
        let _guard = lock.lock().await;
        let _file_lock = folders.lock_wait(&id).await?;
        let old = db.read_config().await?;
        let (cfg, flattened) = self.portable_config(&old).await?;
        self.commit_and_project(
            &entry,
            &db,
            &old,
            &cfg,
            Some(&folders),
            flattened,
            if force {
                ProjectionMode::Force
            } else {
                ProjectionMode::Changed
            },
        )
        .await
    }

    /// Source-agnostic local/synced DB notifications, coalesced per agent. The
    /// deterministic exported identity ignores unrelated Agent DB writes.
    pub async fn watch_agent_config(&self, db_id: &ID) -> anyhow::Result<()> {
        self.ensure_agent_config_watch(db_id, false).await
    }

    pub(super) async fn request_agent_folder_projection(&self, db_id: &ID) -> anyhow::Result<()> {
        self.ensure_agent_config_watch(db_id, true).await
    }

    async fn ensure_agent_config_watch(
        &self,
        db_id: &ID,
        queue_projection: bool,
    ) -> anyhow::Result<()> {
        if self.agent_folders().is_none() {
            return Ok(());
        }
        let mut watched = self.watched_agent_configs.lock().await;
        let tx = match watched.entry(db_id.clone()) {
            std::collections::hash_map::Entry::Occupied(watch) => watch.into_mut(),
            std::collections::hash_map::Entry::Vacant(watch) => {
                watch.insert(self.subscribe_agent_config(db_id).await?)
            }
        };
        if queue_projection {
            // Like DB notifications, repeated opens coalesce. The watcher
            // reads current DB state under the existing projection locks.
            let _ = tx.try_send(());
        }
        Ok(())
    }

    async fn subscribe_agent_config(&self, db_id: &ID) -> anyhow::Result<mpsc::Sender<()>> {
        let db = self.config_db(&self.config_entry(db_id)?).await?;
        let (tx, mut rx) = mpsc::channel::<()>(1);
        let notify = tx.clone();
        let subscription = db
            .database()
            .on_write(move |_, _| {
                let _ = notify.try_send(());
                Box::pin(async { Ok(()) })
            })
            .await?;
        subscription.detach();
        let weak = self.self_ref.clone();
        let db_id = db_id.clone();
        self.track_task(tokio::spawn(async move {
            while rx.recv().await.is_some() {
                let Some(server) = weak.upgrade() else { break; };
                match server.project_agent_config(&db_id, false).await {
                    Ok(outcome) if outcome.projection_error.is_none() => {
                        if outcome.flattened {
                            tracing::warn!(%db_id, "preserved saved prompt as one source; original decomposition unavailable");
                        }
                    },
                    Ok(outcome) => tracing::warn!(%db_id, error = ?outcome.projection_error, "agent DB authoritative; folder projection pending"),
                    Err(error) => {
                        if let Some(entry) = server.agent_index.find_by_id(&db_id) {
                            server.record_folder_status(&entry, Some(&format!("{error:#}")));
                        }
                        tracing::warn!(%db_id, %error, "agent folder synchronization failed");
                    },
                }
            }
        }));
        Ok(tx)
    }

    /// Subscribe before queuing the initial export; each watcher coalesces
    /// work independently, including repeated session opens.
    pub(super) async fn queue_agent_folders(&self) {
        if self.agent_folders().is_some() {
            for entry in self.agent_index.list() {
                if let Err(error) = self.request_agent_folder_projection(&entry.db_id).await {
                    tracing::warn!(agent = %entry.display_name, %error, "cannot queue agent folder projection");
                }
            }
        }
    }

    pub async fn initialize_agent_folders(&self) {
        if self.agent_folders().is_none() {
            return;
        }
        for entry in self.agent_index.list() {
            let name = &entry.display_name;
            // Subscribe first, then read the latest coherent config: a sync
            // racing startup cannot fall into a read-before-subscribe gap.
            if let Err(error) = self.watch_agent_config(&entry.db_id).await {
                tracing::warn!(agent = %name, %error, "cannot watch agent configuration");
                continue;
            }
            match self.project_agent_config(&entry.db_id, false).await {
                Ok(outcome) if outcome.projection_error.is_none() => {
                    if outcome.flattened {
                        tracing::warn!(agent = %name, "preserved saved prompt as one source; original decomposition unavailable");
                    }
                }
                Ok(outcome) => {
                    tracing::warn!(agent = %name, error = ?outcome.projection_error, "agent DB authoritative; folder projection pending")
                }
                Err(error) => {
                    self.record_folder_status(&entry, Some(&format!("{error:#}")));
                    tracing::warn!(agent = %name, %error, "agent folder migration/projection blocked; original config preserved");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::{seed_agent, server_fixture_backend};

    #[tokio::test]
    async fn operator_role_transitions_and_binding_preserving_edits_still_work() {
        let (_instance, server, registry) = Box::pin(server_fixture_backend(
            Arc::new(crate::tool_host::NativeToolHost::new()),
            Arc::new(crate::test_support::context_hub().await),
            None,
        ))
        .await;
        let (entry, db) = Box::pin(seed_agent(&server, &registry, "alpha")).await;
        let (role, key) = {
            let mut user = registry.user_for_tests().await;
            Box::pin(RoleDb::create(&mut user, "reviewer", "Review changes."))
                .await
                .unwrap()
        };
        let revision = role.read(None).await.unwrap().revision;
        let id = &entry.db_id;
        Box::pin(server.bind_role(id, role.id(), &revision, &key))
            .await
            .unwrap();
        server.set_role_routing(id, true).await.unwrap();
        let before = db.read_config().await.unwrap();
        assert!(matches!(
            &before.role_binding,
            Some(RoleBinding::V1 { pin, routing: true }) if pin.revision == revision
        ));
        assert!(!server.set_role_routing(id, true).await.unwrap().changed);

        assert!(
            server
                .update_agent_config(id, false, false, |cfg| {
                    cfg.role_binding = None;
                    Ok(())
                })
                .await
                .is_err()
        );
        assert_eq!(db.read_config().await.unwrap(), before);
        server
            .update_agent_config(id, false, false, |cfg| {
                cfg.model = Some("new-model".into());
                Ok(())
            })
            .await
            .unwrap();
        let edited = db.read_config().await.unwrap();
        assert_eq!(edited.model.as_deref(), Some("new-model"));
        assert_eq!(edited.role_binding, before.role_binding);

        server.unbind_role(id).await.unwrap();
        assert!(db.read_config().await.unwrap().role_binding.is_none());
        assert!(db.write_config(&edited).await.is_err());
        server.shutdown().await;
    }
}
