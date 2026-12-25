use anyhow::Result;
use chaz_core::{
    agent_db::{AgentDb, AgentDbConfig, AgentMeta, create_agent_db},
    config::{Config, ModelApi, ReasoningEffort},
    db_kind::{KIND_SESSION, write_marker},
    inference::{
        Dialect, Reasoning,
        import_preview::{Refusal, ReviewRequirement, Selection, Unknown, observe},
    },
};
use eidetica::{
    Database, Instance, NewAccount, PrivateKey, Snapshot,
    auth::{AuthKey, Permission, SigKey},
    backend::database::{InMemory, Sqlite},
    crdt::Doc,
    database::DatabaseKey,
    entry::ID,
};

const PASSWORD: &str = "test-password";
const SOURCE: &str = r#"
state_dir: /tmp/state-sentinel
backends:
  - type: openaicompatible
    name: unrelated
    models: [{name: unselected-sentinel}]
  - type: openaicompatible
    name: chosen
    api_base: https://user:password-sentinel@host-sentinel.invalid/path?token=query-sentinel
    api_key: key-sentinel
    api: responses
    max_tokens: 1024
    models:
      - name: example/model:v1
        api: chat-completions
        reasoning: { format: openai, effort: none }
"#;

fn selection(root: &ID) -> Selection<'_> {
    Selection {
        source_peer: "operator-selected",
        agent_root: root,
        legacy_backend: "chosen",
        wire_model: "example/model:v1",
        backend_id: "portable-backend",
        alias_id: "primary",
        alias_label: "Primary Model",
        candidate_id: "primary-route",
    }
}

async fn verified(db: &Database) -> Result<Snapshot> {
    Ok(db
        .backend()?
        .local_engine()
        .unwrap()
        .verified_snapshot(db.root_id())
        .await?)
}

#[tokio::test]
async fn sqlite_preview_reads_only_the_verified_agent_and_survives_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("preview.db").display()
    );
    let (instance, mut account) = Instance::create_backend(
        Box::new(Sqlite::connect(&url).await?),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let config = AgentDbConfig {
        model: Some("chosen:example/model:v1".into()),
        system_prompt: "prompt-sentinel".into(),
        ..Default::default()
    };
    let (agent, _) = create_agent_db(&mut account, "agent", &config, &AgentMeta::default()).await?;
    let root = agent.id();
    let read_key = account.add_private_key(Some("fixture-reader")).await?;
    let txn = agent.database().new_transaction().await?;
    txn.get_settings()?
        .set_auth_key(&read_key, AuthKey::active(None, Permission::Read))
        .await?;
    txn.commit().await?;
    let actor = DatabaseKey::with_identity(
        account.get_signing_key(&read_key)?,
        SigKey::from_pubkey(&read_key),
    );
    let before = verified(agent.database()).await?;

    // Demotion of a valid write is deliberate: opportunistic verification in
    // an ordinary latest read would promote it and move the verified cut.
    agent
        .write_config(&AgentDbConfig {
            model: Some("another:model".into()),
            ..config.clone()
        })
        .await?;
    let pending = verified(agent.database()).await?;
    assert_ne!(before, pending);
    instance
        .demote_to_unverified(&root, &pending.tips()[0])
        .await?;
    assert_eq!(verified(agent.database()).await?, before);

    let source: Config = serde_yaml::from_str(SOURCE)?;
    let chosen = selection(&root);
    // The handle carries the writer's key and diagnostic scope; only the
    // supplied Read key and the retained verified frontier should matter.
    let diagnostic = AgentDb::from_database(agent.database().clone().allow_unverified());
    let mapping = observe(&source, &diagnostic, &actor, &chosen)
        .await
        .unwrap();
    assert_eq!(verified(agent.database()).await?, before);
    assert_eq!(mapping.version, 1);
    assert_eq!(mapping.source_peer, "operator-selected");
    assert_eq!(mapping.agent_root, root);
    assert_eq!(mapping.legacy_backend, "chosen");
    assert!(mapping.requires_local_endpoint_and_secret_confirmation);
    assert_eq!(
        mapping.review,
        [ReviewRequirement::ConfirmConfiguredEffortSupport]
    );
    assert_eq!(
        mapping.unknown,
        [
            Unknown::OtherSupportedEfforts,
            Unknown::Modalities,
            Unknown::Tools,
            Unknown::ContextWindow,
            Unknown::MaxOutput
        ]
    );
    let alias = mapping
        .profile
        .alias(mapping.profile.default_alias())
        .unwrap();
    assert_eq!(alias.id, "primary");
    assert_eq!(
        alias.default_reasoning,
        Reasoning::Effort(ReasoningEffort::None)
    );
    let route = mapping.profile.candidate(&alias.candidates[0]).unwrap();
    assert_eq!(route.backend_id, "portable-backend");
    assert_eq!(route.wire_model, "example/model:v1");
    assert_eq!(route.api, ModelApi::ChatCompletions);
    assert_eq!(route.reasoning_dialect, Dialect::TopLevel);
    assert_eq!(route.max_output, None);
    for output in [serde_json::to_string(&mapping)?, format!("{mapping:?}")] {
        assert!(!output.contains("sentinel"));
        assert!(!output.contains("https://"));
    }

    let actor_without_read = DatabaseKey::new(PrivateKey::generate());
    assert_eq!(
        observe(&source, &agent, &actor_without_read, &chosen).await,
        Err(Refusal::AgentSnapshotUnavailable)
    );
    let mut ambiguous = source.clone();
    let backends = ambiguous.backends.as_mut().unwrap();
    backends.push(backends[1].clone());
    assert_eq!(
        observe(&ambiguous, &agent, &actor, &chosen).await,
        Err(Refusal::AmbiguousBackend)
    );
    assert_eq!(verified(agent.database()).await?, before);
    drop((diagnostic, agent, account, instance));

    let instance = Instance::open_backend(Box::new(Sqlite::connect(&url).await?)).await?;
    // No latest database read/verification on reopen before the assertions.
    let reopened = AgentDb::from_database(Database::open(&instance, &root).await?);
    assert_eq!(verified(reopened.database()).await?, before);
    assert_eq!(
        observe(&source, &reopened, &actor, &chosen).await,
        Ok(mapping)
    );
    assert_eq!(verified(reopened.database()).await?, before);
    let engine = reopened.database().backend()?.local_engine().unwrap();
    assert_eq!(engine.snapshot(&root).await?, pending);
    assert_eq!(reopened.read_config_at(&before).await?, config);
    Ok(())
}

#[tokio::test]
async fn sqlite_preview_refuses_stripped_profile_after_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("preview.db").display()
    );
    let (instance, mut account) = Instance::create_backend(
        Box::new(Sqlite::connect(&url).await?),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let legacy = AgentDbConfig {
        model: Some("chosen:example/model:v1".into()),
        ..Default::default()
    };
    let (agent, key) =
        create_agent_db(&mut account, "agent", &legacy, &AgentMeta::default()).await?;
    let root = agent.id();
    let actor = DatabaseKey::new(account.get_signing_key(&key)?);
    let source: Config = serde_yaml::from_str(SOURCE)?;
    let chosen = selection(&root);
    let clean = observe(&source, &agent, &actor, &chosen).await.unwrap();
    agent
        .write_config(&AgentDbConfig {
            inference: Some(clean.profile.clone()),
            ..legacy.clone()
        })
        .await?;
    let profiled = verified(agent.database()).await?;
    assert_eq!(observe(&source, &agent, &actor, &chosen).await, Ok(clean));
    assert_eq!(verified(agent.database()).await?, profiled);

    // An older writer can drop inference during an unrelated edit while
    // keeping exactly the saved route the operator wants to preview.
    let stripped = AgentDbConfig {
        system_prompt: "updated-prompt-sentinel".into(),
        ..legacy
    };
    agent.write_config(&stripped).await?;
    let before = verified(agent.database()).await?;
    assert_ne!(before, profiled);
    drop((agent, account, instance));

    let instance = Instance::open_backend(Box::new(Sqlite::connect(&url).await?)).await?;
    let reopened = AgentDb::from_database(Database::open(&instance, &root).await?);
    assert_eq!(verified(reopened.database()).await?, before);
    assert_eq!(reopened.read_config_at(&before).await?, stripped);
    assert_eq!(
        observe(&source, &reopened, &actor, &chosen).await,
        Err(Refusal::AgentNeedsReconciliation)
    );
    assert_eq!(verified(reopened.database()).await?, before);
    Ok(())
}

#[tokio::test]
async fn preview_refuses_wrong_targets_conflicting_profiles_and_sibling_tips() -> Result<()> {
    let (_instance, mut account) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let config = AgentDbConfig::default();
    let (agent, key) =
        create_agent_db(&mut account, "agent", &config, &AgentMeta::default()).await?;
    let root = agent.id();
    let actor = DatabaseKey::new(account.get_signing_key(&key)?);
    let source: Config = serde_yaml::from_str(SOURCE)?;
    let chosen = selection(&root);
    let mapping = observe(&source, &agent, &actor, &chosen).await.unwrap();
    assert_eq!(
        mapping.review,
        [
            ReviewRequirement::ChooseUnspecifiedAgentModel,
            ReviewRequirement::ConfirmConfiguredEffortSupport
        ]
    );
    let before = verified(agent.database()).await?;

    let other = account.create_database(Doc::new(), &key).await?;
    write_marker(&other, KIND_SESSION, "not an agent").await?;
    let wrapped = AgentDb::from_database(other.clone());
    let other_before = verified(&other).await?;
    assert_eq!(
        observe(&source, &wrapped, &actor, &chosen).await,
        Err(Refusal::WrongAgentRoot)
    );
    assert_eq!(
        observe(&source, &wrapped, &actor, &selection(other.root_id())).await,
        Err(Refusal::NotAgentDatabase)
    );
    assert_eq!(verified(&other).await?, other_before);
    assert_eq!(verified(agent.database()).await?, before);

    agent
        .write_config(&AgentDbConfig {
            inference: Some(mapping.profile),
            ..config
        })
        .await?;
    let conflicting = verified(agent.database()).await?;
    assert_eq!(
        observe(
            &source,
            &agent,
            &actor,
            &Selection {
                alias_label: "Other Label",
                ..chosen
            }
        )
        .await,
        Err(Refusal::ExistingProfileConflict)
    );
    assert_eq!(verified(agent.database()).await?, conflicting);

    let db = agent.database();
    let txn = db.new_transaction_at(&before).await?;
    txn.get_settings()?
        .as_doc_store()
        .set_string("fixture", "sibling")
        .await?;
    let sibling = txn.commit().await?;
    let siblings = Snapshot::from([conflicting.tips()[0].clone(), sibling]);
    assert_eq!(verified(db).await?, siblings);
    assert_eq!(
        observe(&source, &agent, &actor, &chosen).await,
        Err(Refusal::AgentNeedsSingleTip)
    );
    assert_eq!(verified(db).await?, siblings);
    Ok(())
}
