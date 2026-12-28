use super::*;
use crate::{
    agent_db::{AgentMeta, BoundConfigError, META_STORE, create_agent_db},
    inference::import_preview::tests::{fixture, selection},
    session::{Session, test_helpers::test_session_db, update_meta_on_db},
};
use eidetica::{
    AccountSession, Instance, NewAccount,
    auth::{AuthKey, Permission, SigKey},
    backend::database::Sqlite,
    crdt::Doc,
};
use serde_json::{Map, Value, json};

async fn create_agent(account: &mut AccountSession, config: &AgentDbConfig) -> AgentDb {
    create_agent_db(account, "portable-profile", config, &AgentMeta::default())
        .await
        .unwrap()
        .0
}

async fn stored_fields(db: &Database, at: &Snapshot) -> anyhow::Result<Map<String, Value>> {
    let txn = db.new_transaction_at(at).await?;
    let Some(Stored::Native(fields)) = Stored::read_in(&txn, CONFIG_STORE).await? else {
        anyhow::bail!("missing native config in fixture");
    };
    Ok(fields)
}

#[tokio::test]
async fn fixture_pairing_imported_profile_reopens_with_exact_pin() -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        disk.path().join("import.db").display()
    );
    let (instance, mut account) = Instance::create_backend(
        Box::new(Sqlite::connect(&url).await?),
        NewAccount::with_password("test", "test-password"),
    )
    .await?;
    let key = account.get_default_key()?;
    let session = account.create_database(Doc::new(), &key).await?;
    let nonfresh = account.create_database(Doc::new(), &key).await?;
    let (source, config, _) = fixture();
    let agent = create_agent(&mut account, &config).await;
    let (root, agent_id) = (session.root_id().clone(), agent.id());
    let selected = selection(&agent_id);
    let fresh = Snapshot::from([root.clone()]);
    update_meta_on_db(&nonfresh, |meta| meta.description = Some("existing".into())).await?;
    let nonfresh_cut = nonfresh.snapshot().await?;

    // Emulate a field written by a newer peer and unknown to AgentDbConfig.
    let db = agent.database();
    let at = db.snapshot().await?;
    let mut original = stored_fields(db, &at).await?;
    assert!(!original.contains_key("inference"));
    original.insert("fixture_future_field".into(), json!({"list": [3, true]}));
    agent_record::write(db, CONFIG_STORE, &original).await?;
    let review = Review::observe(&source, &agent, &selected).await?;
    let before = review.observed.clone();
    let profile = review.mapping.profile.clone();
    let confirmation = review.confirm();
    let Outcome::Imported(imported) =
        apply(&source, &agent, &selected, Some(&confirmation)).await?
    else {
        panic!("profile was not imported");
    };
    let [commit] = imported.frontier.tips() else {
        panic!("expected one Agent import commit");
    };
    let entry = db.get_entry(commit).await?;
    assert_eq!(Snapshot::from(entry.parents()?), before.frontier);
    assert_eq!(entry.subtrees(), [CONFIG_STORE]);
    assert_eq!(db.snapshot().await?, imported.frontier);
    assert_eq!(session.snapshot().await?, fresh);
    let history = Box::pin(Session::history(&session)).await?;
    assert!(Box::pin(history.verify_fixture_pair(&agent)).await.is_err());
    assert!(
        Box::pin(history.pinned_client_snapshot(&agent))
            .await?
            .is_none()
    );
    drop(history);

    // A pairing refusal must neither repair the Session nor undo the Agent commit.
    let err = Box::pin(Session::initialize_fixture_pair(&nonfresh, &agent))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "expected fresh fixture Session root");
    assert_eq!(nonfresh.snapshot().await?, nonfresh_cut);
    assert_eq!(db.snapshot().await?, imported.frontier);

    Box::pin(Session::initialize_fixture_pair(&session, &agent)).await?;
    let paired = session.snapshot().await?;
    let [activation] = paired.tips() else {
        panic!("expected one Session pairing commit");
    };
    assert_eq!(
        Snapshot::from(session.get_entry(activation).await?.parents()?),
        fresh
    );
    drop((agent, session, nonfresh, account, instance));

    let instance = Instance::connect(&url).await?;
    let account = instance.login_account("test", "test-password").await?;
    let session = account.open_database(&root).await?;
    let agent = AgentDb::from_database(account.open_database(&agent_id).await?);
    let db = agent.database();
    let history = Box::pin(Session::history(&session)).await?;
    assert_eq!(
        Box::pin(history.verify_fixture_pair(&agent)).await?,
        (activation.clone(), imported.clone())
    );
    let mut saved = stored_fields(db, &imported.frontier).await?;
    assert_eq!(
        saved.remove("inference"),
        Some(serde_json::to_value(&profile)?)
    );
    assert_eq!(saved, original);
    assert_eq!(agent.read_config_ref(&before).await?, config);
    assert_eq!(
        agent.read_config_ref(&imported).await?,
        AgentDbConfig {
            inference: Some(profile),
            ..config
        }
    );
    // The first review cannot be replayed against a changed target, even now
    // that the requested profile would be a no-op.
    assert_eq!(
        apply(&source, &agent, &selected, Some(&confirmation))
            .await
            .unwrap_err()
            .to_string(),
        "stale Agent review"
    );
    let renewed = Review::observe(&source, &agent, &selected).await?.confirm();
    assert_eq!(
        apply(&source, &agent, &selected, Some(&renewed)).await?,
        Outcome::Unchanged(imported.clone())
    );
    assert_eq!(db.snapshot().await?, imported.frontier);
    assert_eq!(session.snapshot().await?, paired);
    Ok(())
}

#[tokio::test]
async fn controlled_agent_import_refuses_fresh_review_after_profile_removal() -> anyhow::Result<()>
{
    let disk = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        disk.path().join("reimport.db").display()
    );
    let (instance, mut account) = Instance::create_backend(
        Box::new(Sqlite::connect(&url).await?),
        NewAccount::with_password("test", "test-password"),
    )
    .await?;
    let (source, mut config, _) = fixture();
    let agent = create_agent(&mut account, &config).await;
    let id = agent.id();
    let selected = selection(&id);
    let review = Review::observe(&source, &agent, &selected).await?;
    let mapping = review.mapping.clone();
    let confirmation = review.confirm();
    let Outcome::Imported(imported) =
        apply(&source, &agent, &selected, Some(&confirmation)).await?
    else {
        panic!("profile was not imported");
    };

    // An older writer can replace the config for an unrelated edit while
    // preserving the saved model string but dropping the profile it cannot read.
    config.system_prompt = "updated prompt".into();
    agent.write_config(&config).await?;
    let stripped_cut = local_cut(agent.database()).await?;
    drop((agent, account, instance));

    let instance = Instance::connect(&url).await?;
    let account = instance.login_account("test", "test-password").await?;
    let agent = AgentDb::from_database(account.open_database(&id).await?);
    let db = agent.database();
    let (stripped, current) = agent.read_config_bound(&stripped_cut).await?;
    assert_eq!(stripped, config);
    let fields = stored_fields(db, &stripped_cut).await?;
    let renewed = Review::observe(&source, &agent, &selected).await?;
    assert_eq!(renewed.observed, current);
    assert_eq!(renewed.mapping, mapping);
    let refused = apply(&source, &agent, &selected, Some(&renewed.confirm())).await;
    assert_eq!(
        refused.unwrap_err().to_string(),
        format!(
            "Agent history contains an inference profile at {}; leave the legacy model unchanged",
            imported.frontier.tips()[0]
        )
    );
    let after = local_cut(db).await?;
    assert_eq!(after, stripped_cut);
    assert_eq!(stored_fields(db, &after).await?, fields);
    Ok(())
}

#[tokio::test]
async fn controlled_agent_import_requires_confirmation_of_this_root_and_projection()
-> anyhow::Result<()> {
    let (_instance, mut account, _) = test_session_db().await;
    let (source, config, _) = fixture();
    let agent = create_agent(&mut account, &config).await;
    let other = create_agent_db(&mut account, "other", &config, &AgentMeta::default())
        .await?
        .0;
    let (id, other_id) = (agent.id(), other.id());
    let selected = selection(&id);
    let review = Review::observe(&source, &agent, &selected).await?;
    let before = review.observed.clone();
    let confirmation = review.confirm();
    let other_cut = other.database().snapshot().await?;
    let mut changed = source.clone();
    changed.backends.as_mut().unwrap()[1]
        .models
        .as_mut()
        .unwrap()[0]
        .context_window = Some(8192);
    for (source, target, choice, confirmed, error) in [
        (
            &source,
            &agent,
            selection(&id),
            None,
            "portable Agent confirmation required",
        ),
        (
            &source,
            &other,
            selection(&other_id),
            Some(&confirmation),
            "wrong reviewed Agent root",
        ),
        (
            &source,
            &agent,
            selection(&other_id),
            Some(&confirmation),
            "wrong target Agent root",
        ),
        (
            &changed,
            &agent,
            selection(&id),
            Some(&confirmation),
            "portable Agent preview refused: ReviewedMappingChanged",
        ),
    ] {
        let refused = apply(source, target, &choice, confirmed).await;
        assert_eq!(agent.database().snapshot().await?, before.frontier);
        assert_eq!(other.database().snapshot().await?, other_cut);
        assert_eq!(refused.unwrap_err().to_string(), error);
    }
    Ok(())
}

#[tokio::test]
async fn controlled_agent_import_refuses_stale_review_after_unrelated_write() -> anyhow::Result<()>
{
    let (_instance, mut account, _) = test_session_db().await;
    let (source, config, _) = fixture();
    let agent = create_agent(&mut account, &config).await;
    let id = agent.id();
    let selected = selection(&id);
    let review = Review::observe(&source, &agent, &selected).await?;
    let before = review.observed.clone();
    let approval = review.confirm();

    // An unrelated write races the review, not the commit. A digest-only
    // check would allow import despite the intervening Agent revision.
    agent
        .write_meta(&AgentMeta {
            description: Some("new metadata".into()),
            ..Default::default()
        })
        .await?;
    let now = agent.database().snapshot().await?;
    let (_, current) = agent.read_config_bound(&now).await?;
    assert_ne!(now, before.frontier);
    assert_eq!(current.record_digest, before.record_digest);
    let refused = apply(&source, &agent, &selected, Some(&approval)).await;
    assert_eq!(
        agent.database().snapshot().await?,
        now,
        "stale approval wrote an Agent revision"
    );
    assert_eq!(refused.unwrap_err().to_string(), "stale Agent review");
    assert_eq!(agent.read_config_ref(&current).await?, config);

    // A second accepted sibling is not a cue to merge or pick a winner.
    let db = agent.database();
    let txn = db.new_transaction_at(&before.frontier).await?;
    agent_record::stage(&txn, META_STORE, &AgentMeta::default()).await?;
    let sibling = txn.commit().await?;
    let joined = Snapshot::from([now.tips()[0].clone(), sibling]);
    assert_eq!(db.snapshot().await?, joined);
    let refused = apply(&source, &agent, &selected, Some(&approval)).await;
    assert_eq!(
        refused.unwrap_err().to_string(),
        "expected one verified Agent tip"
    );
    assert_eq!(db.snapshot().await?, joined);
    Ok(())
}

#[tokio::test]
async fn controlled_agent_import_requires_write_permission() -> anyhow::Result<()> {
    let (_instance, mut account, _) = test_session_db().await;
    let (source, config, _) = fixture();
    let agent = create_agent(&mut account, &config).await;
    let id = agent.id();
    let choice = selection(&id);
    let key = account.add_private_key(Some("fixture-reader")).await?;
    let txn = agent.database().new_transaction().await?;
    txn.get_settings()?
        .set_auth_key(&key, AuthKey::active(None, Permission::Read))
        .await?;
    txn.commit().await?;
    account
        .map_key(&key, &id, SigKey::from_pubkey(&key))
        .await?;
    let reader = AgentDb::from_database(account.open_database_with_key(&id, &key).await?);
    let review = Review::observe(&source, &reader, &choice).await?;
    let before = review.observed.clone();
    let refused = apply(&source, &reader, &choice, Some(&review.confirm())).await;
    assert_eq!(
        refused.unwrap_err().to_string(),
        "fixture import requires current Agent Write permission"
    );
    assert_eq!(agent.database().snapshot().await?, before.frontier);
    assert_eq!(agent.read_config_ref(&before).await?, config);
    Ok(())
}

#[tokio::test]
async fn controlled_agent_import_refuses_conflicting_and_invalid_target_profiles()
-> anyhow::Result<()> {
    let (_instance, mut account, _) = test_session_db().await;
    let (source, mut config, _) = fixture();
    let agent = create_agent(&mut account, &config).await;
    let id = agent.id();
    let selected = selection(&id);
    let review = Review::observe(&source, &agent, &selected).await?;
    let expected = review.mapping.clone();
    let confirmation = review.confirm();
    let mut alternate = selection(&id);
    alternate.alias_label = "Alternate Model";
    config.inference = Some(
        Review::observe(&source, &agent, &alternate)
            .await?
            .mapping
            .profile,
    );
    agent.write_config(&config).await?;
    let db = agent.database();
    let conflict = db.snapshot().await?;
    let (_, observed) = agent.read_config_bound(&conflict).await?;
    assert_eq!(
        apply(&source, &agent, &selected, Some(&confirmation))
            .await
            .unwrap_err()
            .to_string(),
        "stale Agent review"
    );
    // Even if the revision is current, an approval for a different portable
    // mapping is not permission to replace an existing profile.
    let mismatched = Review {
        observed,
        mapping: expected,
    }
    .confirm();
    assert_eq!(
        apply(&source, &agent, &selected, Some(&mismatched))
            .await
            .unwrap_err()
            .to_string(),
        "portable Agent preview refused: ExistingProfileConflict"
    );
    assert_eq!(db.snapshot().await?, conflict);
    assert_eq!(agent.read_config().await?, config);

    let mut fields = stored_fields(db, &conflict).await?;
    fields.insert("inference".into(), json!({"version": 999}));
    agent_record::write(db, CONFIG_STORE, &fields).await?;
    let invalid = db.snapshot().await?;
    let err = apply(&source, &agent, &selected, Some(&mismatched))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<BoundConfigError>(),
            Some(BoundConfigError::Integrity(_))
        ),
        "{err:#}"
    );
    assert_eq!(db.snapshot().await?, invalid);
    assert_eq!(stored_fields(db, &invalid).await?, fields);
    Ok(())
}
