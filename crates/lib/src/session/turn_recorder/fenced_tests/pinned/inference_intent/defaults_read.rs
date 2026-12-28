use super::*;
use crate::{
    agent_db::BoundConfigError,
    session::{
        conversation::{
            pins,
            staging::{stage_pinned_descriptor, stage_settings_descriptor},
        },
        history::{DefaultIntent, PinnedClientSnapshot, PinnedDefaults},
        update_meta_on_db,
    },
};
use anyhow::Context;

async fn read(db: &Database, at: &Snapshot, agent: &AgentDb) -> anyhow::Result<PinnedDefaults> {
    let history = Box::pin(Session::history_at(db, at)).await?;
    Box::pin(history.pinned_defaults(agent))
        .await?
        .context("expected pinned defaults")
}

async fn client(
    db: &Database,
    at: &Snapshot,
    agent: &AgentDb,
) -> anyhow::Result<PinnedClientSnapshot> {
    let history = Box::pin(Session::history_at(db, at)).await?;
    Box::pin(history.pinned_client_snapshot(agent))
        .await?
        .context("expected pinned client snapshot")
}

async fn profiled(instance: &Instance, name: &str, model: &str) -> anyhow::Result<AgentDb> {
    let mut account = instance.login_account("test", "test-password").await?;
    let cfg = AgentDbConfig {
        inference: Some(profile(model)),
        ..config(A)
    };
    Ok(
        create_agent_db(&mut account, name, &cfg, &AgentMeta::default())
            .await?
            .0,
    )
}

async fn activate(db: &Database, agent: &AgentDb) -> anyhow::Result<ID> {
    let at = db.snapshot().await?;
    let (_, reference) = agent
        .read_config_bound(&agent.database().snapshot().await?)
        .await?;
    let txn = db.new_transaction_at(&at).await?;
    stage_settings_descriptor(&txn, db, &at).await?;
    pins::stage(&txn, reference, false).await?;
    Ok(txn.commit().await?)
}

fn reason(reasoning: crate::inference::Reasoning) -> Edit {
    Edit::Patch(Patch {
        by_alias: [(
            "flash".into(),
            SettingsPatch {
                reasoning: Some(Set(reasoning)),
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    })
}

#[tokio::test]
async fn pinned_defaults_keep_old_cut_and_ignore_unrelated_writes() -> anyhow::Result<()> {
    let (instance, _, db) = crate::session::test_helpers::test_session_db().await;
    let first = profiled(&instance, "first", "original").await?;
    let other = profiled(&instance, "other", "unrelated").await?;
    let pin = activate(&db, &first).await?;
    let base = db.snapshot().await?;
    let initial = Box::pin(read(&db, &base, &first)).await?;
    assert_eq!(
        initial.intent,
        DefaultIntent::Agreed(intent::Value::default())
    );
    assert!(initial.binding.intent_heads.is_empty());

    let edit = Box::pin(submit(
        &db,
        &base,
        &first.id(),
        reason(ProviderDefault),
        true,
    ))
    .await;
    let old = Snapshot::from([edit.clone()]);
    let original = Box::pin(read(&db, &old, &first)).await?;
    let early_client = Box::pin(client(&db, &old, &first)).await?;
    assert_eq!(early_client.defaults, original);
    let [row] = early_client.rows.as_slice() else {
        anyhow::bail!("expected one display row at the old cut");
    };
    assert_eq!(
        (row.sender.as_str(), row.content.as_str()),
        ("user", "hello")
    );
    assert_eq!(row.kind, EntryType::Message);
    assert!(row.representation_id.is_some());
    assert_eq!(row.reply_to, None);
    assert_eq!(original.frontier, old);
    assert_eq!(original.binding.session, *db.root_id());
    assert_eq!(original.binding.agent, first.id());
    assert_eq!(original.binding.pin, pin);
    assert_eq!(original.binding.intent_heads, [edit].into());

    let session = session(&db).await;
    let other_pin = Box::pin(Session::fixture_join_agent(&session, &other)).await?;
    Box::pin(submit(
        &db,
        &db.snapshot().await?,
        &other.id(),
        select("small"),
        true,
    ))
    .await;
    update_meta_on_db(&db, |meta| {
        meta.description = Some("unrelated metadata".into())
    })
    .await?;
    let cfg = AgentDbConfig {
        inference: Some(profile("replacement")),
        ..config(B)
    };
    first.write_config(&cfg).await?;
    let unrelated = db.snapshot().await?;
    let still_pinned = Box::pin(read(&db, &unrelated, &first)).await?;
    assert_eq!(still_pinned.frontier, unrelated);
    assert_eq!(still_pinned.binding, original.binding);
    assert_eq!(still_pinned.profile, original.profile);
    assert_eq!(still_pinned.intent, original.intent);
    assert_eq!(db.snapshot().await?, unrelated);

    let new_pin = Box::pin(Session::update_agent_pin(&db, &first))
        .await?
        .context("expected repin")?;
    let later_edit = Box::pin(submit(
        &db,
        &db.snapshot().await?,
        &first.id(),
        reason(Effort(ReasoningEffort::None)),
        true,
    ))
    .await;
    let after = db.snapshot().await?;
    let agent_after = first.database().snapshot().await?;
    let other_after = other.database().snapshot().await?;
    let PinnedClientSnapshot {
        defaults: current,
        rows: later_rows,
        published_send,
    } = Box::pin(client(&db, &after, &first)).await?;
    assert!(published_send.is_none());
    assert_eq!(current.frontier, after);
    assert_eq!(later_rows.len(), 3);
    assert_eq!(&later_rows[..1], &early_client.rows);
    assert_eq!(
        later_rows
            .iter()
            .map(|row| row.representation_id.as_ref().expect("native row"))
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
    assert_eq!(current.binding.pin, new_pin);
    assert_eq!(current.binding.intent_heads, [later_edit].into());
    assert_eq!(current.profile, cfg.inference.unwrap());
    let DefaultIntent::Agreed(value) = current.intent else {
        anyhow::bail!("expected agreed intent");
    };
    assert_eq!(
        value.by_alias["flash"].reasoning,
        Some(Effort(ReasoningEffort::None))
    );
    let PinnedClientSnapshot {
        defaults: reopened,
        rows: reopened_rows,
        ..
    } = Box::pin(client(&db, &old, &first)).await?;
    assert_eq!(reopened_rows, early_client.rows);
    assert_eq!(reopened, original);
    assert_eq!(
        reopened.profile.candidate("o").unwrap().wire_model,
        "original"
    );
    let DefaultIntent::Agreed(value) = reopened.intent else {
        anyhow::bail!("expected agreed intent");
    };
    assert_eq!(value.by_alias["flash"].reasoning, Some(ProviderDefault));
    assert_eq!(value.by_alias.get("small"), None);

    let other_defaults = Box::pin(read(&db, &after, &other)).await?;
    assert_eq!(other_defaults.binding.pin, other_pin);
    assert_eq!(other_defaults.binding.agent, other.id());
    let DefaultIntent::Agreed(value) = other_defaults.intent else {
        anyhow::bail!("expected agreed intent");
    };
    assert_eq!(value.intent().alias, Some("small"));
    assert_eq!(value.by_alias.get("flash"), None);
    assert_eq!(db.snapshot().await?, after);
    assert_eq!(first.database().snapshot().await?, agent_after);
    assert_eq!(other.database().snapshot().await?, other_after);
    Ok(())
}

#[tokio::test]
async fn pinned_defaults_preserve_equal_heads_and_show_divergent_alternatives() -> anyhow::Result<()>
{
    let (instance, _, db) = crate::session::test_helpers::test_session_db().await;
    let agent = profiled(&instance, "agent", "synthetic").await?;
    activate(&db, &agent).await?;
    let id = agent.id();
    let base = db.snapshot().await?;
    let left = Box::pin(submit(&db, &base, &id, reason(ProviderDefault), true)).await;
    let right = Box::pin(submit(&db, &base, &id, reason(ProviderDefault), true)).await;
    let equal = Box::pin(read(&db, &db.snapshot().await?, &agent)).await?;
    assert_eq!(
        equal.binding.intent_heads,
        [left.clone(), right.clone()].into()
    );
    let DefaultIntent::Agreed(value) = equal.intent else {
        anyhow::bail!("equal siblings should agree");
    };
    assert_eq!(value.by_alias["flash"].reasoning, Some(ProviderDefault));

    let changed = Box::pin(submit(
        &db,
        &Snapshot::from([left]),
        &id,
        reason(Effort(ReasoningEffort::None)),
        true,
    ))
    .await;
    let joined = db.snapshot().await?;
    let agent_before = agent.database().snapshot().await?;
    let PinnedClientSnapshot {
        defaults: projected,
        rows,
        ..
    } = Box::pin(client(&db, &joined, &agent)).await?;
    assert_eq!(rows.len(), 3, "a conflict still has a validated display");
    assert_eq!(
        projected.binding.intent_heads,
        [right.clone(), changed.clone()].into()
    );
    let DefaultIntent::Divergent(alternatives) = projected.intent else {
        anyhow::bail!("divergence must not become an editable default");
    };
    assert_eq!(alternatives[&right], value);
    assert_eq!(
        alternatives[&changed].by_alias["flash"].reasoning,
        Some(Effort(ReasoningEffort::None))
    );
    assert_eq!(db.snapshot().await?, joined);
    assert_eq!(agent.database().snapshot().await?, agent_before);
    Ok(())
}

#[tokio::test]
async fn pinned_defaults_refuse_blocked_bindings_instead_of_inheriting() -> anyhow::Result<()> {
    let (instance, _, db) = crate::session::test_helpers::test_session_db().await;
    let agent = profiled(&instance, "agent", "synthetic").await?;
    let unrelated = profiled(&instance, "unrelated", "foreign").await?;
    let legacy = Box::pin(Session::history(&db)).await?;
    assert!(Box::pin(legacy.pinned_defaults(&agent)).await?.is_none());

    activate(&db, &agent).await?;
    let base = db.snapshot().await?;
    let root = legacy.snapshot();
    let txn = db.new_transaction_at(root).await?;
    stage_pinned_descriptor(&txn, &db, root).await?;
    let incompatible = Snapshot::from([txn.commit().await?]);
    let error = Box::pin(read(&db, &incompatible, &agent))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("expected pinned alias-call-settings-v2 descriptor"),
        "{error:#}"
    );

    let history = Box::pin(Session::history_at(&db, &base)).await?;
    let no_pin = Box::pin(history.pinned_defaults(&unrelated))
        .await
        .unwrap_err();
    assert!(
        no_pin.to_string().contains("missing Agent pin"),
        "{no_pin:#}"
    );

    let agent_before = agent.database().snapshot().await?;
    let foreign = unrelated.database().snapshot().await?;
    let (_, reference) = agent.read_config_bound(&agent_before).await?;
    let staged_pin = async |reference| -> anyhow::Result<Snapshot> {
        let txn = db.new_transaction_at(&base).await?;
        pins::stage(&txn, reference, true).await?;
        Ok(Snapshot::from([txn.commit().await?]))
    };
    let mut bad = reference.clone();
    bad.frontier = foreign.clone();
    let foreign_cut = staged_pin(bad).await?;
    assert!(matches!(
        Box::pin(read(&db, &foreign_cut, &agent))
            .await
            .unwrap_err()
            .downcast_ref(),
        Some(BoundConfigError::InvalidScope(_))
    ));

    let mut bad = reference;
    bad.record_digest = "0".repeat(bad.record_digest.len());
    let at = staged_pin(bad).await?;
    assert!(matches!(
        Box::pin(read(&db, &at, &agent))
            .await
            .unwrap_err()
            .downcast_ref(),
        Some(BoundConfigError::Integrity(_))
    ));
    let ambiguous = Snapshot::from([foreign_cut.tips()[0].clone(), at.tips()[0].clone()]);
    let error = Box::pin(read(&db, &ambiguous, &agent)).await.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(ConversationError::IdentityConflict(_))
        ),
        "{error:#}"
    );

    let unprofiled = super::agent(&instance, "unprofiled", A).await;
    let (_, reference) = unprofiled
        .read_config_bound(&unprofiled.database().snapshot().await?)
        .await?;
    let txn = db.new_transaction_at(&base).await?;
    pins::stage(&txn, reference, false).await?;
    let at = Snapshot::from([txn.commit().await?]);
    let error = Box::pin(read(&db, &at, &unprofiled)).await.unwrap_err();
    assert!(
        error.to_string().contains("missing pinned profile"),
        "{error:#}"
    );

    let invalid = Box::pin(submit(&db, &base, &agent.id(), select("unknown"), true)).await;
    let at = Snapshot::from([invalid]);
    let tips = db.snapshot().await?;
    let error = Box::pin(read(&db, &at, &agent)).await.unwrap_err();
    assert!(
        matches!(error.downcast_ref(), Some(ConversationError::Malformed(_))),
        "{error:#}"
    );
    assert_eq!(db.snapshot().await?, tips);
    assert_eq!(agent.database().snapshot().await?, agent_before);
    assert_eq!(unrelated.database().snapshot().await?, foreign);
    Ok(())
}
