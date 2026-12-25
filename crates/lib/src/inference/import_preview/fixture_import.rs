//! Apply just the portable profile in a disposable local fixture. This does
//! not provision an endpoint, convert legacy history, or activate a Session.

use anyhow::{Context, ensure};
use eidetica::{Database, Snapshot};

use super::{
    AgentDb, AgentDbConfig, Config, Mapping, Preview, Selection, preview, project,
    require_agent_cut, require_target_root,
};
use crate::{
    agent_db::CONFIG_STORE,
    agent_record::{self, Stored},
    session::RecordRef,
};

#[derive(Debug)]
struct Review {
    observed: RecordRef,
    mapping: Mapping,
}

struct Confirmation(Review);

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Imported(RecordRef),
    Unchanged(RecordRef),
}

impl Review {
    async fn observe(
        source: &Config,
        agent: &AgentDb,
        selection: &Selection<'_>,
    ) -> anyhow::Result<Self> {
        let (config, observed) = observe_target(agent, selection).await?;
        let (mapping, _) = project(source, &config, selection)
            .map_err(|why| anyhow::anyhow!("portable Agent preview refused: {why:?}"))?;
        Ok(Self { observed, mapping })
    }

    fn confirm(self) -> Confirmation {
        Confirmation(self)
    }
}

async fn local_cut(db: &Database) -> anyhow::Result<Snapshot> {
    let backend = db.backend()?;
    let engine = backend
        .local_engine()
        .context("fixture import requires a local Agent database")?;
    let at = engine.verified_snapshot(db.root_id()).await?;
    ensure!(at.tips().len() == 1, "expected one verified Agent tip");
    Ok(at)
}

async fn observe_target(
    agent: &AgentDb,
    selection: &Selection<'_>,
) -> anyhow::Result<(AgentDbConfig, RecordRef)> {
    require_target_root(agent, selection)
        .map_err(|_| anyhow::anyhow!("wrong target Agent root"))?;
    let at = local_cut(agent.database()).await?;
    let observed = agent.read_config_bound(&at).await?;
    require_agent_cut(agent, &at)
        .await
        .map_err(|why| anyhow::anyhow!("portable Agent preview refused: {why:?}"))?;
    Ok(observed)
}

async fn apply(
    source: &Config,
    agent: &AgentDb,
    selection: &Selection<'_>,
    confirmation: Option<&Confirmation>,
) -> anyhow::Result<Outcome> {
    let Confirmation(review) = confirmation.context("portable Agent confirmation required")?;
    ensure!(
        review.observed.database == agent.id().to_string(),
        "wrong reviewed Agent root"
    );
    let (mut config, current) = observe_target(agent, selection).await?;
    ensure!(current == review.observed, "stale Agent review");
    let db = agent.database();
    let at = &current.frontier;
    let mapping = match preview(source, &config, selection, Some(&review.mapping))
        .map_err(|why| anyhow::anyhow!("portable Agent preview refused: {why:?}"))?
    {
        Preview::Unchanged(_) => {
            ensure!(local_cut(db).await? == *at, "Agent changed during import");
            return Ok(Outcome::Unchanged(current));
        }
        Preview::Proposed(mapping) => mapping,
        Preview::NeedsReview(_) => anyhow::bail!("expected a confirmed portable Agent preview"),
    };

    // A fresh review of a stripped record does not authorize reimport.
    agent.require_legacy_model_history(at).await?;
    config.inference = Some(mapping.profile);
    crate::agent_bundle::validate(&config)?;
    let txn = db.new_transaction_at(at).await?;
    let Some(Stored::Native(mut fields)) = Stored::read_in(&txn, CONFIG_STORE).await? else {
        anyhow::bail!("fixture import requires a native Agent config record");
    };
    // A typed reserialization could drop fields unknown to this reader. Keep
    // the whole stored record and stage only the approved addition.
    fields.insert("inference".into(), serde_json::to_value(&config.inference)?);
    agent_record::stage(&txn, CONFIG_STORE, &fields).await?;
    let digest = Stored::Native(fields).digest()?;
    ensure!(
        db.current_permission().await?.can_write(),
        "fixture import requires current Agent Write permission"
    );
    // The disposable fixture owns its writer. These checks detect movement at
    // the observed cuts; ordinary Eidetica commit is not an atomic tip guard.
    ensure!(local_cut(db).await? == *at, "Agent changed during import");
    let committed = Snapshot::from([txn.commit().await?]);
    let expected = RecordRef {
        frontier: committed,
        record_digest: digest,
        ..current
    };
    let (readback, reference) = agent.read_config_bound(&expected.frontier).await?;
    ensure!(
        readback == config && reference == expected,
        "committed Agent profile differs from staged config"
    );
    ensure!(
        local_cut(db).await? == reference.frontier,
        "Agent changed during import"
    );
    Ok(Outcome::Imported(reference))
}

mod tests;
