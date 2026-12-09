//! Memory extension — native memory, bank and session excerpt tools,
//! plus autonomous memory recall ("auto-recall") via [`ContextTail`] and a
//! [`MemoryAccess`] cap impl for other extensions.
//!
//! The extension manages named memory banks and legacy self memory.
//! All storage is eidetica.
//!
//! ## Configuration
//!
//! Per-agent auto-recall behaviour is stored in the agent DB `meta` store
//! under key `"memory_auto_recall"` as JSON. Manage it with:
//!
//! ```text
//! /memory config show
//! /memory config set auto_recall_enabled false
//! /memory config set auto_recall_max_entries 5
//! /memory config set auto_recall_max_chars 200
//! /memory config reset
//! ```

use crate::agent_db::{BankPermission, MemoryBankRef, MemoryEntry};
use crate::embedding::Embedder;
use crate::extension::caps::{
    CapFuture, CapabilityKind, CapabilityRequest, ContextTail, MemoryAccess, MemoryHit, MemoryScope,
};
use crate::extension::manifest::ExtensionManifest;
use crate::extension::{
    Extension, ExtensionCommand, ExtensionCommandOutcome, ExtensionRef, HookContext, HookKind,
};
use crate::hosted_index::{DbEntry, HostedIndex};
use crate::session::SessionRegistry;
use crate::tools::{
    ListMemoryBanks, Recall, Remember, memory_agent_entry, search_memory, search_memory_structured,
    write_memory_entry,
};
use eidetica::Database;
use eidetica::auth::types::Permission;
use eidetica::store::DocStore;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

// ── Surfacing config ──────────────────────────────────────────────────

const AUTO_RECALL_CONFIG_KEY: &str = "memory_auto_recall";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AutoRecallConfig {
    /// Whether auto-recall runs at context assembly.
    #[serde(default = "default_true")]
    auto_recall_enabled: bool,
    /// Max entries to surface from own memory + each bank.
    #[serde(default = "default_auto_recall_max_entries", alias = "max_entries")]
    auto_recall_max_entries: usize,
    /// Max characters per entry surfaced in the context tail; longer
    /// values are truncated with an elision marker.
    #[serde(default = "default_auto_recall_max_chars", alias = "max_entry_chars")]
    auto_recall_max_chars: usize,
    /// Which banks participate in auto-recall. `None` = all attached banks.
    #[serde(default)]
    auto_recall_banks: Option<Vec<String>>,
}

fn default_true() -> bool {
    true
}
fn default_auto_recall_max_entries() -> usize {
    3
}
fn default_auto_recall_max_chars() -> usize {
    200
}
impl Default for AutoRecallConfig {
    fn default() -> Self {
        Self {
            auto_recall_enabled: true,
            auto_recall_max_entries: 3,
            auto_recall_max_chars: 200,
            auto_recall_banks: None,
        }
    }
}

async fn load_auto_recall_config(db: &Database) -> AutoRecallConfig {
    let txn = match db.new_transaction().await {
        Ok(t) => t,
        Err(_) => return AutoRecallConfig::default(),
    };
    let meta = match txn.get_store::<DocStore>("meta").await {
        Ok(s) => s,
        Err(_) => return AutoRecallConfig::default(),
    };
    match meta.get_string(AUTO_RECALL_CONFIG_KEY).await {
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "invalid stored auto-recall config; using defaults");
            AutoRecallConfig::default()
        }),
        Err(_) => AutoRecallConfig::default(),
    }
}

async fn save_auto_recall_config(db: &Database, config: &AutoRecallConfig) -> anyhow::Result<()> {
    let txn = db.new_transaction().await?;
    let store = txn.get_store::<DocStore>("meta").await?;
    let json = serde_json::to_string(config)?;
    store.set_string(AUTO_RECALL_CONFIG_KEY, &json).await?;
    txn.commit().await?;
    Ok(())
}

// ── Extension struct ──────────────────────────────────────────────────

pub struct MemoryExtension {
    registry: Arc<SessionRegistry>,
    agent_index: HostedIndex,
    memory_bank_index: HostedIndex,
    embedder: Option<Arc<dyn Embedder>>,
}

impl MemoryExtension {
    pub fn new(
        registry: Arc<SessionRegistry>,
        agent_index: HostedIndex,
        memory_bank_index: HostedIndex,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Self {
        Self {
            registry,
            agent_index,
            memory_bank_index,
            embedder,
        }
    }
}

impl Extension for MemoryExtension {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn supported_hooks(&self) -> &[HookKind] {
        &[HookKind::Tool, HookKind::Command]
    }

    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest {
            name: self.name().to_string(),
            extension_ref: ExtensionRef::builtin(self.name()),
            supported_hooks: vec![HookKind::Tool, HookKind::Command],
            required_capabilities: vec![
                CapabilityRequest::ToolRegistration,
                CapabilityRequest::CommandRegistration,
            ],
            requested_capabilities: Vec::new(),
            provides_capabilities: vec![CapabilityKind::Memory, CapabilityKind::ContextTail],
        }
    }

    // ── Lifecycle ─────────────────────────────────────────────────────
    //
    // Memory lives at two scopes:
    // - Global   → memory and session excerpt tools,
    //              the `/memory` slash command, and the `MemoryAccess`
    //              cap published to other extensions through the
    //              `MemoryGlobalInstance::memory_access` endpoint.
    //              Consumers resolve it through
    //              `ExtensionHub::cap_resolver_for_turn`; no extension
    //              consumes it yet (the forward resolution path).
    // - PerSession → `ContextTail` for auto-recall; reads
    //                `extension_settings_v2["memory"]["attached_banks"]`
    //                at instantiate time and caches it on the instance.

    fn scopes(&self) -> &[crate::extension::Scope] {
        &[
            crate::extension::Scope::Global,
            crate::extension::Scope::PerSession,
        ]
    }

    fn instantiate<'a>(
        &'a self,
        scope_ctx: crate::extension::ScopeCtx<'a>,
    ) -> crate::extension::instance::InstantiateFuture<'a> {
        let registry = self.registry.clone();
        let agent_index = self.agent_index.clone();
        let memory_bank_index = self.memory_bank_index.clone();
        let embedder = self.embedder.clone();
        let manifest = self.manifest();
        Box::pin(async move {
            match scope_ctx {
                crate::extension::ScopeCtx::Global { .. } => Ok(Arc::new(MemoryGlobalInstance {
                    manifest,
                    registry,
                    agent_index,
                    memory_bank_index,
                    embedder,
                })
                    as Arc<dyn crate::extension::ExtensionInstance>),
                crate::extension::ScopeCtx::Session { session_db, .. } => {
                    let settings = crate::extension::read_settings(session_db, "memory").await;
                    let attached: Vec<String> = settings
                        .get("attached_banks")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    let context_tail: Arc<dyn ContextTail> = Arc::new(MemoryContextTail {
                        registry,
                        agent_index,
                        memory_bank_index,
                        embedder,
                        session_attached_banks: attached,
                    });
                    Ok(Arc::new(MemoryInstance {
                        manifest,
                        context_tail,
                    })
                        as Arc<dyn crate::extension::ExtensionInstance>)
                }
                crate::extension::ScopeCtx::Agent { .. } => {
                    unreachable!("memory extension does not declare Agent scope")
                }
            }
        })
    }
}

// ── Global instance ──────────────────────────────────────────────────
//
// Publishes tools, the `/memory` command, and the `MemoryAccess` cap.
// The `MemoryAccess` here is the same impl `build_providers()` puts
// into the cap_registry — kept in both places during the migration
// window. Task #28's CapResolver will retire the cap_registry path.

struct MemoryGlobalInstance {
    manifest: ExtensionManifest,
    registry: Arc<SessionRegistry>,
    agent_index: HostedIndex,
    memory_bank_index: HostedIndex,
    embedder: Option<Arc<dyn Embedder>>,
}

impl crate::extension::ExtensionInstance for MemoryGlobalInstance {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn tools(&self) -> Vec<Arc<dyn crate::tool::Tool>> {
        vec![
            Arc::new(crate::tools::session_memory::BrowseSessions::new(
                self.registry.clone(),
            )),
            Arc::new(crate::tools::session_memory::ImportSessionMessages(
                self.registry.clone(),
            )),
            Arc::new(Remember::new(
                self.registry.clone(),
                self.agent_index.clone(),
                self.embedder.clone(),
            )),
            Arc::new(Recall::new(
                self.registry.clone(),
                self.agent_index.clone(),
                self.embedder.clone(),
            )),
            Arc::new(ListMemoryBanks::new(
                self.registry.clone(),
                self.agent_index.clone(),
            )),
        ]
    }

    fn commands(&self) -> Vec<(String, Arc<dyn ExtensionCommand>)> {
        vec![(
            "memory".into(),
            Arc::new(MemoryCommand {
                registry: self.registry.clone(),
                agent_index: self.agent_index.clone(),
                memory_bank_index: self.memory_bank_index.clone(),
            }),
        )]
    }

    fn memory_access(&self) -> Option<Arc<dyn MemoryAccess>> {
        Some(Arc::new(MemoryAccessImpl {
            registry: self.registry.clone(),
            agent_index: self.agent_index.clone(),
            memory_bank_index: self.memory_bank_index.clone(),
            embedder: self.embedder.clone(),
        }))
    }
}

// ── Per-session instance ─────────────────────────────────────────────
//
// The runtime view of memory for one session. Holds the resolved
// `MemoryContextTail` (with attached_banks captured at instantiation
// time) and publishes it via the `context_tail()` endpoint the hub
// invokes on per-turn dispatch.

struct MemoryInstance {
    manifest: ExtensionManifest,
    context_tail: Arc<dyn ContextTail>,
}

impl crate::extension::ExtensionInstance for MemoryInstance {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn context_tail(&self) -> Option<Arc<dyn ContextTail>> {
        Some(self.context_tail.clone())
    }
}

// ── MemoryContextTail ──────────────────────────────────────────────────

struct MemoryContextTail {
    registry: Arc<SessionRegistry>,
    agent_index: HostedIndex,
    memory_bank_index: HostedIndex,
    embedder: Option<Arc<dyn Embedder>>,
    /// Per-session attached bank names (from extension_settings_v2["memory"]["attached_banks"]).
    /// Captured by the per-session [`crate::extension::ExtensionInstance`]
    /// at instantiate time.
    session_attached_banks: Vec<String>,
}

impl ContextTail for MemoryContextTail {
    fn context_tail<'a>(
        &'a self,
        call: &'a crate::extension::caps::ContextTailCall<'a>,
    ) -> CapFuture<'a, Option<String>> {
        Box::pin(async move {
            let agent_name = call.agent_name;
            let query = extract_query(call.recent_message_text);
            if query.is_empty() {
                return Ok(None);
            }

            let entry = match memory_agent_entry(agent_name, call.agent_identity, &self.agent_index)
            {
                Ok(e) => e,
                Err(_) => return Ok(None),
            };

            let agent_db = match self
                .registry
                .open_agent_db(&entry.db_id, Some(&entry.pubkey))
                .await
            {
                Ok(Some(db)) => db,
                _ => return Ok(None),
            };

            let db = agent_db.database();

            // Read auto-recall config from agent DB
            let config = load_auto_recall_config(db).await;
            if !config.auto_recall_enabled {
                return Ok(None);
            }

            let max_entries = config.auto_recall_max_entries;
            let entry_cap = Some(config.auto_recall_max_chars);

            // A missing or unreadable self source does not disable named recall.
            let own_results = match agent_db.has_legacy_self_memory().await {
                Ok(true) => search_memory(
                    db,
                    &query,
                    &[],
                    max_entries,
                    entry_cap,
                    self.embedder.as_deref(),
                )
                .await
                .unwrap_or_default(),
                Ok(false) => String::new(),
                Err(error) => {
                    tracing::warn!(agent = %entry.db_id, %error, "Skipping unavailable legacy self memory");
                    String::new()
                }
            };

            // Collect bank names to search: persistent grants + session-scoped attachments
            let mut bank_names: Vec<String> = Vec::new();
            if let Ok(bank_refs) = agent_db.list_memory_banks().await {
                for bref in &bank_refs {
                    bank_names.push(bref.name.clone());
                }
            }

            // Merge session-attached banks (populated by build_session_providers)
            for bank_name in &self.session_attached_banks {
                if !bank_names.contains(bank_name) {
                    bank_names.push(bank_name.clone());
                }
            }

            if let Some(allowed) = &config.auto_recall_banks {
                bank_names.retain(|name| allowed.contains(name));
            }

            // Check the receiving Agent, not the hosted bank key. A name in
            // either candidate list does not confer access.
            let mut bank_results = String::new();
            if let Some(caller) = call
                .agent_identity
                .filter(|caller| caller.display_name == agent_name)
            {
                let mut matches = Vec::new();
                for bank_name in &bank_names {
                    let Some(bank_entry) = self.memory_bank_index.find_by_name(bank_name) else {
                        continue;
                    };
                    let Ok(bank) = self
                        .registry
                        .open_agent_bank(caller, &bank_entry.db_id, Permission::Read)
                        .await
                    else {
                        continue;
                    };
                    let results = search_memory(
                        &bank,
                        &query,
                        &[],
                        max_entries,
                        entry_cap,
                        self.embedder.as_deref(),
                    )
                    .await
                    .unwrap_or_default();
                    if !results.is_empty() {
                        matches.push((bank_name, bank, results));
                    }
                }
                // Ranking may await an embedder. Recheck current Auth before
                // contributing any matched text to the receiving turn.
                for (bank_name, bank, results) in matches {
                    if SessionRegistry::check_index_grant(&bank, &caller.pubkey, Permission::Read)
                        .await
                        .is_ok()
                    {
                        bank_results.push_str(&format!("\n_(from bank: {bank_name})_\n{results}"));
                    }
                }
            }

            if own_results.is_empty() && bank_results.is_empty() {
                return Ok(None);
            }

            let mut text = String::from("## Relevant Memories\n");
            text.push_str(&own_results);
            text.push_str(&bank_results);

            Ok(Some(text))
        })
    }
}

fn extract_query(recent_message_text: &[String]) -> String {
    // ContextBuilder supplies newest-first text; preserve it so the current
    // prompt takes priority within both the message and token limits.
    let combined: String = recent_message_text
        .iter()
        .take(5)
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let tokens: Vec<&str> = combined
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2 && !is_stopword(t))
        .take(10)
        .collect();
    tokens.join(" ")
}

// ── MemoryAccessImpl ───────────────────────────────────────────────────

struct MemoryAccessImpl {
    registry: Arc<SessionRegistry>,
    agent_index: HostedIndex,
    memory_bank_index: HostedIndex,
    embedder: Option<Arc<dyn Embedder>>,
}

impl MemoryAccessImpl {
    async fn open_scope(
        &self,
        agent_name: &str,
        scope: MemoryScope,
        minimum: Permission,
    ) -> anyhow::Result<(DbEntry, Database, Option<String>)> {
        // MemoryAccess is an in-process cap: agent_name is the calling
        // extension's Agent, not an argument from a model tool call.
        let caller = self
            .agent_index
            .find_unique_by_name(agent_name)?
            .ok_or_else(|| anyhow::anyhow!("agent not found: {agent_name}"))?;
        let (db, bank_label) = match scope {
            MemoryScope::Agent => {
                let db = self
                    .registry
                    .open_agent_db(&caller.db_id, Some(&caller.pubkey))
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("no key for agent: {agent_name}"))?;
                db.require_self_memory().await?;
                (db.database().clone(), None)
            }
            MemoryScope::Bank { name } => {
                let entry = self
                    .memory_bank_index
                    .find_by_name(&name)
                    .ok_or_else(|| anyhow::anyhow!("memory bank not found: {name}"))?;
                let db = self
                    .registry
                    .open_agent_bank(&caller, &entry.db_id, minimum)
                    .await
                    .map_err(|_| anyhow::anyhow!("memory bank unavailable: {name}"))?;
                (db, Some(name))
            }
        };
        Ok((caller, db, bank_label))
    }
}

impl MemoryAccess for MemoryAccessImpl {
    fn search<'a>(
        &'a self,
        agent_name: &'a str,
        query: &'a str,
        scope: MemoryScope,
    ) -> CapFuture<'a, Vec<MemoryHit>> {
        Box::pin(async move {
            let (caller, db, bank_label) =
                self.open_scope(agent_name, scope, Permission::Read).await?;
            let scored = search_memory_structured(&db, query, &[], 10, self.embedder.as_deref())
                .await
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            if let Some(name) = &bank_label {
                SessionRegistry::check_index_grant(&db, &caller.pubkey, Permission::Read)
                    .await
                    .map_err(|_| anyhow::anyhow!("memory bank unavailable for recall: {name}"))?;
            }
            Ok(scored
                .into_iter()
                .map(|h| MemoryHit {
                    key: h.entry.key,
                    value: h.entry.value,
                    score: h.score,
                    bank: bank_label.clone(),
                })
                .collect())
        })
    }

    fn remember<'a>(
        &'a self,
        agent_name: &'a str,
        key: &'a str,
        value: &'a str,
        scope: MemoryScope,
    ) -> CapFuture<'a, ()> {
        Box::pin(async move {
            let (caller, db, bank) = self
                .open_scope(agent_name, scope, Permission::Write(u32::MAX))
                .await?;
            let entry = MemoryEntry {
                key: key.to_string(),
                value: value.to_string(),
                timestamp: chrono::Utc::now(),
                tags: Vec::new(),
            };
            write_memory_entry(
                &db,
                entry,
                self.embedder.as_deref(),
                bank.as_ref().map(|_| &caller),
            )
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
            Ok(())
        })
    }
}

// ── Slash command: /memory ────────────────────────────────────────────

struct MemoryCommand {
    registry: Arc<SessionRegistry>,
    agent_index: HostedIndex,
    memory_bank_index: HostedIndex,
}

impl ExtensionCommand for MemoryCommand {
    fn description(&self) -> &'static str {
        "Manage memory banks: list | new | new-for <agent> <name> | delete | grant | revoke | share | unshare | import | \
         attach <name|db_id|ticket> | detach | config"
    }

    fn invoke<'a>(
        &'a self,
        args: &'a str,
        ctx: &'a HookContext,
    ) -> Pin<Box<dyn Future<Output = ExtensionCommandOutcome> + Send + 'a>> {
        Box::pin(async move {
            let args = args.trim();
            // Bank CRUD — read-only first, then mutating, then sharing.
            if args.is_empty() || args == "list" {
                return self.list_cmd().await;
            }
            if let Some(rest) = args.strip_prefix("new ") {
                return self.new_cmd(rest.trim()).await;
            }
            if let Some(rest) = args.strip_prefix("new-for")
                && (rest.is_empty() || rest.starts_with(char::is_whitespace))
            {
                return self.new_for_cmd(rest).await;
            }
            if let Some(rest) = args
                .strip_prefix("delete ")
                .or_else(|| args.strip_prefix("del "))
            {
                return self.delete_cmd(rest.trim()).await;
            }
            if let Some(rest) = args.strip_prefix("grant ") {
                return self.grant_cmd(rest.trim()).await;
            }
            if let Some(rest) = args.strip_prefix("revoke ") {
                return self.revoke_cmd(rest.trim()).await;
            }
            if let Some(rest) = args.strip_prefix("share ") {
                return self.share_cmd(rest.trim()).await;
            }
            if let Some(rest) = args.strip_prefix("unshare ") {
                return self.unshare_cmd(rest.trim()).await;
            }
            if let Some(rest) = args.strip_prefix("import ") {
                return self.import_cmd(rest.trim()).await;
            }
            // Per-session attachments and auto-recall config.
            if let Some(arg) = args.strip_prefix("attach ") {
                return self.attach_cmd(arg.trim(), ctx).await;
            }
            if let Some(bank_name) = args.strip_prefix("detach ") {
                return detach_cmd(bank_name.trim(), ctx).await;
            }
            if args == "config" || args.starts_with("config ") {
                let (command, target) = match parse_config_target(args) {
                    Ok(parsed) => parsed,
                    Err(e) => return ExtensionCommandOutcome::Error(e),
                };
                if command == "config" || command == "config show" {
                    return config_show_cmd(ctx, &self.registry, &self.agent_index, target).await;
                }
                if let Some(rest) = command.strip_prefix("config set ") {
                    return config_set_cmd(
                        rest.trim(),
                        ctx,
                        &self.registry,
                        &self.agent_index,
                        target,
                    )
                    .await;
                }
                if command == "config reset" {
                    return config_reset_cmd(ctx, &self.registry, &self.agent_index, target).await;
                }
                return ExtensionCommandOutcome::Error("Usage: /memory config [show|set <key> <value>|reset] [--agent <hosted-name-or-id>]".into());
            }
            ExtensionCommandOutcome::Error(format!(
                "Unknown memory sub-command: '{args}'. Use: list | new <name> [desc] | new-for <agent> <name> | \
                 delete <bank> | grant <bank> <agent> <read|write> | revoke <bank> <agent> | \
                 share <bank> | unshare <bank> | import <ticket> [admin|write|read] | \
                 attach <bank|db_id|ticket> | detach <bank> | \
                 config [show|set <key> <value>|reset]"
            ))
        })
    }
}

// ── Bank CRUD — list/new/delete/grant/revoke/share/unshare/import ─────
//
// These were built-in `/memory` subcommands until memory became a
// first-class extension. They now live alongside the per-session
// attach/detach and auto-recall config so the entire `/memory` surface
// flows through one extension command.

impl MemoryCommand {
    fn resolve_bank(&self, bank_ref: &str) -> Result<DbEntry, String> {
        if let Ok(id) = eidetica::entry::ID::parse(bank_ref)
            && let Some(entry) = self.memory_bank_index.find_by_id(&id)
        {
            return Ok(entry);
        }
        if let Some(entry) = self.memory_bank_index.find_by_name(bank_ref) {
            return Ok(entry);
        }
        Err(format!(
            "No hosted memory bank matches '{bank_ref}' (try a display name from /memory list \
             or a bank DB ID)"
        ))
    }

    fn resolve_agent(&self, agent_ref: &str) -> Result<DbEntry, String> {
        if let Ok(id) = eidetica::entry::ID::parse(agent_ref)
            && let Some(entry) = self.agent_index.find_by_id(&id)
        {
            return Ok(entry);
        }
        if let Some(entry) = self
            .agent_index
            .find_unique_by_name(agent_ref)
            .map_err(|e| e.to_string())?
        {
            return Ok(entry);
        }
        Err(format!(
            "No hosted agent matches '{agent_ref}' (try a display name from /agents or an agent \
             DB ID)"
        ))
    }

    async fn list_cmd(&self) -> ExtensionCommandOutcome {
        let entries = self.memory_bank_index.list();
        if entries.is_empty() {
            return ExtensionCommandOutcome::Text(
                "No memory banks on this peer. Create one with /memory new <name>.".into(),
            );
        }
        let lines: Vec<String> = entries
            .iter()
            .map(|e| format!("  {} ({})", e.display_name, e.db_id))
            .collect();
        ExtensionCommandOutcome::Text(format!("Memory banks on this peer:\n{}", lines.join("\n")))
    }

    async fn new_cmd(&self, rest: &str) -> ExtensionCommandOutcome {
        let (name, desc) = match rest.split_once(char::is_whitespace) {
            Some((n, d)) => (n.trim(), Some(d.trim().to_string())),
            None => (rest, None),
        };
        let desc = desc.filter(|s| !s.is_empty());
        if name.is_empty() {
            return ExtensionCommandOutcome::Error("Memory bank name required".into());
        }

        match self.create_bank(name, desc).await {
            Ok(bank) => ExtensionCommandOutcome::Text(format!(
                "Created memory bank '{name}' (DB {}). Grant it to an agent with /memory grant.",
                bank.db_id
            )),
            Err(e) => ExtensionCommandOutcome::Error(format!("Failed to create memory bank: {e}")),
        }
    }

    async fn create_bank(
        &self,
        name: &str,
        description: Option<String>,
    ) -> anyhow::Result<DbEntry> {
        let meta = crate::memory_bank_db::MemoryBankMeta {
            display_name: Some(name.to_string()),
            description,
        };
        let (bank, pubkey) = self.registry.create_new_memory_bank(name, &meta).await?;
        let entry = DbEntry {
            db_id: bank.id(),
            display_name: name.into(),
            pubkey,
        };
        self.memory_bank_index.register(entry.clone());
        Ok(entry)
    }

    async fn new_for_cmd(&self, rest: &str) -> ExtensionCommandOutcome {
        let mut words = rest.split_whitespace();
        let (Some(agent_ref), Some(name), None) = (words.next(), words.next(), words.next()) else {
            return ExtensionCommandOutcome::Error("Usage: /memory new-for <agent> <name>".into());
        };
        let agent = match self.resolve_agent(agent_ref) {
            Ok(agent) => agent,
            Err(e) => return ExtensionCommandOutcome::Error(e),
        };
        let result = async {
            let agent_db = self.open_grant_agent(&agent).await?;
            anyhow::ensure!(
                agent_db.find_memory_bank(name).await?.is_none(),
                "Agent '{}' already has a memory bank reference named '{name}'",
                agent.display_name
            );
            self.create_bank(name, None).await
        }
        .await;
        let bank = match result {
            Ok(bank) => bank,
            Err(e) => {
                return ExtensionCommandOutcome::Error(format!(
                    "Cannot create bank for '{}': {e}",
                    agent.display_name
                ));
            }
        };
        if let Err(e) = self
            .grant_bank(&bank, &agent, BankPermission::Write, false)
            .await
        {
            return ExtensionCommandOutcome::Error(format!(
                "Created memory bank '{name}' (DB {}) but could not attach it to '{}' (DB {}): {e}. \
                 Resolve any alias or access issue, then retry attachment with /memory grant {} {} write. Do not create another bank.",
                bank.db_id, agent.display_name, agent.db_id, bank.db_id, agent.db_id,
            ));
        }

        ExtensionCommandOutcome::Text(format!(
            "Created memory bank '{name}' (DB {}) and granted '{}' Write access. Use bank '{name}' with remember and recall.",
            bank.db_id, agent.display_name,
        ))
    }

    async fn delete_cmd(&self, bank_ref: &str) -> ExtensionCommandOutcome {
        if bank_ref.is_empty() {
            return ExtensionCommandOutcome::Error("Usage: /memory delete <name|db_id>".into());
        }
        let entry = match self.resolve_bank(bank_ref) {
            Ok(e) => e,
            Err(msg) => return ExtensionCommandOutcome::Error(msg),
        };

        self.memory_bank_index.unregister(&entry.db_id);

        ExtensionCommandOutcome::Text(format!(
            "Deleted memory bank '{}' (DB {} preserved for archive). Agents with this bank in \
             their memory_banks subtree will still see it listed — use /memory revoke to remove \
             grants.",
            entry.display_name, entry.db_id
        ))
    }

    async fn grant_cmd(&self, rest: &str) -> ExtensionCommandOutcome {
        let mut parts = rest.splitn(3, char::is_whitespace);
        let bank_ref = parts.next().unwrap_or("").trim();
        let agent_ref = parts.next().unwrap_or("").trim();
        let perm_tok = parts.next().unwrap_or("").trim();
        if bank_ref.is_empty() || agent_ref.is_empty() || perm_tok.is_empty() {
            return ExtensionCommandOutcome::Error(
                "Usage: /memory grant <bank> <agent> <read|write>".into(),
            );
        }
        let permission = match perm_tok.to_ascii_lowercase().as_str() {
            "read" | "r" => BankPermission::Read,
            "write" | "w" => BankPermission::Write,
            _ => {
                return ExtensionCommandOutcome::Error(format!(
                    "Unknown permission '{perm_tok}' — use read or write"
                ));
            }
        };

        let bank = match self.resolve_bank(bank_ref) {
            Ok(e) => e,
            Err(msg) => return ExtensionCommandOutcome::Error(msg),
        };
        let agent = match self.resolve_agent(agent_ref) {
            Ok(e) => e,
            Err(msg) => return ExtensionCommandOutcome::Error(msg),
        };

        match self.grant_bank(&bank, &agent, permission, true).await {
            Ok(()) => ExtensionCommandOutcome::Text(format!(
                "Granted agent '{}' {:?} access to memory bank '{}'",
                agent.display_name, permission, bank.display_name
            )),
            Err(e) => ExtensionCommandOutcome::Error(e.to_string()),
        }
    }

    async fn open_grant_agent(&self, agent: &DbEntry) -> anyhow::Result<crate::agent_db::AgentDb> {
        self.registry
            .open_agent_db(&agent.db_id, Some(&agent.pubkey))
            .await?
            .ok_or_else(|| anyhow::anyhow!("Peer holds no key for agent DB {}", agent.db_id))
    }

    /// Install bank Auth first, then record the selection on the Agent DB.
    /// If recording fails, attempt to revoke the grant just installed.
    async fn grant_bank(
        &self,
        bank: &DbEntry,
        agent: &DbEntry,
        permission: BankPermission,
        replace: bool,
    ) -> anyhow::Result<()> {
        let agent_db = self.open_grant_agent(agent).await?;
        let key_label = format!("memory:{}:{}", bank.display_name, agent.display_name);
        self.registry
            .grant_on_memory_bank(&bank.db_id, &agent.pubkey, &key_label, permission)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to authorize agent on bank: {e}"))?;
        let reference = MemoryBankRef {
            name: bank.display_name.clone(),
            db_id: bank.db_id.to_string(),
            permission,
        };
        let mirror = if replace {
            agent_db.attach_memory_bank(reference).await
        } else {
            agent_db.attach_new_memory_bank(reference).await
        };
        if let Err(e) = mirror {
            match self
                .registry
                .revoke_on_memory_bank(&bank.db_id, &agent.pubkey)
                .await
            {
                Ok(()) => anyhow::bail!("Failed to write bank reference; revoked the grant: {e}"),
                Err(rollback) => anyhow::bail!(
                    "Failed to write bank reference: {e}; could not revoke the grant: {rollback}"
                ),
            }
        }
        Ok(())
    }

    async fn revoke_cmd(&self, rest: &str) -> ExtensionCommandOutcome {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let bank_ref = parts.next().unwrap_or("").trim();
        let agent_ref = parts.next().unwrap_or("").trim();
        if bank_ref.is_empty() || agent_ref.is_empty() {
            return ExtensionCommandOutcome::Error("Usage: /memory revoke <bank> <agent>".into());
        }
        let bank = match self.resolve_bank(bank_ref) {
            Ok(e) => e,
            Err(msg) => return ExtensionCommandOutcome::Error(msg),
        };
        let agent = match self.resolve_agent(agent_ref) {
            Ok(e) => e,
            Err(msg) => return ExtensionCommandOutcome::Error(msg),
        };

        if let Err(e) = self
            .registry
            .revoke_on_memory_bank(&bank.db_id, &agent.pubkey)
            .await
        {
            return ExtensionCommandOutcome::Error(format!("Failed to revoke auth: {e}"));
        }

        let ref_removed = match self
            .registry
            .open_agent_db(&agent.db_id, Some(&agent.pubkey))
            .await
        {
            Ok(Some(db)) => db.detach_memory_bank(&bank.display_name).await.ok(),
            _ => None,
        };

        let mut msg = format!(
            "Revoked agent '{}'s access to memory bank '{}'",
            agent.display_name, bank.display_name
        );
        if ref_removed != Some(true) {
            msg.push_str(
                " (note: couldn't remove the ref from the agent's memory_banks subtree — auth \
                 is revoked regardless)",
            );
        }
        ExtensionCommandOutcome::Text(msg)
    }

    async fn share_cmd(&self, bank_ref: &str) -> ExtensionCommandOutcome {
        if bank_ref.is_empty() {
            return ExtensionCommandOutcome::Error("Usage: /memory share <bank>".into());
        }
        let entry = match self.resolve_bank(bank_ref) {
            Ok(e) => e,
            Err(msg) => return ExtensionCommandOutcome::Error(msg),
        };
        let instance = self.registry.instance();
        if instance.sync().is_none() {
            return ExtensionCommandOutcome::Error("Sync not enabled".into());
        }
        match self.registry.share_for(&entry.db_id).await {
            Ok(ticket) => ExtensionCommandOutcome::Text(format!(
                "Share this ticket to sync memory bank '{}' (DB {}):\n\n{ticket}",
                entry.display_name, entry.db_id
            )),
            Err(e) => ExtensionCommandOutcome::Error(format!("Failed to share memory bank: {e}")),
        }
    }

    async fn unshare_cmd(&self, bank_ref: &str) -> ExtensionCommandOutcome {
        if bank_ref.is_empty() {
            return ExtensionCommandOutcome::Error("Usage: /memory unshare <bank>".into());
        }
        let entry = match self.resolve_bank(bank_ref) {
            Ok(e) => e,
            Err(msg) => return ExtensionCommandOutcome::Error(msg),
        };
        match self.registry.disable_sync_for(&entry.db_id).await {
            Ok(()) => ExtensionCommandOutcome::Text(format!(
                "Sync disabled for memory bank '{}' — it is no longer shared.",
                entry.display_name
            )),
            Err(e) => ExtensionCommandOutcome::Error(format!("Failed to disable sync: {e}")),
        }
    }

    async fn import_cmd(&self, rest: &str) -> ExtensionCommandOutcome {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let ticket_str = parts.next().unwrap_or("").trim();
        let perm_tok = parts.next().unwrap_or("").trim();
        if ticket_str.is_empty() {
            return ExtensionCommandOutcome::Error(
                "Usage: /memory import <ticket> [admin|write|read]".into(),
            );
        }
        let permission = match perm_tok {
            "" => crate::commands::CoOwnerPermission::Write,
            other => match crate::commands::parse_permission_token(other) {
                Some(p) => p,
                None => {
                    return ExtensionCommandOutcome::Error(format!(
                        "Unknown permission '{other}' — use admin, write, or read (default: write)"
                    ));
                }
            },
        };
        let ticket: eidetica::sync::DatabaseTicket = match ticket_str.parse() {
            Ok(t) => t,
            Err(e) => return ExtensionCommandOutcome::Error(format!("Invalid ticket: {e}")),
        };
        match self.import_bank_via_ticket(&ticket, permission).await {
            Ok(ImportOutcome::Imported {
                display_name,
                db_id,
            }) => ExtensionCommandOutcome::Text(format!(
                "Imported memory bank '{display_name}' (DB {db_id}). Grant it to agents with \
                 /memory grant {display_name} <agent> <read|write>."
            )),
            Ok(ImportOutcome::AlreadyLocal { display_name }) => ExtensionCommandOutcome::Text(
                format!("Memory bank '{display_name}' is already hosted on this peer."),
            ),
            Ok(ImportOutcome::Pending { request_id }) => ExtensionCommandOutcome::Text(format!(
                "Bootstrap request {request_id} pending the owner's approval. Re-run \
                 `/memory import <ticket>` after they run `/sharing approve {request_id}`."
            )),
            Err(msg) => ExtensionCommandOutcome::Error(msg),
        }
    }

    /// Internal: perform the import flow for a ticket. Shared by
    /// `/memory import` and the ticket-aware `/memory attach` path so
    /// both routes converge on the same bootstrap + sync + index
    /// registration sequence.
    async fn import_bank_via_ticket(
        &self,
        ticket: &eidetica::sync::DatabaseTicket,
        permission: crate::commands::CoOwnerPermission,
    ) -> Result<ImportOutcome, String> {
        let db_id = ticket.database_id().clone();
        if let Some(entry) = self.memory_bank_index.find_by_id(&db_id) {
            return Ok(ImportOutcome::AlreadyLocal {
                display_name: entry.display_name,
            });
        }

        let eidetica_perm = match permission {
            crate::commands::CoOwnerPermission::Admin => {
                eidetica::auth::types::Permission::Admin(1)
            }
            crate::commands::CoOwnerPermission::Write => {
                eidetica::auth::types::Permission::Write(10)
            }
            crate::commands::CoOwnerPermission::Read => eidetica::auth::types::Permission::Read,
        };

        match self.registry.request_db_access(ticket, eidetica_perm).await {
            Ok(crate::session::BootstrapOutcome::Approved) => {}
            Ok(crate::session::BootstrapOutcome::Pending {
                request_id,
                message: _,
            }) => return Ok(ImportOutcome::Pending { request_id }),
            Err(e) => return Err(format!("Bootstrap failed: {e}")),
        }

        let bank_db = match self.registry.open_memory_bank(&db_id, None).await {
            Ok(Some(db)) => db,
            Ok(None) => {
                return Err(format!(
                    "Bootstrap reported success on memory bank {db_id} but this peer still holds \
                     no key. Likely an eidetica state mismatch — re-run the import to retry."
                ));
            }
            Err(e) => return Err(format!("Failed to open synced bank: {e}")),
        };

        let meta = bank_db
            .read_meta()
            .await
            .map_err(|e| format!("Failed to read bank meta: {e}"))?;
        let display_name = meta.display_name.clone().unwrap_or_else(|| {
            format!(
                "bank-{}",
                &db_id.to_string()[..8.min(db_id.to_string().len())]
            )
        });

        let pubkey = self
            .registry
            .find_key_for_db(&db_id)
            .await
            .map_err(|e| format!("Failed to look up bank key: {e}"))?
            .ok_or_else(|| {
                "Expected a key for this DB (open succeeded) but find_key returned None".to_string()
            })?;

        self.memory_bank_index
            .register(crate::hosted_index::DbEntry {
                db_id: db_id.clone(),
                display_name: display_name.clone(),
                pubkey,
            });

        if let Err(e) = self.registry.enable_sync_for(&db_id).await {
            return Err(format!(
                "Imported memory bank '{display_name}' (DB {db_id}) but failed to enable ongoing \
                 sync: {e}"
            ));
        }

        Ok(ImportOutcome::Imported {
            display_name,
            db_id,
        })
    }
}

/// Result of [`MemoryCommand::import_bank_via_ticket`]. Lets the
/// caller (`/memory import` or the ticket-aware `/memory attach`)
/// render appropriate messaging — successful import vs. pending
/// approval vs. already-local — and, for attach, get the resolved
/// display name to write into session settings.
enum ImportOutcome {
    Imported {
        display_name: String,
        db_id: eidetica::entry::ID,
    },
    AlreadyLocal {
        display_name: String,
    },
    Pending {
        request_id: String,
    },
}

impl MemoryCommand {
    /// `/memory attach <bank|db_id|ticket>` — attach a bank to the
    /// current session so its memories surface via auto-recall.
    ///
    /// Three argument shapes:
    /// * **Name** — must exist in the local bank index (created locally
    ///   or previously imported).
    /// * **DB ID** — resolved against the bank index; supports referring
    ///   to a bank without remembering its display name.
    /// * **DatabaseTicket** — bootstraps the bank from the issuing peer
    ///   first (default Write permission, matching `/memory import`),
    ///   then attaches the imported display name.
    ///
    /// We always store the resolved *display name* in
    /// `extension_settings_v2["memory"]["attached_banks"]` so auto-recall's
    /// name-based lookup against `memory_bank_index` works regardless of
    /// what shape the user typed.
    async fn attach_cmd(&self, arg: &str, ctx: &HookContext) -> ExtensionCommandOutcome {
        if arg.is_empty() {
            return ExtensionCommandOutcome::Error(
                "Usage: /memory attach <bank|db_id|ticket>".into(),
            );
        }

        let (bank_name, prelude): (String, Option<String>) =
            if let Ok(ticket) = arg.parse::<eidetica::sync::DatabaseTicket>() {
                match self
                    .import_bank_via_ticket(&ticket, crate::commands::CoOwnerPermission::Write)
                    .await
                {
                    Ok(ImportOutcome::Imported {
                        display_name,
                        db_id,
                    }) => (
                        display_name.clone(),
                        Some(format!(
                            "Imported memory bank '{display_name}' (DB {db_id}) via ticket. \
                             Now attaching to this session."
                        )),
                    ),
                    Ok(ImportOutcome::AlreadyLocal { display_name }) => (display_name, None),
                    Ok(ImportOutcome::Pending { request_id }) => {
                        return ExtensionCommandOutcome::Text(format!(
                            "Bootstrap request {request_id} pending the owner's approval. \
                             Re-run `/memory attach <ticket>` after they run \
                             `/sharing approve {request_id}`."
                        ));
                    }
                    Err(msg) => return ExtensionCommandOutcome::Error(msg),
                }
            } else {
                match self.resolve_bank(arg) {
                    Ok(entry) => (entry.display_name, None),
                    Err(msg) => {
                        return ExtensionCommandOutcome::Error(format!(
                            "{msg}, or pass an eidetica DatabaseTicket URL to import + attach \
                             in one step"
                        ));
                    }
                }
            };

        let attached = ctx
            .update_settings("memory", |settings| {
                if !settings.is_object() {
                    *settings = serde_json::json!({});
                }
                let object = settings.as_object_mut().expect("forced object");
                let banks = object
                    .entry("attached_banks")
                    .or_insert_with(|| serde_json::json!([]));
                if !banks.is_array() {
                    *banks = serde_json::json!([]);
                }
                let banks = banks.as_array_mut().expect("forced array");
                let bank = serde_json::Value::String(bank_name.clone());
                if banks.contains(&bank) {
                    return Ok(false);
                }
                banks.push(bank);
                Ok(true)
            })
            .await;
        match attached {
            Ok(false) => ExtensionCommandOutcome::Text(format!(
                "{}Bank '{bank_name}' is already attached to this session.",
                prelude.map(|p| format!("{p}\n")).unwrap_or_default()
            )),
            Ok(true) => ExtensionCommandOutcome::Text(format!(
                "{}Attached bank '{bank_name}' to this session. Auto-recall requires the responding Agent's own Read grant.",
                prelude.map(|p| format!("{p}\n")).unwrap_or_default()
            )),
            Err(e) => ExtensionCommandOutcome::Error(format!("Failed to persist: {e}")),
        }
    }
}

async fn detach_cmd(bank_name: &str, ctx: &HookContext) -> ExtensionCommandOutcome {
    if bank_name.is_empty() {
        return ExtensionCommandOutcome::Error("Usage: /memory detach <bank_name>".into());
    }

    let detached = ctx
        .update_settings("memory", |settings| {
            let Some(banks) = settings
                .get_mut("attached_banks")
                .and_then(|v| v.as_array_mut())
            else {
                return Ok(false);
            };
            let bank = serde_json::Value::String(bank_name.to_string());
            banks.retain(|v| v != &bank);
            Ok(true)
        })
        .await;
    match detached {
        Ok(false) => ExtensionCommandOutcome::Text(format!(
            "Bank '{bank_name}' is not attached to this session."
        )),
        Ok(true) => {
            ExtensionCommandOutcome::Text(format!("Detached bank '{bank_name}' from this session."))
        }
        Err(e) => ExtensionCommandOutcome::Error(format!("Failed to persist: {e}")),
    }
}

// ── Config sub-commands ────────────────────────────────────────────────

fn parse_config_target(args: &str) -> Result<(String, Option<&str>), String> {
    let words: Vec<_> = args.split_whitespace().collect();
    let flag = words.iter().position(|w| w.starts_with("--"));
    let (command, target) = match flag {
        None => (words.as_slice(), None),
        Some(i)
            if words[i] == "--agent" && i + 2 == words.len() && !words[i + 1].starts_with("--") =>
        {
            (&words[..i], Some(words[i + 1]))
        }
        _ => {
            return Err(
                "Usage: trailing --agent <hosted-name-or-id> required; unknown or misplaced flag"
                    .into(),
            );
        }
    };
    if command.is_empty() || command.iter().any(|w| w.starts_with("--")) {
        return Err("Invalid /memory config command or target".into());
    }
    Ok((command.join(" "), target))
}

async fn config_show_cmd(
    ctx: &HookContext,
    registry: &SessionRegistry,
    agent_index: &HostedIndex,
    target: Option<&str>,
) -> ExtensionCommandOutcome {
    let (db, agent) = match open_agent_db_for_cmd(ctx, registry, agent_index, target).await {
        Ok(result) => result,
        Err(e) => return e,
    };
    let config = load_auto_recall_config(&db).await;
    let banks_str = match &config.auto_recall_banks {
        Some(b) if b.is_empty() => "(none)".to_string(),
        Some(b) => b.join(", "),
        None => "(all attached)".to_string(),
    };
    ExtensionCommandOutcome::Text(format!(
        "Auto-recall config for {agent}:\n\
         ───────────────────────\n\
         auto_recall_enabled     = {}\n\
         auto_recall_max_entries = {}\n\
         auto_recall_max_chars   = {}\n\
         auto_recall_banks       = {}\n\
         ───────────────────────\n\
         /memory config set <key> <value>  to change\n\
         /memory config reset              to revert to defaults",
        config.auto_recall_enabled,
        config.auto_recall_max_entries,
        config.auto_recall_max_chars,
        banks_str,
    ))
}

async fn config_set_cmd(
    rest: &str,
    ctx: &HookContext,
    registry: &SessionRegistry,
    agent_index: &HostedIndex,
    target: Option<&str>,
) -> ExtensionCommandOutcome {
    let (key, value) = match rest.split_once(' ') {
        Some((k, v)) => (k.trim(), v.trim()),
        None => {
            return ExtensionCommandOutcome::Error(
                "Usage: /memory config set <key> <value>\n\
                 Keys: auto_recall_enabled (true|false), auto_recall_max_entries (1-20), \
                 auto_recall_max_chars (1-2000), auto_recall_banks (comma-separated names)"
                    .into(),
            );
        }
    };

    let (db, agent) = match open_agent_db_for_cmd(ctx, registry, agent_index, target).await {
        Ok(result) => result,
        Err(e) => return e,
    };
    let mut config = load_auto_recall_config(&db).await;

    // Pre-rename spellings are stored and reported under the canonical key.
    let key = match key {
        "max_entries" => "auto_recall_max_entries",
        "max_entry_chars" => "auto_recall_max_chars",
        other => other,
    };
    match key {
        "auto_recall_enabled" => match value.to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => config.auto_recall_enabled = true,
            "false" | "0" | "no" | "off" => config.auto_recall_enabled = false,
            _ => {
                return ExtensionCommandOutcome::Error(format!(
                    "Invalid value '{value}'. Use true or false."
                ));
            }
        },
        "auto_recall_max_entries" => match value.parse::<usize>() {
            Ok(n) if (1..=20).contains(&n) => config.auto_recall_max_entries = n,
            _ => {
                return ExtensionCommandOutcome::Error(format!(
                    "Invalid value '{value}'. Must be 1–20."
                ));
            }
        },
        "auto_recall_max_chars" => match value.parse::<usize>() {
            Ok(n) if (1..=2000).contains(&n) => config.auto_recall_max_chars = n,
            _ => {
                return ExtensionCommandOutcome::Error(format!(
                    "Invalid value '{value}'. Must be 1–2000."
                ));
            }
        },
        "auto_recall_banks" => {
            let banks: Vec<String> = value
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            config.auto_recall_banks = Some(banks);
        }
        _ => {
            return ExtensionCommandOutcome::Error(format!(
                "Unknown key '{key}'. Valid keys: auto_recall_enabled, auto_recall_max_entries, auto_recall_max_chars, auto_recall_banks"
            ));
        }
    }

    match save_auto_recall_config(&db, &config).await {
        Ok(()) => ExtensionCommandOutcome::Text(format!(
            "Set {key} = {value} for {agent}. Changes take effect next turn."
        )),
        Err(e) => ExtensionCommandOutcome::Error(format!("Failed to save config: {e}")),
    }
}

async fn config_reset_cmd(
    ctx: &HookContext,
    registry: &SessionRegistry,
    agent_index: &HostedIndex,
    target: Option<&str>,
) -> ExtensionCommandOutcome {
    let (db, agent) = match open_agent_db_for_cmd(ctx, registry, agent_index, target).await {
        Ok(result) => result,
        Err(e) => return e,
    };
    // Delete the key from meta — next load returns defaults
    let txn = match db.new_transaction().await {
        Ok(t) => t,
        Err(e) => return ExtensionCommandOutcome::Error(format!("Failed to open txn: {e}")),
    };
    let store = match txn.get_store::<DocStore>("meta").await {
        Ok(s) => s,
        Err(e) => return ExtensionCommandOutcome::Error(format!("Failed to open meta: {e}")),
    };
    match store.delete(AUTO_RECALL_CONFIG_KEY).await {
        Ok(_) => match txn.commit().await {
            Ok(_) => ExtensionCommandOutcome::Text(format!(
                "Auto-recall config for {agent} reset to defaults."
            )),
            Err(e) => ExtensionCommandOutcome::Error(format!("Failed to commit reset: {e}")),
        },
        Err(e) => ExtensionCommandOutcome::Error(format!("Failed to reset: {e}")),
    }
}

async fn open_agent_db_for_cmd(
    ctx: &HookContext,
    registry: &SessionRegistry,
    agent_index: &HostedIndex,
    target: Option<&str>,
) -> Result<(Database, String), ExtensionCommandOutcome> {
    let session = ctx.session.lock().await;
    let authorized = registry
        .authorized_hosted_agents(session.database(), agent_index)
        .await
        .map_err(|e| {
            ExtensionCommandOutcome::Error(format!("Cannot read session agent authorization: {e}"))
        })?;
    let entry = if let Some(target) = target {
        agent_index
            .find_by_name(target)
            .or_else(|| {
                eidetica::entry::ID::parse(target)
                    .ok()
                    .and_then(|id| agent_index.find_by_id(&id))
            })
            .ok_or_else(|| {
                ExtensionCommandOutcome::Error(format!("No hosted agent matches '{target}'"))
            })?
    } else {
        if authorized.len() > 1 {
            return Err(ExtensionCommandOutcome::Error(
                "Multiple agents authorized on this session; specify --agent <hosted-name-or-id>"
                    .into(),
            ));
        }
        agent_index.find_by_name(&ctx.agent_name).ok_or_else(|| {
            ExtensionCommandOutcome::Error(format!(
                "Agent '{}' has no Living Agent DB on this peer.",
                ctx.agent_name
            ))
        })?
    };
    drop(session);
    let agent_db = registry
        .open_agent_db(&entry.db_id, Some(&entry.pubkey))
        .await
        .map_err(|e| ExtensionCommandOutcome::Error(format!("Failed to open agent DB: {e}")))?
        .ok_or_else(|| {
            ExtensionCommandOutcome::Error(format!(
                "Peer holds no key for agent '{}' (DB {}).",
                ctx.agent_name, entry.db_id
            ))
        })?;
    Ok((agent_db.database().clone(), entry.display_name))
}

// ── Helpers ────────────────────────────────────────────────────────────

fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        "a" | "an"
            | "the"
            | "and"
            | "or"
            | "but"
            | "in"
            | "on"
            | "at"
            | "to"
            | "for"
            | "of"
            | "with"
            | "by"
            | "from"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "have"
            | "has"
            | "had"
            | "do"
            | "does"
            | "did"
            | "will"
            | "would"
            | "could"
            | "should"
            | "may"
            | "might"
            | "can"
            | "shall"
            | "i"
            | "me"
            | "my"
            | "we"
            | "us"
            | "our"
            | "you"
            | "your"
            | "he"
            | "she"
            | "it"
            | "its"
            | "they"
            | "them"
            | "their"
            | "this"
            | "that"
            | "these"
            | "those"
            | "not"
            | "no"
            | "if"
            | "then"
            | "else"
            | "when"
            | "where"
            | "how"
            | "what"
            | "which"
            | "who"
            | "whom"
            | "so"
            | "as"
            | "just"
            | "very"
            | "really"
            | "about"
            | "also"
            | "into"
            | "up"
            | "out"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentRegistry;
    use crate::agent_db::{AgentDbConfig, AgentMeta};
    use crate::hosted_index::DbEntry;
    use crate::session::SessionRegistry;
    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};

    /// Build a MemoryCommand wired to an in-memory eidetica instance plus
    /// empty hosted indices. Returns the command and the registry so
    /// tests can seed agents/banks through the command itself.
    async fn fixture() -> (Instance, Arc<SessionRegistry>, MemoryCommand) {
        let backend = InMemory::new();
        let (instance, user) = Instance::create_backend(
            Box::new(backend),
            NewAccount::with_password("test", "test-password"),
        )
        .await
        .unwrap();
        let agents = Arc::new(AgentRegistry::with_default_agent());
        let registry = Arc::new(
            SessionRegistry::new(instance.clone(), user, agents)
                .await
                .unwrap(),
        );
        let agent_index = HostedIndex::empty("agent");
        let memory_bank_index = HostedIndex::empty("bank");
        let cmd = MemoryCommand {
            registry: registry.clone(),
            agent_index,
            memory_bank_index,
        };
        (instance, registry, cmd)
    }

    /// Provision an agent through the registry and register it with the
    /// command's agent_index. Mirrors what `/agent new` would do.
    async fn seed_agent(registry: &SessionRegistry, cmd: &MemoryCommand, name: &str) {
        let (agent_db, pubkey) = registry
            .create_new_agent_db(
                name,
                &AgentDbConfig::default(),
                &AgentMeta {
                    display_name: Some(name.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        cmd.agent_index.register(DbEntry {
            db_id: agent_db.id(),
            display_name: name.into(),
            pubkey,
        });
    }

    async fn seed_legacy_agent(registry: &SessionRegistry, cmd: &MemoryCommand, name: &str) {
        let (db, pubkey) = crate::agent_db::create_legacy_agent_fixture(
            &mut *registry.user_for_tests().await,
            name,
            &AgentDbConfig::default(),
            &AgentMeta::default(),
        )
        .await
        .unwrap();
        cmd.agent_index.register(DbEntry {
            db_id: db.id(),
            display_name: name.into(),
            pubkey,
        });
    }

    fn assert_text(outcome: ExtensionCommandOutcome, needle: &str) {
        match outcome {
            ExtensionCommandOutcome::Text(s) => {
                assert!(s.contains(needle), "expected `{needle}` in `{s}`");
            }
            ExtensionCommandOutcome::Error(e) => panic!("unexpected error: {e}"),
        }
    }

    fn assert_error(outcome: ExtensionCommandOutcome, needle: &str) {
        match outcome {
            ExtensionCommandOutcome::Error(e) => {
                assert!(e.contains(needle), "expected `{needle}` in error `{e}`");
            }
            ExtensionCommandOutcome::Text(s) => panic!("expected error, got: {s}"),
        }
    }

    #[tokio::test]
    async fn new_cmd_creates_and_registers_bank() {
        let (_i, _r, cmd) = fixture().await;
        assert_text(cmd.new_cmd("patrick notes about Patrick").await, "patrick");
        let banks = cmd.memory_bank_index.list();
        assert_eq!(banks.len(), 1);
        assert_eq!(banks[0].display_name, "patrick");
    }

    #[tokio::test]
    async fn new_cmd_rejects_duplicate_name() {
        let (_i, _r, cmd) = fixture().await;
        cmd.new_cmd("patrick").await;
        assert_error(cmd.new_cmd("patrick").await, "already exists");
    }

    #[tokio::test]
    async fn new_for_rejects_bad_targets_and_alias_collisions_before_creation() {
        let (_, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        seed_agent(&registry, &cmd, "beta").await;
        let alpha = cmd.agent_index.find_by_name("alpha").unwrap();
        let beta = cmd.agent_index.find_by_name("beta").unwrap();
        cmd.agent_index.register(DbEntry {
            display_name: "alpha".into(),
            ..beta.clone()
        });
        let db = cmd.open_grant_agent(&alpha).await.unwrap();
        let existing = MemoryBankRef {
            name: "already-used".into(),
            db_id: beta.db_id.to_string(),
            permission: BankPermission::Read,
        };
        db.attach_memory_bank(existing.clone()).await.unwrap();
        let roots = registry.user_lock().await.databases().await.unwrap().len();
        assert_error(cmd.new_for_cmd("alpha").await, "Usage:");
        assert_error(cmd.new_for_cmd("missing notes").await, "No hosted agent");
        assert_error(
            cmd.new_for_cmd("alpha notes").await,
            "multiple hosted agent",
        );
        assert_error(
            cmd.new_for_cmd(&format!("{} already-used", alpha.db_id))
                .await,
            "already has a memory bank reference",
        );
        assert!(cmd.memory_bank_index.is_empty());
        assert_eq!(
            registry.user_lock().await.databases().await.unwrap().len(),
            roots
        );
        assert_eq!(
            db.list_memory_banks().await.unwrap()[0].db_id,
            existing.db_id
        );
    }

    #[tokio::test]
    async fn new_for_keeps_the_created_bank_when_the_agent_reference_is_read_only() {
        use eidetica::auth::types::{AuthKey, SigKey};

        let (_, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        let owner = cmd.agent_index.find_by_name("alpha").unwrap();
        let db = cmd.open_grant_agent(&owner).await.unwrap();
        let reader = registry
            .user_for_tests()
            .await
            .add_private_key(Some("reader"))
            .await
            .unwrap();
        let tx = db.database().new_transaction().await.unwrap();
        tx.get_settings()
            .unwrap()
            .set_auth_key(&reader, AuthKey::active(None, Permission::Read))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        registry
            .user_for_tests()
            .await
            .map_key(&reader, &owner.db_id, SigKey::from_pubkey(&reader))
            .await
            .unwrap();
        cmd.agent_index.register(DbEntry {
            pubkey: reader.clone(),
            ..owner.clone()
        });

        let outcome = cmd.new_for_cmd("alpha notes").await;
        let bank = cmd.memory_bank_index.find_by_name("notes").unwrap();
        assert_error(
            outcome,
            &format!("/memory grant {} {} write", bank.db_id, owner.db_id),
        );
        assert!(db.list_memory_banks().await.unwrap().is_empty());
        let acting_reader = cmd.agent_index.find_by_name("alpha").unwrap();
        assert!(
            registry
                .open_agent_bank(&acting_reader, &bank.db_id, Permission::Read)
                .await
                .is_err()
        );
        assert_error(cmd.new_for_cmd("alpha notes").await, "already exists");

        cmd.agent_index.register(owner.clone());
        assert_text(
            cmd.grant_cmd(&format!("{} {} write", bank.db_id, owner.db_id))
                .await,
            "Write",
        );
        assert_eq!(
            db.list_memory_banks().await.unwrap()[0].db_id,
            bank.db_id.to_string()
        );
    }

    #[tokio::test]
    async fn list_cmd_shows_created_banks() {
        let (_i, _r, cmd) = fixture().await;
        assert_text(cmd.list_cmd().await, "No memory banks");
        for name in ["patrick", "projects"] {
            cmd.new_cmd(name).await;
        }
        match cmd.list_cmd().await {
            ExtensionCommandOutcome::Text(s) => {
                assert!(s.contains("patrick"), "missing patrick: {s}");
                assert!(s.contains("projects"), "missing projects: {s}");
            }
            ExtensionCommandOutcome::Error(e) => panic!("unexpected error: {e}"),
        }
    }

    #[tokio::test]
    async fn delete_cmd_unregisters_but_preserves_db() {
        let (_i, registry, cmd) = fixture().await;
        cmd.new_cmd("patrick").await;
        let db_id = cmd.memory_bank_index.find_by_name("patrick").unwrap().db_id;

        assert_text(cmd.delete_cmd("patrick").await, "Deleted");
        assert!(cmd.memory_bank_index.find_by_name("patrick").is_none());

        // DB itself is still openable (archive preserved).
        assert!(
            registry
                .open_memory_bank(&db_id, None)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn delete_cmd_unknown_errors() {
        let (_i, _r, cmd) = fixture().await;
        assert_error(cmd.delete_cmd("ghost").await, "No hosted memory bank");
    }

    #[tokio::test]
    async fn grant_cmd_writes_auth_and_ref() {
        let (_i, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        cmd.new_cmd("patrick").await;
        let agent_db_id = cmd.agent_index.find_by_name("alpha").unwrap().db_id;
        let bank_db_id = cmd.memory_bank_index.find_by_name("patrick").unwrap().db_id;

        match cmd.grant_cmd("patrick alpha write").await {
            ExtensionCommandOutcome::Text(s) => {
                assert!(s.contains("patrick"));
                assert!(s.contains("Write"));
            }
            ExtensionCommandOutcome::Error(e) => panic!("unexpected: {e}"),
        }

        let agent_db = registry
            .open_agent_db(&agent_db_id, None)
            .await
            .unwrap()
            .unwrap();
        let banks = agent_db.list_memory_banks().await.unwrap();
        assert_eq!(banks.len(), 1);
        assert_eq!(banks[0].name, "patrick");
        assert_eq!(banks[0].db_id, bank_db_id.to_string());
        assert_eq!(banks[0].permission, crate::agent_db::BankPermission::Write);
    }

    #[tokio::test]
    async fn revoke_cmd_reverses_grant() {
        let (_i, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        cmd.new_cmd("patrick").await;
        let agent_db_id = cmd.agent_index.find_by_name("alpha").unwrap().db_id;
        cmd.grant_cmd("patrick alpha read").await;

        let agent_db = registry
            .open_agent_db(&agent_db_id, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(agent_db.list_memory_banks().await.unwrap().len(), 1);

        assert_text(cmd.revoke_cmd("patrick alpha").await, "Revoked");

        let agent_db = registry
            .open_agent_db(&agent_db_id, None)
            .await
            .unwrap()
            .unwrap();
        assert!(agent_db.list_memory_banks().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn share_cmd_unknown_bank_errors() {
        let (_i, _r, cmd) = fixture().await;
        assert_error(cmd.share_cmd("ghost").await, "No hosted memory bank");
    }

    #[tokio::test]
    async fn import_cmd_rejects_invalid_ticket() {
        let (_i, _r, cmd) = fixture().await;
        // Sync may or may not be enabled in the fixture; either path surfaces
        // a clean Error.
        match cmd.import_cmd("not-a-ticket").await {
            ExtensionCommandOutcome::Error(e) => {
                assert!(
                    e.contains("Invalid ticket") || e.contains("Sync not enabled"),
                    "got {e}"
                );
            }
            ExtensionCommandOutcome::Text(s) => panic!("expected error, got: {s}"),
        }
    }

    #[tokio::test]
    async fn grant_cmd_unknown_bank_errors() {
        let (_i, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        assert_error(
            cmd.grant_cmd("nope alpha read").await,
            "No hosted memory bank",
        );
    }

    /// Bank-name resolution is duplicated against the agent path — make
    /// sure the wrong index isn't accepted by mistake.
    #[tokio::test]
    async fn grant_cmd_bank_and_agent_indices_are_disjoint() {
        let (_i, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        // No bank named "alpha" exists, even though an agent does.
        assert_error(
            cmd.grant_cmd("alpha alpha write").await,
            "No hosted memory bank",
        );
    }

    #[tokio::test]
    async fn new_cmd_rejects_empty_name() {
        let (_i, _r, cmd) = fixture().await;
        assert_error(cmd.new_cmd("").await, "name required");
    }

    #[tokio::test]
    async fn grant_cmd_rejects_bad_permission() {
        let (_i, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        cmd.new_cmd("patrick").await;
        assert_error(
            cmd.grant_cmd("patrick alpha wat").await,
            "Unknown permission",
        );
    }

    /// A persistent grant recorded in the native Table alone (no session
    /// attachment) must feed agent-wide auto-recall, and must stop doing so
    /// once revoked.
    #[tokio::test]
    async fn table_granted_bank_contributes_to_agent_wide_auto_recall() {
        let (_i, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        cmd.new_cmd("granted").await;
        // Persistent agent-wide grant through the ordinary native Table
        // path (/memory grant → AgentDb::attach_memory_bank).
        cmd.grant_cmd("granted alpha write").await;
        let access = access_for(&cmd);
        for error in [
            access
                .remember("alpha", "lighthouse", "do not write", MemoryScope::Agent)
                .await
                .unwrap_err(),
            access
                .search("alpha", "lighthouse", MemoryScope::Agent)
                .await
                .unwrap_err(),
        ] {
            assert!(error.to_string().contains("no self memory"), "{error}");
        }
        access
            .remember(
                "alpha",
                "lighthouse",
                "zephyr-lantern-sentinel marks the lighthouse",
                MemoryScope::Bank {
                    name: "granted".into(),
                },
            )
            .await
            .unwrap();

        let caller = cmd.agent_index.find_by_name("alpha").unwrap();
        let agent = cmd.open_grant_agent(&caller).await.unwrap();
        // A row in the old table (e.g. from an older binary) is not a self
        // source for a new Agent, even when the query would match it.
        write_memory_entry(
            agent.database(),
            MemoryEntry {
                key: "lighthouse".into(),
                value: "never include this legacy row".into(),
                timestamp: chrono::Utc::now(),
                tags: vec![],
            },
            None,
            None,
        )
        .await
        .unwrap();
        let cfg = AutoRecallConfig {
            auto_recall_banks: Some(vec!["granted".into()]),
            ..Default::default()
        };
        save_auto_recall_config(agent.database(), &cfg)
            .await
            .unwrap();
        let tail = MemoryContextTail {
            registry: registry.clone(),
            agent_index: cmd.agent_index.clone(),
            memory_bank_index: cmd.memory_bank_index.clone(),
            embedder: None,
            // No per-session attachment: the grant alone must drive recall.
            session_attached_banks: vec!["absent".into()],
        };
        let recent = vec!["what about the lighthouse".into()];
        let call = crate::extension::caps::ContextTailCall {
            agent_name: "alpha",
            agent_identity: Some(&caller),
            recent_message_text: &recent,
            session_db_id: Some("synthetic-session".into()),
            request_id: Some("synthetic-request"),
        };
        let text = tail.context_tail(&call).await.unwrap();
        let text = text.unwrap_or_default();
        println!("TABLE_GRANT_RECALL {text}");
        assert!(text.contains("zephyr-lantern-sentinel"), "{text}");
        assert!(text.contains("(from bank: granted)"), "{text}");
        assert!(!text.contains("never include this legacy row"), "{text}");

        // Revoked-reference control: after revoke the sentinel content
        // must be absent.
        assert_text(cmd.revoke_cmd("granted alpha").await, "granted");
        let revoked = tail.context_tail(&call).await.unwrap().unwrap_or_default();
        println!("TABLE_GRANT_REVOKED {revoked}");
        assert!(
            !revoked.contains("zephyr-lantern-sentinel"),
            "revoked grant must not recall bank content: {revoked}"
        );
    }

    // ── MemoryAccess cap: scope plumbing ─────────────────────────────

    /// Build a MemoryAccess provider over the same registry/indices that
    /// the command fixture uses, so a single test can populate via the
    /// command surface and then assert via the cap.
    fn access_for(cmd: &MemoryCommand) -> MemoryAccessImpl {
        MemoryAccessImpl {
            registry: cmd.registry.clone(),
            agent_index: cmd.agent_index.clone(),
            memory_bank_index: cmd.memory_bank_index.clone(),
            embedder: None,
        }
    }

    async fn seed_bank(cmd: &MemoryCommand, name: &str, key: &str, value: &str) -> DbEntry {
        assert_text(cmd.new_cmd(name).await, name);
        let bank = cmd.memory_bank_index.find_by_name(name).unwrap();
        let owner = cmd
            .registry
            .open_memory_bank(&bank.db_id, Some(&bank.pubkey))
            .await
            .unwrap()
            .unwrap();
        write_memory_entry(
            owner.database(),
            MemoryEntry {
                key: key.into(),
                value: value.into(),
                timestamp: chrono::Utc::now(),
                tags: vec![],
            },
            None,
            None,
        )
        .await
        .unwrap();
        bank
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_bank_batch_is_visible_to_native_recall() {
        use chaz_memory_store::{MemoryChanges, MemoryUpsert, apply_batch, memory_table};
        use eidetica::{
            account::AccountSigner, auth::crypto::generate_keypair, service::ServiceServer,
            store::Table,
        };
        use std::os::unix::fs::PermissionsExt;

        let (instance, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        assert_text(cmd.new_cmd("mirror").await, "mirror");
        assert_text(cmd.grant_cmd("mirror alpha read").await, "mirror");
        let bank = cmd.memory_bank_index.find_by_name("mirror").unwrap();
        let owner = registry
            .open_memory_bank(&bank.db_id, Some(&bank.pubkey))
            .await
            .unwrap()
            .unwrap();
        let owner = owner.database();

        // Write the old wire shape, without using the new Rust type to seed it.
        let tx = owner.new_transaction().await.unwrap();
        let old = tx
            .get_store::<Table<serde_json::Value>>("memory")
            .await
            .unwrap();
        let fixed = "2025-01-02T03:04:05Z";
        for (id, key, value, tagged) in [
            ("note:v1:0000", "lighthouse source", "amberbeacon", true),
            ("note:v1:0001", "lighthouse obsolete", "fossilbeacon", true),
            ("note:v1:0002", "lighthouse constant", "steadybeacon", true),
            ("manual", "lighthouse manual", "independentbeacon", false),
        ] {
            let mut row = serde_json::json!({"key": key, "value": value, "timestamp": fixed});
            if tagged {
                row["tags"] = serde_json::json!(["note-import-v1", "sha256:old"]);
            }
            old.set(id, row).await.unwrap();
        }
        tx.commit().await.unwrap();

        let (key, pubkey) = generate_keypair();
        registry
            .grant_on_memory_bank(
                &bank.db_id,
                &pubkey,
                "source writer",
                crate::agent_db::BankPermission::Write,
            )
            .await
            .unwrap();
        let signer = AccountSigner::new(bank.db_id.clone(), key);
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("service.sock");
        let (shutdown, receiver) = tokio::sync::watch::channel(());
        let service = ServiceServer::bind(instance, &socket).await.unwrap();
        let service = tokio::spawn(service.run(receiver));
        let connection = signer
            .connect(format!("unix://{}", socket.display()))
            .await
            .unwrap();
        let writer = signer
            .open_database(&connection, &bank.db_id)
            .await
            .unwrap();

        let caller = cmd.agent_index.find_by_name("alpha").unwrap();
        let tail = MemoryContextTail {
            registry: registry.clone(),
            agent_index: cmd.agent_index.clone(),
            memory_bank_index: cmd.memory_bank_index.clone(),
            embedder: None,
            session_attached_banks: vec!["mirror".into()],
        };
        let recent = vec!["lighthouse".into()];
        let call = crate::extension::caps::ContextTailCall {
            agent_name: "alpha",
            agent_identity: Some(&caller),
            recent_message_text: &recent,
            session_db_id: None,
            request_id: None,
        };
        // Raise only the fixture limit so every sentinel can be checked together.
        let agent = registry
            .open_agent_db(&caller.db_id, Some(&caller.pubkey))
            .await
            .unwrap()
            .unwrap();
        let mut config = load_auto_recall_config(agent.database()).await;
        config.auto_recall_max_entries = 10;
        save_auto_recall_config(agent.database(), &config)
            .await
            .unwrap();
        let before = tail.context_tail(&call).await.unwrap().unwrap();
        assert!(
            before.contains("amberbeacon") && before.contains("fossilbeacon"),
            "{before}"
        );

        let upserts = [
            MemoryUpsert {
                id: "note:v1:0000".into(),
                key: "lighthouse source".into(),
                value: "violetbeacon".into(),
                tags: vec!["note-import-v1".into(), "sha256:new".into()],
            },
            MemoryUpsert {
                id: "note:v1:0002".into(),
                key: "lighthouse constant".into(),
                value: "steadybeacon".into(),
                tags: vec!["note-import-v1".into(), "sha256:old".into()],
            },
            MemoryUpsert {
                id: "note:v1:0003".into(),
                key: "lighthouse new".into(),
                value: "verdantbeacon".into(),
                tags: vec!["note-import-v1".into(), "sha256:new".into()],
            },
        ];
        let deletes = vec!["note:v1:0001".into()];
        assert_eq!(
            apply_batch(&writer, &upserts, &deletes).await.unwrap(),
            MemoryChanges {
                inserted: 1,
                updated: 1,
                removed: 1
            }
        );
        let tx = owner.new_transaction().await.unwrap();
        let table = memory_table(&tx).await.unwrap();
        let changed = table.get("note:v1:0000").await.unwrap();
        assert_eq!(changed.tags, ["note-import-v1", "sha256:new"]);
        assert_ne!(
            changed.timestamp.to_rfc3339(),
            table
                .get("note:v1:0002")
                .await
                .unwrap()
                .timestamp
                .to_rfc3339()
        );
        assert_eq!(
            table.get("note:v1:0002").await.unwrap().timestamp,
            fixed.parse::<chrono::DateTime<chrono::Utc>>().unwrap()
        );
        let manual = table.get("manual").await.unwrap();
        assert_eq!(manual.value, "independentbeacon");
        assert!(manual.tags.is_empty());
        let tips = owner.snapshot().await.unwrap();
        assert_eq!(
            apply_batch(&writer, &upserts, &deletes).await.unwrap(),
            MemoryChanges::default()
        );
        assert_eq!(owner.snapshot().await.unwrap(), tips);

        let after = tail.context_tail(&call).await.unwrap().unwrap();
        for sentinel in [
            "violetbeacon",
            "verdantbeacon",
            "steadybeacon",
            "independentbeacon",
            "(from bank: mirror)",
        ] {
            assert!(after.contains(sentinel), "{after}");
        }
        assert!(
            !after.contains("amberbeacon") && !after.contains("fossilbeacon"),
            "{after}"
        );
        let access = access_for(&cmd);
        let scope = MemoryScope::Bank {
            name: "mirror".into(),
        };
        assert!(
            !access
                .search("alpha", "lighthouse", scope.clone())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            access
                .remember("alpha", "denied", "must not write", scope.clone())
                .await
                .is_err()
        );
        assert_eq!(owner.snapshot().await.unwrap(), tips);

        // Agent access and importer access have separate revocation controls.
        assert_text(cmd.revoke_cmd("mirror alpha").await, "mirror");
        let without_reader = tail.context_tail(&call).await.unwrap().unwrap_or_default();
        assert!(!without_reader.contains("violetbeacon"));
        assert_eq!(
            apply_batch(&writer, &[], &["note:v1:0003".into()])
                .await
                .unwrap()
                .removed,
            1
        );
        registry
            .revoke_on_memory_bank(&bank.db_id, &pubkey)
            .await
            .unwrap();
        let revoked_tips = owner.snapshot().await.unwrap();
        assert!(apply_batch(&writer, &upserts, &deletes).await.is_err());
        assert_eq!(owner.snapshot().await.unwrap(), revoked_tips);
        drop(shutdown);
        service.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn typed_native_recall_preserves_budgets_sources_disabled_and_ephemeral_default() {
        let (_i, registry, cmd) = fixture().await;
        seed_legacy_agent(&registry, &cmd, "alpha").await;
        let access = access_for(&cmd);
        access
            .remember("alpha", "color", &"teal ".repeat(100), MemoryScope::Agent)
            .await
            .unwrap();
        access
            .remember(
                "alpha",
                "color-two",
                &"teal second ".repeat(100),
                MemoryScope::Agent,
            )
            .await
            .unwrap();
        cmd.new_cmd("eligible").await;
        cmd.grant_cmd("eligible alpha write").await;
        access
            .remember(
                "alpha",
                "color-bank",
                "teal eligible bank",
                MemoryScope::Bank {
                    name: "eligible".into(),
                },
            )
            .await
            .unwrap();
        let attached = seed_bank(&cmd, "attached", "color", "teal attached bank").await;
        let own = cmd.agent_index.find_by_name("alpha").unwrap();
        let tail = MemoryContextTail {
            registry: registry.clone(),
            agent_index: cmd.agent_index.clone(),
            memory_bank_index: cmd.memory_bank_index.clone(),
            embedder: None,
            session_attached_banks: vec!["eligible".into(), "attached".into(), "absent".into()],
        };
        let recent = vec!["color teal".into()];
        let call = crate::extension::caps::ContextTailCall {
            agent_name: "alpha",
            agent_identity: Some(&own),
            recent_message_text: &recent,
            session_db_id: Some("synthetic-session".into()),
            request_id: Some("synthetic-request"),
        };
        let unbounded = tail.context_tail(&call).await.unwrap().unwrap();
        println!("NATIVE_SESSION_BANK {unbounded}");
        assert!(unbounded.contains("eligible bank"));
        assert!(unbounded.contains(&"teal ".repeat(10)));
        assert!(!unbounded.contains("teal attached bank"));
        // Only native bank Auth changes; the same session instance and
        // attachment list stay in use, without any per-Agent bank reference.
        registry
            .grant_on_memory_bank(
                &attached.db_id,
                &own.pubkey,
                "alpha",
                crate::agent_db::BankPermission::Read,
            )
            .await
            .unwrap();
        let text = tail.context_tail(&call).await.unwrap().unwrap();
        assert!(text.contains("teal attached bank"), "{text}");
        let name_only = crate::extension::caps::ContextTailCall {
            agent_identity: None,
            session_db_id: call.session_db_id.clone(),
            ..call
        };
        let text = tail.context_tail(&name_only).await.unwrap().unwrap();
        assert!(!text.contains("from bank:"), "{text}");
        registry
            .revoke_on_memory_bank(&attached.db_id, &own.pubkey)
            .await
            .unwrap();
        let text = tail.context_tail(&call).await.unwrap().unwrap();
        assert!(!text.contains("teal attached bank"), "{text}");
        let adb = registry
            .open_agent_db(&own.db_id, Some(&own.pubkey))
            .await
            .unwrap()
            .unwrap();
        let config = AutoRecallConfig {
            auto_recall_max_entries: 1,
            auto_recall_max_chars: 32,
            auto_recall_banks: Some(vec![]),
            ..Default::default()
        };
        save_auto_recall_config(adb.database(), &config)
            .await
            .unwrap();
        let text = tail.context_tail(&call).await.unwrap().unwrap();
        assert!(text.contains("teal"));
        assert_eq!(
            text.lines().filter(|line| line.starts_with("- **")).count(),
            1
        );
        assert!(!text.contains(&"teal second ".repeat(10)));
        assert!(!text.contains("eligible bank"));
        assert!(!text.contains(&"teal ".repeat(10)));
        assert!(!text.contains("attached bank"));
        assert!(!text.contains("absent"));
        println!("NATIVE_RECALL_CAPPED {text}");
        let mut config = config;
        config.auto_recall_enabled = false;
        save_auto_recall_config(adb.database(), &config)
            .await
            .unwrap();
        assert!(tail.context_tail(&call).await.unwrap().is_none());
        let missing = crate::extension::caps::ContextTailCall {
            agent_name: "not-held",
            ..call
        };
        assert!(tail.context_tail(&missing).await.unwrap().is_none());
        // Migration intentionally does not install a durable contributor endpoint.
        let instance = MemoryInstance {
            manifest: MemoryExtension::new(registry, cmd.agent_index, cmd.memory_bank_index, None)
                .manifest(),
            context_tail: Arc::new(tail),
        };
        assert!(
            crate::extension::ExtensionInstance::durable_context_contributor(&instance).is_none()
        );
    }

    #[tokio::test]
    async fn memory_access_agent_scope_reads_and_writes_own_memory() {
        let (_i, registry, cmd) = fixture().await;
        seed_legacy_agent(&registry, &cmd, "alpha").await;
        let access = access_for(&cmd);

        access
            .remember("alpha", "color", "teal", MemoryScope::Agent)
            .await
            .unwrap();
        let hits = access
            .search("alpha", "color", MemoryScope::Agent)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "color");
        assert_eq!(hits[0].value, "teal");
        assert!(hits[0].bank.is_none(), "agent scope hits carry no bank");
        assert!(hits[0].score > 0.0, "score should propagate");
    }

    #[tokio::test]
    async fn memory_access_bank_scope_requires_current_direct_read_and_tags_hits() {
        let (_i, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        let bank = seed_bank(&cmd, "shared", "passphrase", "purple-narwhal-quartz").await;
        let access = access_for(&cmd);
        let scope = MemoryScope::Bank {
            name: "shared".into(),
        };
        assert!(
            access
                .search("alpha", "passphrase", scope.clone())
                .await
                .is_err()
        );
        assert_text(cmd.grant_cmd("shared alpha read").await, "Read");
        assert!(
            access
                .remember("alpha", "cannot-write", "read only", scope.clone())
                .await
                .is_err()
        );
        let hits = access
            .search("alpha", "passphrase", scope.clone())
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].value, "purple-narwhal-quartz");
        assert_eq!(
            hits[0].bank.as_deref(),
            Some("shared"),
            "bank scope hits carry the bank label"
        );
        let actor = cmd.agent_index.find_by_name("alpha").unwrap();
        registry
            .revoke_on_memory_bank(&bank.db_id, &actor.pubkey)
            .await
            .unwrap();
        assert!(access.search("alpha", "passphrase", scope).await.is_err());
    }

    #[tokio::test]
    async fn memory_access_agent_scope_unknown_agent_errors() {
        let (_i, _r, cmd) = fixture().await;
        let access = access_for(&cmd);
        let err = access
            .search("ghost", "anything", MemoryScope::Agent)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("agent not found"), "got {err}");
    }

    // ── /memory attach: ticket / name / DB ID resolution ─────────────

    async fn attach_via_dispatcher(cmd: &MemoryCommand, arg: &str) -> ExtensionCommandOutcome {
        // Build a HookContext bound to a real session DB so the
        // attach handler's get_settings/set_settings have somewhere to
        // land.
        use crate::session::Session;
        use crate::types::ConversationId;
        use std::sync::Arc;
        use tokio::sync::Mutex as TokioMutex;
        let (_conv, session_db) = cmd.registry.create_session(Some("test")).await.unwrap();
        let session = Arc::new(TokioMutex::new(
            Session::new(ConversationId(session_db.root_id().to_string()), session_db).await,
        ));
        let ctx = HookContext {
            agent_name: "alpha".to_string(),
            model: None,
            call_depth: 0,
            session,
            active_extensions: std::collections::HashSet::new(),
            routine_engine: None,
        };
        cmd.attach_cmd(arg, &ctx).await
    }

    #[tokio::test]
    async fn attach_cmd_resolves_name() {
        let (_i, _r, cmd) = fixture().await;
        cmd.new_cmd("patrick").await;
        assert_text(
            attach_via_dispatcher(&cmd, "patrick").await,
            "Attached bank 'patrick'",
        );
    }

    #[tokio::test]
    async fn attach_cmd_resolves_db_id() {
        let (_i, _r, cmd) = fixture().await;
        cmd.new_cmd("patrick").await;
        let db_id = cmd
            .memory_bank_index
            .find_by_name("patrick")
            .unwrap()
            .db_id
            .to_string();
        // Attach by raw DB ID — should resolve to the display name and
        // attach as 'patrick'.
        assert_text(
            attach_via_dispatcher(&cmd, &db_id).await,
            "Attached bank 'patrick'",
        );
    }

    #[tokio::test]
    async fn attach_cmd_unknown_arg_suggests_ticket() {
        let (_i, _r, cmd) = fixture().await;
        match attach_via_dispatcher(&cmd, "ghost-bank").await {
            ExtensionCommandOutcome::Error(msg) => {
                assert!(
                    msg.contains("No hosted memory bank") && msg.contains("DatabaseTicket"),
                    "error should mention ticket fallback: {msg}"
                );
            }
            ExtensionCommandOutcome::Text(s) => panic!("expected error, got: {s}"),
        }
    }

    #[tokio::test]
    async fn attach_cmd_idempotent_on_repeat() {
        let (_i, _r, cmd) = fixture().await;
        cmd.new_cmd("patrick").await;
        // Use the same session for both calls so we exercise the
        // "already attached" branch.
        use crate::session::Session;
        use crate::types::ConversationId;
        use std::sync::Arc;
        use tokio::sync::Mutex as TokioMutex;
        let (_conv, session_db) = cmd.registry.create_session(Some("t")).await.unwrap();
        let session = Arc::new(TokioMutex::new(
            Session::new(ConversationId(session_db.root_id().to_string()), session_db).await,
        ));
        let ctx = HookContext {
            agent_name: "alpha".to_string(),
            model: None,
            call_depth: 0,
            session,
            active_extensions: std::collections::HashSet::new(),
            routine_engine: None,
        };
        ctx.set_settings("memory", serde_json::json!({"enabled":false,"limit":7}))
            .await
            .unwrap();
        cmd.attach_cmd("patrick", &ctx).await;
        match cmd.attach_cmd("patrick", &ctx).await {
            ExtensionCommandOutcome::Text(s) => {
                assert!(s.contains("already attached"), "got {s}");
            }
            ExtensionCommandOutcome::Error(e) => panic!("unexpected: {e}"),
        }
        assert_text(detach_cmd("patrick", &ctx).await, "Detached bank");
        assert_eq!(
            ctx.get_settings("memory").await,
            serde_json::json!({"enabled":false,"limit":7,"attached_banks":[]})
        );
    }

    // ── /memory config: auto_recall_max_chars ────────────────────────────────

    // ── /memory config set: unknown-key warning ────────────────────────────

    async fn config_set_via_cmd(cmd: &MemoryCommand, rest: &str) -> ExtensionCommandOutcome {
        // config_set_cmd needs a session-bound HookContext for the
        // agent-DB lookup, like attach_via_dispatcher above.
        use crate::session::Session;
        use crate::types::ConversationId;
        use std::sync::Arc;
        use tokio::sync::Mutex as TokioMutex;
        let (_conv, session_db) = cmd.registry.create_session(Some("test")).await.unwrap();
        let session = Arc::new(TokioMutex::new(
            Session::new(ConversationId(session_db.root_id().to_string()), session_db).await,
        ));
        let ctx = HookContext {
            agent_name: "alpha".to_string(),
            model: None,
            call_depth: 0,
            session,
            active_extensions: std::collections::HashSet::new(),
            routine_engine: None,
        };
        config_set_cmd(rest, &ctx, &cmd.registry, &cmd.agent_index, None).await
    }

    #[tokio::test]
    async fn config_set_unknown_key_lists_valid_keys() {
        let (_i, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        // Old aliases remain accepted and are stored under their canonical names.
        for (old, expected) in [
            ("max_entries 5", "Set auto_recall_max_entries = 5"),
            ("max_entry_chars 200", "Set auto_recall_max_chars = 200"),
        ] {
            assert_text(config_set_via_cmd(&cmd, old).await, expected);
        }

        // Genuine unknown keys still warn and list the canonical names.
        match config_set_via_cmd(&cmd, "bogus 1").await {
            ExtensionCommandOutcome::Error(msg) => {
                assert!(msg.contains("Unknown key"), "missing warning: {msg}");
                assert!(
                    msg.contains("auto_recall_max_entries")
                        && msg.contains("auto_recall_max_chars"),
                    "warning must list new key names: {msg}"
                );
            }
            ExtensionCommandOutcome::Text(s) => panic!("expected error, got: {s}"),
        }

        // The canonical names remain accepted.
        assert_text(
            config_set_via_cmd(&cmd, "auto_recall_max_entries 5").await,
            "Set auto_recall_max_entries = 5",
        );
    }

    #[test]
    fn config_target_parser_rejects_misplaced_and_invalid_flags() {
        assert_eq!(
            parse_config_target("config show --agent alpha").unwrap(),
            ("config show".into(), Some("alpha"))
        );
        for input in [
            "config show --agent",
            "config --bogus alpha",
            "config show --agent alpha extra",
            "config set --agent alpha auto_recall_enabled false",
            "config show --agent --bogus",
        ] {
            assert!(parse_config_target(input).is_err(), "accepted {input}");
        }
    }

    #[tokio::test]
    async fn config_targeting_uses_auth_roster_and_separate_agent_dbs() {
        use crate::session::Session;
        use crate::types::ConversationId;
        use tokio::sync::Mutex as TokioMutex;
        let (_i, registry, cmd) = fixture().await;
        seed_agent(&registry, &cmd, "alpha").await;
        seed_agent(&registry, &cmd, "beta").await;
        let (_conv, db) = registry.create_session(Some("test")).await.unwrap();
        let session_id = db.root_id().to_string();
        let session = Arc::new(TokioMutex::new(
            Session::new(ConversationId(session_id.clone()), db).await,
        ));
        let ctx = HookContext {
            agent_name: "alpha".into(),
            model: None,
            call_depth: 0,
            session,
            active_extensions: std::collections::HashSet::new(),
            routine_engine: None,
        };
        let run = |args: &'static str| cmd.invoke(args, &ctx);
        assert_text(run("config show").await, "for alpha");
        let alpha = cmd.agent_index.find_by_name("alpha").unwrap();
        let beta = cmd.agent_index.find_by_name("beta").unwrap();
        registry
            .attach_agent_to_session(&session_id, &alpha)
            .await
            .unwrap();
        assert_text(
            run("config set auto_recall_max_entries 4").await,
            "for alpha",
        );
        registry
            .attach_agent_to_session(&session_id, &beta)
            .await
            .unwrap();
        // A stale readable roster must not hide beta's authoritative Write key.
        {
            let session = ctx.session.lock().await;
            session
                .update_meta(|meta| meta.agents.clear())
                .await
                .unwrap();
        }
        for args in [
            "config",
            "config show",
            "config reset",
            "config set auto_recall_max_entries 9",
        ] {
            assert_error(run(args).await, "specify --agent");
        }
        assert_error(run("config show --agent ghost").await, "No hosted agent");
        assert_error(
            run("config reset --agent beta extra").await,
            "trailing --agent",
        );
        assert_text(
            run("config set auto_recall_max_entries 8 --agent beta").await,
            "for beta",
        );
        let beta_show = format!("config show --agent {}", beta.db_id);
        assert_text(
            cmd.invoke(&beta_show, &ctx).await,
            "auto_recall_max_entries = 8",
        );
        assert_text(
            run("config show --agent alpha").await,
            "auto_recall_max_entries = 4",
        );
        assert_text(run("config reset --agent beta").await, "for beta");
        assert_text(
            run("config show --agent beta").await,
            "auto_recall_max_entries = 3",
        );
        assert_text(
            run("config show --agent alpha").await,
            "auto_recall_max_entries = 4",
        );
    }

    #[test]
    fn extract_query_prefers_newest_messages() {
        // ContextBuilder supplies message text newest-first.
        let recent_message_text = [
            "zebra newest prompt",
            "msgsix",
            "msgfive",
            "msgfour",
            "msgthree",
            "msgtwo",
            "alpha oldest",
        ]
        .map(String::from);

        assert_eq!(
            extract_query(&recent_message_text),
            "zebra newest prompt msgsix msgfive msgfour msgthree"
        );
    }

    #[test]
    fn auto_recall_config_defaults_to_200_char_cap() {
        let cfg = AutoRecallConfig::default();
        assert_eq!(cfg.auto_recall_max_chars, 200);
        // Configs stored before the cap existed deserialize with the
        // default rather than zero.
        let parsed: AutoRecallConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed.auto_recall_max_chars, 200);
        let roundtrip: AutoRecallConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(roundtrip.auto_recall_max_chars, 200);
    }

    #[test]
    fn auto_recall_config_deserializes_legacy_keys() {
        let config: AutoRecallConfig =
            serde_json::from_str(r#"{"max_entries": 7, "max_entry_chars": 400}"#).unwrap();
        assert_eq!(config.auto_recall_max_entries, 7);
        assert_eq!(config.auto_recall_max_chars, 400);
    }

    #[test]
    fn auto_recall_config_rejects_legacy_and_canonical_key_duplicates() {
        for json in [
            r#"{"max_entries": 7, "auto_recall_max_entries": 5}"#,
            r#"{"max_entry_chars": 400, "auto_recall_max_chars": 200}"#,
        ] {
            let error = serde_json::from_str::<AutoRecallConfig>(json).unwrap_err();
            assert!(error.to_string().contains("duplicate field"), "{error}");
        }
    }
}
