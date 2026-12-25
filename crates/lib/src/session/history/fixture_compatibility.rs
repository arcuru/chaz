//! Admission for the fresh, offline paired fixture only. This is not an old
//! writer barrier: it checks the accepted history the fixture can see.
use super::{HistoryRead, accepted_frontier};
use crate::{
    agent_db::{AgentDb, CONFIG_STORE},
    agent_record::KEY,
    session::{META_STORE, Session, conversation::atom, execution::store_entries_at},
};
use anyhow::{Context, ensure};
use eidetica::{Database, Snapshot, entry::Entry};

impl HistoryRead<'_> {
    pub(in crate::session) async fn require_fixture_compatible(
        &self,
        agent: &AgentDb,
    ) -> anyhow::Result<()> {
        let read = Box::pin(self.fixture_read()).await?;
        let activation = read.settings_activation()?;
        let db = self.database;
        let at = Snapshot::from([activation.clone()]);
        let initial = Session::history_at(db, &at).await?;
        let initial = Box::pin(initial.fixture_read()).await?;
        // A pin and profile must already agree at activation. A later pin
        // (even the input's pin) must not move the Agent boundary past bad writes.
        let (_, reference) = initial
            .agent_pin(&agent.id().to_string())?
            .context("missing Agent pin at fixture activation")?;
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

        let current = accepted_frontier(agent.database()).await?;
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
