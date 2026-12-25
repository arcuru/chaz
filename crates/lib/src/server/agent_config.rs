//! Operator-only configuration transactions and portable folder lifecycle.

use super::{ProcessingCommand, Server};
use crate::agent::Agent;
use crate::agent_db::{AgentDb, AgentDbConfig};
use crate::agent_folder::AgentFolders;
use crate::hosted_index::DbEntry;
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
    LegacyPromptEdit,
    Force,
    Import,
}

impl Server {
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
    /// migration reported missing saved content. Legacy library callers with
    /// no folder root retain their existing hydration behavior.
    pub(super) async fn agent_for_execution(&self, agent: Agent) -> anyhow::Result<Agent> {
        let Some((entry, db, mut cfg)) = self.execution_config(&agent.name).await? else {
            return Ok(self.hydrate_agent_from_db(agent).await);
        };
        if cfg.prompt_sources.is_none() {
            cfg = self.migrate_for_execution(&entry, &db).await?;
        }
        Ok(self.install_execution_agent(&agent.name, &cfg))
    }

    async fn execution_config(
        &self,
        agent_name: &str,
    ) -> anyhow::Result<Option<(DbEntry, AgentDb, AgentDbConfig)>> {
        if self.agent_folders().is_none() {
            return Ok(None);
        }
        let entry = self
            .agent_index
            .find_by_name(agent_name)
            .context("no hosted agent with that name")?;
        let db = self.config_db(&entry).await?;
        let cfg = db.read_config().await?;
        Ok(Some((entry, db, cfg)))
    }

    fn install_execution_agent(&self, name: &str, cfg: &AgentDbConfig) -> Agent {
        let rebuilt = self.agents.build_from_db_config(name, cfg);
        self.agents.upsert(rebuilt.clone());
        rebuilt
    }

    /// The shared wake loop cannot wait on this agent's legacy folder. Keep
    /// the session reservation, but no captured turn or durable attempt.
    /// After migration a normal wake revalidates the request and its authority.
    pub(super) async fn session_agent_for_execution(
        self: &Arc<Self>,
        agent: Agent,
        sid: &str,
    ) -> anyhow::Result<Option<Agent>> {
        let Some((entry, db, cfg)) = self.execution_config(&agent.name).await? else {
            return Ok(Some(self.hydrate_agent_from_db(agent).await));
        };
        if cfg.prompt_sources.is_some() {
            return Ok(Some(self.install_execution_agent(&agent.name, &cfg)));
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
        at: &eidetica::Snapshot,
        old: &AgentDbConfig,
        cfg: &mut AgentDbConfig,
        folders: Option<&AgentFolders>,
        flattened: bool,
        mode: ProjectionMode,
    ) -> anyhow::Result<AgentConfigOutcome> {
        let name = &entry.display_name;
        let id = entry.db_id.to_string();
        // Legacy edit/reload can preserve a profile, but cannot install or
        // change one or change the retained legacy model alongside it.
        ensure!(
            cfg.inference == old.inference,
            "legacy Agent configuration edits cannot install, change, or remove an inference profile"
        );
        ensure!(
            old.inference.is_none() || cfg.model == old.model,
            "Agent has an inference profile; leave the legacy model unchanged"
        );
        if cfg.model != old.model {
            // Embedded reads are otherwise unchecked. Preserve the live key
            // check before reaching prompt or projection side effects.
            if db.database().backend()?.local_engine().is_some() {
                db.database().current_permission().await?;
            }
            db.require_legacy_model_history(at).await?;
        }
        crate::agent_bundle::validate(cfg)?;
        // Even a prompt-only replacement could erase a newly arrived profile.
        // Never rebase the checked whole record onto parents we haven't read.
        let current = || async {
            ensure!(
                db.database().snapshot().await? == *at,
                "Agent changed during edit; retry"
            );
            anyhow::Ok(())
        };
        if mode == ProjectionMode::LegacyPromptEdit {
            current().await?;
            self.refresh_prompt_ref(cfg).await?;
        }
        let changed = cfg != old;
        let txn = if changed {
            let txn = db.database().new_transaction_at(at).await?;
            crate::agent_record::stage(&txn, crate::agent_db::CONFIG_STORE, cfg).await?;
            Some(txn)
        } else {
            None
        };
        // Not a cross-peer fence: a concurrent commit after this check forks
        // from the same cut instead of becoming an unchecked parent.
        current().await?;
        if mode == ProjectionMode::Import
            && let Some(folders) = folders
        {
            folders.prepare_import_locked(name, &id, cfg).context(
                "reload recovery intent could not be recorded; configuration not committed",
            )?;
        }
        if let Some(txn) = txn {
            txn.commit().await?;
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
        let at = db.database().snapshot().await?;
        let old = db.read_config_at(&at).await?;
        let (mut cfg, flattened) = if folders.is_some() {
            self.portable_config(&old).await?
        } else {
            (old.clone(), false)
        };
        edit(&mut cfg)?;
        if cfg.prompt_sources.is_some() && import_parent_files {
            crate::agent_bundle::import_parent_sources(
                &mut cfg,
                folders
                    .as_ref()
                    .map(|f| f.folder(&entry.display_name, &id))
                    .as_deref(),
            )?;
        }
        let mode = if prompt_edit && cfg.prompt_sources.is_none() {
            ProjectionMode::LegacyPromptEdit
        } else {
            ProjectionMode::Changed
        };
        Box::pin(self.commit_and_project(
            &entry,
            &db,
            &at,
            &old,
            &mut cfg,
            folders.as_deref(),
            flattened,
            mode,
        ))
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
        let at = db.database().snapshot().await?;
        let old = db.read_config_at(&at).await?;
        ensure!(
            old.prompt_sources.is_some(),
            "agent has not migrated; use /agent project {id} first"
        );
        let mut cfg = folders.read_locked(&entry.display_name, &id, &old)?;
        Box::pin(self.commit_and_project(
            &entry,
            &db,
            &at,
            &old,
            &mut cfg,
            Some(&folders),
            false,
            ProjectionMode::Import,
        ))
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
        let at = db.database().snapshot().await?;
        let old = db.read_config_at(&at).await?;
        let (mut cfg, flattened) = self.portable_config(&old).await?;
        Box::pin(self.commit_and_project(
            &entry,
            &db,
            &at,
            &old,
            &mut cfg,
            Some(&folders),
            flattened,
            if force {
                ProjectionMode::Force
            } else {
                ProjectionMode::Changed
            },
        ))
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
