//! Read-only reconstruction for an accepted v2 input. This detects mixed
//! writers in visible history; it cannot fence a writer on another peer.
use super::{HistoryRead, accepted_frontier};
use crate::{
    agent_db::{AgentDb, AgentDbConfig, CONFIG_STORE},
    agent_record::KEY,
    session::{
        META_STORE,
        conversation::{CallId, RecordRef, atom, intent},
        execution::store_entries_at,
    },
};
use anyhow::{Context, ensure};
use eidetica::{
    Database, Snapshot,
    entry::{Entry, ID},
};

type Selection = (AgentDbConfig, intent::Value, Option<intent::Request>);

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
impl super::Session {
    /// Pair two disposable local databases. Only the Session is written; this
    /// is one Session commit, not a cross-database transaction or writer fence.
    pub(crate) async fn initialize_fixture_pair(
        db: &Database,
        agent: &AgentDb,
    ) -> anyhow::Result<()> {
        use crate::session::conversation::{pins, staging::stage_settings_descriptor};

        ensure!(
            db.backend()?.local_engine().is_some()
                && agent.database().backend()?.local_engine().is_some()
                && db.root_id() != agent.database().root_id(),
            "fixture pairing requires separate local Session and Agent databases"
        );
        let root = Snapshot::from([db.root_id().clone()]);
        ensure!(
            accepted_frontier(db).await? == root,
            "expected fresh fixture Session root"
        );
        let agent_cut = accepted_frontier(agent.database()).await?;
        // The bound read decodes and validates the versioned profile and
        // binds the reference to this Agent root and exact config bytes.
        let (config, reference) = agent.read_config_bound(&agent_cut).await?;
        ensure!(
            config.inference.is_some(),
            "missing versioned Agent profile for fixture pairing"
        );
        let txn = db.new_transaction_at(&root).await?;
        stage_settings_descriptor(&txn, db, &root).await?;
        pins::stage(&txn, reference.clone(), false).await?;
        ensure!(
            db.current_permission().await?.can_write(),
            "no current Session write permission"
        );
        ensure!(
            accepted_frontier(db).await? == root,
            "expected fresh fixture Session root"
        );
        ensure!(
            accepted_frontier(agent.database()).await? == agent_cut,
            "Agent changed during fixture pairing"
        );
        let activation = txn.commit().await?;

        let history = Box::pin(Self::history(db)).await?;
        ensure!(
            history.snapshot().tips() == std::slice::from_ref(&activation),
            "fixture Session changed during pairing"
        );
        ensure!(
            Box::pin(history.verify_fixture_pair(agent)).await? == (activation, reference),
            "committed fixture pair differs from staged pair"
        );
        Ok(())
    }
}

pub(super) async fn resolve(
    agent: &AgentDb,
    (reference, request): (&RecordRef, Option<&intent::Request>),
    defaults: intent::Value,
    call: &CallId,
) -> anyhow::Result<Selection> {
    let config = agent.read_config_ref(reference).await?;
    defaults.validate_selection(
        config
            .inference
            .as_ref()
            .context("missing pinned profile")?,
        request,
    )?;
    // Retries share a logical sequence; later tool-loop calls do not.
    let request = if call.model_sequence == 0 {
        request.cloned()
    } else {
        None
    };
    Ok((config, defaults, request))
}

impl HistoryRead<'_> {
    /// Verify the original pair without accepting input or repairing history.
    /// Compatible repins are allowed, but cannot move the activation boundary.
    #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
    pub(crate) async fn verify_fixture_pair(
        &self,
        agent: &AgentDb,
    ) -> anyhow::Result<(ID, RecordRef)> {
        let read = Box::pin(self.open_pinned_client()).await?;
        let activation = read.activation_pin(&agent.id())?;
        ensure!(
            Snapshot::from(self.database.get_entry(activation.0).await?.parents()?).tips()
                == std::slice::from_ref(self.database.root_id()),
            "fixture pair was not committed at the Session root"
        );
        let (_, current) = read.pin(&agent.id())?;
        Box::pin(self.check_compatibility(agent, activation, current)).await?;
        if current != activation.1 {
            ensure!(
                agent.read_config_ref(current).await?.inference.is_some(),
                "missing versioned Agent profile at current fixture pin"
            );
        }
        self.require_verified_read().await?;
        Ok((activation.0.clone(), activation.1.clone()))
    }

    /// Check this Session cut and current Agent history, not permission to
    /// run or retry. The caller must not reuse this as a future send permit.
    #[cfg_attr(
        not(any(test, all(feature = "tui-inference-fixture", unix))),
        allow(dead_code)
    )]
    pub(in crate::session) async fn preflight_selection(
        &self,
        input: &ID,
        agent: &AgentDb,
        call: &CallId,
    ) -> anyhow::Result<Selection> {
        let read = Box::pin(self.open_pinned_client()).await?;
        let choice = read.accepted_choice(input, call)?;
        let activation = read.activation_pin(&agent.id())?;
        Box::pin(self.check_compatibility(agent, activation, choice.0)).await?;
        // The input itself may have changed or resolved the defaults. Never
        // substitute the defaults at its parents or at the current tips.
        let at = Snapshot::from([input.clone()]);
        let defaults = read
            .heads(self.database, &at, &agent.id())
            .await?
            .agreed()?;
        let selection = resolve(agent, choice, defaults, call).await?;
        self.require_verified_read().await?;
        Ok(selection)
    }

    async fn check_compatibility(
        &self,
        agent: &AgentDb,
        (activation, reference): (&ID, &RecordRef),
        accepted: &RecordRef,
    ) -> anyhow::Result<()> {
        let db = self.database;
        // A later pin must not move the Agent boundary past bad writes.
        ensure!(
            accepted.database == reference.database,
            "wrong addressed Agent"
        );
        let baseline = agent.read_config_ref(reference).await?;
        ensure!(
            baseline.inference.is_some(),
            "missing versioned Agent profile at fixture activation"
        );

        let session_prefix = Snapshot::from(db.get_entry(activation).await?.parents()?);
        for entry in changes(db, META_STORE, &session_prefix, self.snapshot()).await? {
            let id = entry.id_ref();
            let delta = atom::decode_doc(entry.data(META_STORE)?)
                .with_context(|| format!("invalid Session metadata delta at {id}"))?;
            ensure!(!delta.is_atomic(), "atomic Session metadata delta at {id}");
            // A signed write or tombstone matters even if a later edit restores
            // the effective value. Include reasoning pins authored by older
            // clients even though the current metadata writer omits that field.
            for key in ["model", "agent_models", "reasoning_overrides"] {
                ensure!(
                    delta.get_literal(key).is_none() && !delta.is_tombstone_literal(key),
                    "legacy Session {key} write at {id}"
                );
            }
        }

        let current = if agent.database().backend()?.local_engine().is_some() {
            // Local bound config reads already verify each referenced frontier.
            accepted_frontier(agent.database()).await?
        } else {
            let current = super::verified_remote_frontier(agent.database()).await?;
            for at in [&reference.frontier, &accepted.frontier] {
                ensure!(
                    at == &current || super::remote_reaches(agent.database(), &current, at).await?,
                    "pin outside verified Agent history"
                );
            }
            current
        };
        for entry in changes(
            agent.database(),
            CONFIG_STORE,
            &reference.frontier,
            &current,
        )
        .await?
        {
            let id = entry.id_ref();
            if let Some(config) = agent.config_replacement(&entry).await? {
                ensure!(
                    config.inference.is_some(),
                    "legacy Agent config replacement at {id}"
                );
                ensure!(
                    config.model == baseline.model,
                    "legacy Agent model drift at {id}"
                );
            }
        }
        let (config, _) = agent.read_config_bound(&current).await?;
        ensure!(
            config.inference.is_some(),
            "missing current versioned Agent profile"
        );
        Ok(())
    }
}

impl AgentDb {
    /// No Session or activation marker is needed: a legacy writer can drop
    /// the profile, but not the earlier replacement in accepted Agent history.
    /// The caller is responsible for authorizing the read at `at`.
    pub(crate) async fn require_legacy_model_history(&self, at: &Snapshot) -> anyhow::Result<()> {
        let db = self.database();
        let verified = if db.backend()?.local_engine().is_some() {
            accepted_frontier(db).await?
        } else {
            super::verified_remote_frontier(db).await?
        };
        ensure!(
            !at.is_empty() && at == &verified,
            "Agent changed or unverified; retry the edit"
        );
        for entry in store_entries_at(db, CONFIG_STORE, at).await? {
            // ensure_stores touches the subtree without writing a record.
            // Only this entry-local absence is harmless, not missing history.
            if entry.in_subtree(CONFIG_STORE)
                && entry
                    .data(CONFIG_STORE)
                    .is_err_and(|err| err.is_not_found())
            {
                continue;
            }
            if let Some(config) = self.config_replacement(&entry).await? {
                ensure!(
                    config.inference.is_none(),
                    "Agent history contains an inference profile at {}; leave the legacy model unchanged",
                    entry.id_ref()
                );
            }
        }
        Ok(())
    }

    async fn config_replacement(&self, entry: &Entry) -> anyhow::Result<Option<AgentDbConfig>> {
        let id = entry.id_ref();
        let delta = atom::decode_doc(entry.data(CONFIG_STORE)?)
            .with_context(|| format!("invalid Agent config delta at {id}"))?;
        ensure!(!delta.is_atomic(), "atomic Agent config store at {id}");
        let Some(value) = delta.get_literal(KEY) else {
            ensure!(
                !delta.is_tombstone_literal(KEY),
                "deleted Agent config at {id}"
            );
            return Ok(None);
        };
        // A singleton Entry cut sees this whole replacement, not a later
        // restore or the winner at a joined frontier.
        ensure!(
            value.as_text().is_some() || value.as_doc().is_some_and(|doc| doc.is_atomic()),
            "invalid Agent config replacement at {id}"
        );
        // Callers have already authorized the cut and obtained this entry
        // from its accepted store history. Do not consult current_permission
        // here: it uses the handle's key and can verify newer entries.
        let config = async {
            let record = self.config_record_at(&Snapshot::from([id.clone()])).await?;
            Self::decode_config_record(record)
        }
        .await
        .with_context(|| format!("invalid Agent config replacement at {id}"))?;
        Ok(Some(config))
    }
}

async fn changes(
    db: &Database,
    store: &str,
    prefix: &Snapshot,
    current: &Snapshot,
) -> anyhow::Result<Vec<Entry>> {
    let before: std::collections::HashSet<_> = store_entries_at(db, store, prefix)
        .await?
        .into_iter()
        .map(|entry| entry.id())
        .collect();
    Ok(store_entries_at(db, store, current)
        .await?
        .into_iter()
        .filter(|entry| !before.contains(entry.id_ref()))
        .collect())
}
