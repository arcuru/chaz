use super::*;

#[tokio::test]
async fn fixture_pairing_commits_once_and_reopens_without_input() -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let (shared, db) = sqlite_fixture_db(&disk).await;
    let mut user = shared.login_account("test", "test-password").await?;
    let config = AgentDbConfig {
        inference: Some(profile(O)),
        ..config(A)
    };
    let (profiled, _) = create_agent_db(&mut user, AGENT, &config, &AgentMeta::default()).await?;
    let other = agent(&shared, "other", B).await;
    let root = db.root_id().clone();
    let fresh = Snapshot::from([root.clone()]);
    let agent_id = profiled.id();
    let agent_cut = profiled.database().snapshot().await?;
    let other_cut = other.database().snapshot().await?;
    let (_, expected) = profiled.read_config_bound(&agent_cut).await?;
    // A valid Agent config by itself is not a Session activation.
    let history = Session::history(&db).await?;
    assert!(
        Box::pin(history.verify_fixture_pair(&profiled))
            .await
            .is_err()
    );
    let err = Box::pin(Session::initialize_fixture_pair(&db, &other))
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "missing versioned Agent profile for fixture pairing"
    );
    assert_eq!(db.snapshot().await?, fresh);
    assert_eq!(other.database().snapshot().await?, other_cut);
    drop(history);

    Box::pin(Session::initialize_fixture_pair(&db, &profiled)).await?;
    let paired = db.snapshot().await?;
    let history = Session::history_at(&db, &paired).await?;
    let (activation, reference) = Box::pin(history.verify_fixture_pair(&profiled)).await?;
    assert_eq!(paired.tips(), std::slice::from_ref(&activation));
    assert_eq!(
        Snapshot::from(db.get_entry(&activation).await?.parents()?),
        fresh
    );
    assert_eq!(reference, expected);
    let err = Box::pin(history.verify_fixture_pair(&other))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "missing Agent pin at fixture activation");
    let err = Box::pin(Session::initialize_fixture_pair(&db, &profiled))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "expected fresh fixture Session root");
    assert_eq!(db.snapshot().await?, paired);
    assert_eq!(profiled.database().snapshot().await?, agent_cut);
    assert_eq!(other.database().snapshot().await?, other_cut);
    drop(history);
    drop((user, profiled, other, db, shared));

    let shared = reopen(&disk).await;
    let user = shared.login_account("test", "test-password").await?;
    let db = user.open_database(&root).await?;
    let profiled = AgentDb::from_database(user.open_database(&agent_id).await?);
    let history = Session::history(&db).await?;
    assert_eq!(
        Box::pin(history.verify_fixture_pair(&profiled)).await?,
        (activation, expected)
    );
    assert_eq!(db.snapshot().await?, paired);
    assert_eq!(profiled.database().snapshot().await?, agent_cut);
    Ok(())
}

#[tokio::test]
async fn fixture_pairing_refuses_nonfresh_legacy_session_without_writing() -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let (shared, db) = sqlite_fixture_db(&disk).await;
    let mut user = shared.login_account("test", "test-password").await?;
    let config = AgentDbConfig {
        inference: Some(profile(O)),
        ..config(A)
    };
    let (agent, _) = create_agent_db(&mut user, AGENT, &config, &AgentMeta::default()).await?;
    // Even a Session with no input is not fresh once metadata is written.
    update_meta_on_db(&db, |meta| {
        meta.description = Some("existing Session".into())
    })
    .await?;
    let before = db.snapshot().await?;
    let agent_cut = agent.database().snapshot().await?;
    let result = Box::pin(Session::initialize_fixture_pair(&db, &agent)).await;
    assert_eq!(
        db.snapshot().await?,
        before,
        "initializer wrote to a nonfresh Session"
    );
    assert_eq!(agent.database().snapshot().await?, agent_cut);
    assert_eq!(
        result.unwrap_err().to_string(),
        "expected fresh fixture Session root"
    );
    assert!(
        !Session::history(&db)
            .await?
            .has_pinned_client_descriptor()
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn fixture_pairing_refuses_conflicting_activations_without_repair() -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let (shared, db, agent, x) = Box::pin(setup_fixture(&disk, Binding::OpenRouter, None)).await?;
    let (input, recorder) = Box::pin(legacy_writes::submit_probe(&db, &agent, &x)).await?;
    assert_eq!(db.snapshot().await?.tips(), std::slice::from_ref(&input));

    // An input accepted before a sibling pair arrived is still not a send
    // permit. Neither signed activation becomes the winner at the join.
    let mut config = agent.read_config().await?;
    config.system_prompt = B.into();
    agent.write_config(&config).await?;
    let agent_cut = agent.database().snapshot().await?;
    let (_, reference) = agent.read_config_bound(&agent_cut).await?;
    let root = Snapshot::from([db.root_id().clone()]);
    let txn = db.new_transaction_at(&root).await?;
    stage_settings_descriptor(&txn, &db, &root).await?;
    pins::stage(&txn, reference, false).await?;
    let second = txn.commit().await?;
    let conflict = Snapshot::from([input.clone(), second]);
    let history = Session::history(&db).await?;
    assert_eq!(history.snapshot(), &conflict);
    let err = Box::pin(history.verify_fixture_pair(&agent))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("ambiguous settings activation"),
        "{err:#}"
    );
    assert!(
        Box::pin(Session::initialize_fixture_pair(&db, &agent))
            .await
            .is_err()
    );
    assert_eq!(db.snapshot().await?, conflict);
    assert_eq!(agent.database().snapshot().await?, agent_cut);
    Box::pin(legacy_writes::assert_dispatch_refused(
        &shared,
        &db,
        &agent,
        &x,
        &input,
        &recorder,
        "ambiguous settings activation",
    ))
    .await
}
