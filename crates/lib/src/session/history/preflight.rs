//! Read-only reconstruction for an accepted v2 input. This detects mixed
//! writers in visible history; it cannot fence a writer on another peer.
use super::{HistoryRead, accepted_frontier};
use crate::{
    agent_db::{AgentDb, AgentDbConfig, CONFIG_STORE},
    agent_record::KEY,
    session::{
        META_STORE,
        conversation::{CallId, PinnedRead, RecordRef, atom, intent},
        execution::store_entries_at,
    },
};
use anyhow::{Context, ensure};
use eidetica::{
    Database, Snapshot,
    entry::{Entry, ID},
};

type Selection = (AgentDbConfig, intent::Value, Option<intent::Request>);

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
        Box::pin(self.check_compatibility(&read, agent, choice.0)).await?;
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
        read: &PinnedRead,
        agent: &AgentDb,
        accepted: &RecordRef,
    ) -> anyhow::Result<()> {
        let db = self.database;
        // A later pin must not move the Agent boundary past bad writes.
        let (activation, reference) = read.activation_pin(&agent.id())?;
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
            // the effective value.
            for key in ["model", "agent_models"] {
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
            let delta = atom::decode_doc(entry.data(CONFIG_STORE)?)
                .with_context(|| format!("invalid Agent config delta at {id}"))?;
            ensure!(!delta.is_atomic(), "atomic Agent config store at {id}");
            if let Some(value) = delta.get_literal(KEY) {
                // A singleton Entry cut sees this whole replacement, not a later
                // restore or the winner at a joined frontier.
                ensure!(
                    value.as_text().is_some() || value.as_doc().is_some_and(|doc| doc.is_atomic()),
                    "invalid Agent config replacement at {id}"
                );
                let (config, _) = agent
                    .read_config_bound(&Snapshot::from([id.clone()]))
                    .await
                    .with_context(|| format!("invalid Agent config replacement at {id}"))?;
                ensure!(
                    config.inference.is_some(),
                    "legacy Agent config replacement at {id}"
                );
                ensure!(
                    config.model == baseline.model,
                    "legacy Agent model drift at {id}"
                );
            } else {
                ensure!(
                    !delta.is_tombstone_literal(KEY),
                    "deleted Agent config at {id}"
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
