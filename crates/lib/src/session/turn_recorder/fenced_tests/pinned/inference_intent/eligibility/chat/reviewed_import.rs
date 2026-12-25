//! Operator choices in a disposable fixture, not a conversion or activation API.
use super::*;
use crate::{
    db_kind::read_agent_home_pubkey,
    inference::{
        DefaultsPatch, Submission,
        import_preview::{SessionPreview, SessionReview, SqliteFixture, entries},
    },
    session::{DefaultIntent, PinnedDefaults},
};
use eidetica::{auth::AuthKey, crdt::Doc};

async fn observe(db: &Database, agent: &AgentDb) -> anyhow::Result<PinnedDefaults> {
    let history = Box::pin(Session::history(db)).await?;
    Box::pin(history.pinned_defaults(agent))
        .await?
        .context("missing target defaults")
}

fn confirm(defaults: PinnedDefaults) -> ObservedChoice {
    ObservedChoice {
        binding: defaults.binding,
        frontier: defaults.frontier,
    }
}

/// Revalidate both observations. Keep the confirmed binding, rather than
/// refreshing the observation passed to the writer; it checks again at the
/// actual input parents. The source read is independent of that transaction.
async fn prepare(
    source: &SqliteFixture,
    reviewed: &SessionReview,
    target: &Database,
    agent: &AgentDb,
    confirmed: &ObservedChoice,
) -> anyhow::Result<Submission> {
    ensure!(
        target.root_id() != source.database.root_id()
            && target.root_id() == &confirmed.binding.session
            && agent.id() == confirmed.binding.agent,
        "wrong confirmed target"
    );
    let SessionPreview::Proposed(fresh) = Box::pin(source.preview(Some(reviewed)))
        .await
        .map_err(|err| anyhow::anyhow!("source review refused: {err:?}"))?
    else {
        anyhow::bail!("no reviewed proposal");
    };
    let root = agent.id();
    let row = fresh
        .agents
        .get(&root)
        .context("Agent not in source review")?;
    let history = Box::pin(Session::history(target)).await?;
    let (pin, reference) = history
        .agent_pin(&root)
        .await?
        .context("missing target pin")?;
    ensure!(
        pin == &confirmed.binding.pin && reference == &row.config,
        "wrong reviewed pin"
    );
    let actual = Box::pin(history.pinned_defaults(agent))
        .await?
        .context("missing target defaults")?;
    ensure!(
        actual.binding == confirmed.binding,
        "stale target observation"
    );
    let DefaultIntent::Agreed(value) = actual.intent else {
        anyhow::bail!("conflicting target intent");
    };
    ensure!(
        value == intent::Value::default() || value == row.intent,
        "conflicting target intent"
    );
    let edit = DefaultsPatch {
        alias: row.intent.alias.clone().map(Set),
        by_alias: row
            .intent
            .by_alias
            .iter()
            .map(|(alias, settings)| {
                (
                    alias.clone(),
                    SettingsPatch {
                        candidate: settings.candidate.clone().map(Set),
                        reasoning: settings.reasoning.map(Set),
                    },
                )
            })
            .collect(),
    };
    Ok(Submission::Edit {
        observed: confirmed.clone(),
        edit,
        one_call: None,
    })
}

async fn review(source: &SqliteFixture) -> anyhow::Result<SessionReview> {
    match Box::pin(source.preview(None)).await {
        Ok(SessionPreview::NeedsReview(review)) => Ok(review),
        other => anyhow::bail!("expected review, got {other:?}"),
    }
}

async fn refuses(
    source: &SqliteFixture,
    reviewed: &SessionReview,
    target: &Database,
    agent: &AgentDb,
    confirmed: &ObservedChoice,
    reason: &str,
) -> anyhow::Result<()> {
    let before = target.snapshot().await?;
    let error = Box::pin(prepare(source, reviewed, target, agent, confirmed))
        .await
        .expect_err("invalid reviewed submission became eligible");
    assert_eq!(error.to_string(), reason);
    assert_eq!(target.snapshot().await?, before);
    Ok(())
}

#[tokio::test]
async fn import_preview_reviewed_choice_persists_only_on_explicit_pinned_input()
-> anyhow::Result<()> {
    let mut source = Box::pin(SqliteFixture::reopen()).await?;
    let [selected, other] = source.agents.clone(); // The source's per-Agent override is on B.
    let root = selected.id();
    let key = source.account.get_default_key()?;
    let previous = review(&source).await?;
    let alternate = source.account.create_database(Doc::new(), &key).await?;
    Box::pin(Session::initialize_fixture_pair(&alternate, &selected)).await?;
    let old_target = confirm(Box::pin(observe(&alternate, &selected)).await?);
    let target = source.account.create_database(Doc::new(), &key).await?;
    // Only the existing in-memory recording transport can answer this fixture.
    // Grant its synthetic Agent enrollment before final review. Use the already
    // paired alternate for the bundled Session grant so target stays at its root.
    let installation = Box::pin(enrolled_models(
        &source.disk.path().join("synthetic-executor"),
        selected.database(),
        &alternate,
        "openrouter",
        Api::Chat,
        &["anthropic/special"],
    ))
    .await?;
    Box::pin(refuses(
        &source,
        &previous,
        &alternate,
        &selected,
        &old_target,
        "source review refused: ReviewedMappingChanged",
    ))
    .await?;
    let reviewed = review(&source).await?;
    assert_eq!(previous.agents[&root].intent, reviewed.agents[&root].intent);
    assert_eq!(
        previous.agents[&root].config.record_digest,
        reviewed.agents[&root].config.record_digest
    );
    assert_ne!(
        previous.agents[&root].config.frontier,
        reviewed.agents[&root].config.frontier
    );
    Box::pin(refuses(
        &source,
        &reviewed,
        &alternate,
        &selected,
        &old_target,
        "wrong reviewed pin",
    ))
    .await?;

    Box::pin(Session::initialize_fixture_pair(&target, &selected)).await?;
    let grant = target.new_transaction().await?;
    grant
        .get_settings()?
        .set_auth_key(
            installation.executor(),
            AuthKey::active(None, Permission::Write(10)),
        )
        .await?;
    grant.commit().await?;
    let member = read_agent_home_pubkey(selected.database())
        .await
        .context("missing fixture home")?;
    recording::attach(&target, &root, &member, AGENT).await?;
    let writer = session(&Box::pin(installation.fixture_writer(&target)).await?).await;
    Session::fixture_join_agent(&writer, &other).await?;
    let ready = Box::pin(observe(&target, &selected)).await?;
    assert_eq!(
        ready.intent,
        DefaultIntent::Agreed(intent::Value::default())
    );
    assert!(ready.binding.intent_heads.is_empty());
    let confirmed = confirm(ready);
    Box::pin(refuses(
        &source,
        &reviewed,
        &alternate,
        &selected,
        &confirmed,
        "wrong confirmed target",
    ))
    .await?;

    // This different target now has the exact reviewed config but conflicting
    // intent of its own, written by the same explicit input path.
    assert!(
        Session::update_agent_pin(&alternate, &selected)
            .await?
            .is_some()
    );
    let observed = confirm(Box::pin(observe(&alternate, &selected)).await?);
    Box::pin(Session::submit_pinned_fixture(
        session(&alternate).await,
        selected.clone(),
        message("user", "separate choice"),
        AGENT.into(),
        TurnCancel::new(),
        Submission::Edit {
            observed,
            edit: DefaultsPatch {
                alias: Some(Set("b-common".into())),
                ..Default::default()
            },
            one_call: None,
        },
    ))
    .await?;
    let conflicting = confirm(Box::pin(observe(&alternate, &selected)).await?);
    Box::pin(refuses(
        &source,
        &reviewed,
        &alternate,
        &selected,
        &conflicting,
        "conflicting target intent",
    ))
    .await?;

    let engine = source.instance.backend().local_engine().unwrap();
    let protected = [
        source.database.root_id(),
        selected.database().root_id(),
        other.database().root_id(),
        alternate.root_id(),
    ];
    let mut untouched = Vec::new();
    for id in protected {
        untouched.push((
            id.clone(),
            engine.verified_snapshot(id).await?,
            entries(&*engine, id).await?,
        ));
    }
    let other_before = Box::pin(observe(&target, &other)).await?;
    assert_eq!(
        other_before.intent,
        DefaultIntent::Agreed(intent::Value::default())
    );
    let mut stub = Stub::default();
    let mut inputs = Vec::new();
    let messages = ["Use my reviewed choice", "Repeat my reviewed choice"];
    // Reuse the reviewed values, but confirm the new observed heads for the repeat.
    let mut choice = confirmed.clone();
    for (i, text) in messages.into_iter().enumerate() {
        let before = target.snapshot().await?;
        let submission = Box::pin(prepare(&source, &reviewed, &target, &selected, &choice)).await?;
        assert_eq!(
            target.snapshot().await?,
            before,
            "review and confirmation are read-only"
        );
        let (input, _, recorder) = Box::pin(Session::submit_pinned_fixture(
            writer.clone(),
            selected.clone(),
            message("user", text),
            AGENT.into(),
            TurnCancel::new(),
            submission,
        ))
        .await?;
        let entry = target.get_entry(&input).await?;
        assert_eq!(Snapshot::from(entry.parents()?), before);
        assert_eq!(entry.in_subtree(intent::STORE), i == 0);
        Box::pin(execute(
            &source.instance,
            &selected,
            &installation,
            &input,
            &recorder,
            &mut stub,
            Admission::Single,
        ))
        .await?;
        assert_eq!(stub.requests.len(), i + 1);
        assert_eq!(stub.requests[i]["model"], "anthropic/special");
        assert_eq!(stub.requests[i]["reasoning"], json!({"effort": "none"}));
        let mut guard = writer.lock().await;
        Box::pin(recorder.complete(
            &mut guard,
            Some(message(AGENT, &format!("reply {}", i + 1))),
            None,
        ))
        .await?;
        drop(guard);
        inputs.push(input);
        if i == 0 {
            Box::pin(refuses(
                &source,
                &reviewed,
                &target,
                &selected,
                &confirmed,
                "stale target observation",
            ))
            .await?;
            choice = confirm(Box::pin(observe(&target, &selected)).await?);
        }
    }
    let target_root = target.root_id().clone();
    let selected_pin = confirmed.binding.pin;
    let other_root = other.id();
    drop((
        engine,
        selected,
        other,
        alternate,
        target,
        writer,
        installation,
    ));
    let (instance, account, _disk) = Box::pin(source.reconnect()).await?;
    let target = account.open_database(&target_root).await?;
    let selected = AgentDb::from_database(account.open_database(&root).await?);
    let other = AgentDb::from_database(account.open_database(&other_root).await?);
    let history = Box::pin(Session::history(&target)).await?;
    let persisted = Box::pin(history.pinned_client_snapshot(&selected))
        .await?
        .context("missing reopened target")?;
    assert_eq!(
        persisted.defaults.binding.intent_heads,
        [inputs[0].clone()].into()
    );
    assert_eq!(
        persisted.defaults.intent,
        DefaultIntent::Agreed(reviewed.agents[&root].intent.clone())
    );
    let DefaultIntent::Agreed(ref value) = persisted.defaults.intent else {
        unreachable!()
    };
    assert_eq!(
        serde_json::to_value(value)?,
        json!({"alias":"b-special", "by_alias": {
            "b-common": {"reasoning":"provider_default"},
            "b-special": {"reasoning":{"effort":"none"}}
        }})
    );
    for (input, text) in inputs.iter().zip(messages) {
        assert_eq!(
            history.accepted_agent_pin(input).await?,
            Some((&selected_pin, &reviewed.agents[&root].config))
        );
        let at = Snapshot::from([input.clone()]);
        let accepted = Box::pin(Session::history_at(&target, &at)).await?;
        let snapshot = Box::pin(accepted.pinned_client_snapshot(&selected))
            .await?
            .unwrap();
        assert_eq!(
            snapshot.defaults.binding.intent_heads,
            persisted.defaults.binding.intent_heads
        );
        assert_eq!(snapshot.defaults.intent, persisted.defaults.intent);
        assert_eq!(
            snapshot
                .rows
                .iter()
                .filter(|row| row.sender == "user" && row.content == text)
                .count(),
            1
        );
    }
    let other_after = Box::pin(observe(&target, &other)).await?;
    assert_eq!(other_before.binding, other_after.binding);
    assert_eq!(other_before.intent, other_after.intent);
    let engine = instance.backend().local_engine().unwrap();
    for (id, cut, tree) in untouched {
        assert_eq!(engine.verified_snapshot(&id).await?, cut);
        assert_eq!(entries(&*engine, &id).await?, tree);
    }
    Ok(())
}
