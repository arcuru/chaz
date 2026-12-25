use super::*;
use crate::{
    agent_db::{AgentDbConfig, AgentMeta, CONFIG_STORE, create_agent_db},
    agent_record::{self, Stored},
    db_kind::{DISPLAY_NAME_KEY, KIND_AGENT, KIND_KEY, META_STORE, stage_marker},
    session::update_meta_on_db,
};
use eidetica::{
    AccountSession, Instance, NewAccount,
    auth::{AuthKey, Permission},
    backend::{BackendImpl, VerificationStatus, database::Sqlite},
    crdt::Doc,
    store::DocStore,
};

async fn write_raw(database: &Database, field: &str, value: &str) -> anyhow::Result<ID> {
    let txn = database.new_transaction().await?;
    txn.get_store::<DocStore>(META_STORE)
        .await?
        .set_string(field, value)
        .await?;
    Ok(txn.commit().await?)
}

pub(crate) async fn entries(engine: &dyn BackendImpl, root: &ID) -> anyhow::Result<BTreeSet<ID>> {
    Ok(engine
        .get_tree(root)
        .await?
        .iter()
        .map(|e| e.id())
        .collect())
}

pub(crate) struct SqliteFixture {
    pub(crate) database: Database,
    pub(crate) account: AccountSession,
    pub(crate) instance: Instance,
    actor: DatabaseKey,
    pub(crate) agents: [AgentDb; 2],
    fixture: Fixture,
    pub(crate) disk: tempfile::TempDir,
}

fn sqlite_url(disk: &tempfile::TempDir, mode: &str) -> String {
    format!(
        "sqlite://{}?mode={mode}",
        disk.path().join("legacy.db").display()
    )
}

impl SqliteFixture {
    pub(crate) async fn reopen() -> anyhow::Result<Self> {
        let disk = tempfile::tempdir()?;
        let (instance, mut account) = Instance::create_backend(
            Box::new(Sqlite::connect(&sqlite_url(&disk, "rwc")).await?),
            NewAccount::with_password("test", "test-password"),
        )
        .await?;
        let owner = account.get_default_key()?;
        let reader = account.add_private_key(Some("preview-reader")).await?;
        let db = account.create_database(Doc::new(), &owner).await?;
        let root = db.root_id().clone();
        let mut agents = Vec::new();
        for name in ["first", "second"] {
            let (agent, _) = create_agent_db(
                &mut account,
                name,
                &AgentDbConfig::default(),
                &AgentMeta::default(),
            )
            .await?;
            agents.push(agent);
        }
        let mut fixture = Fixture::with_roots(agents[0].id(), agents[1].id());
        fixture
            .routes
            .push(choice(&fixture.a, "third", "unmodified", "a-unmodified"));
        fixture.profiles = profiles(&fixture.routes);
        fixture.root = root.clone();
        for agent in &agents {
            let txn = agent.database().new_transaction().await?;
            txn.get_settings()?
                .set_auth_key(&reader, AuthKey::active(None, Permission::Read))
                .await?;
            agent_record::stage(
                &txn,
                CONFIG_STORE,
                &AgentDbConfig {
                    inference: Some(fixture.profiles[&agent.id()].clone()),
                    ..Default::default()
                },
            )
            .await?;
            txn.commit().await?;
        }
        let txn = db.new_transaction().await?;
        txn.get_settings()?
            .set_auth_key(&reader, AuthKey::active(None, Permission::Read))
            .await?;
        stage_marker(&txn, KIND_SESSION, "legacy fixture").await?;
        txn.commit().await?;
        update_meta_on_db(&db, |meta| meta.clone_from(&fixture.meta)).await?;
        fixture.at = Snapshot::from([write_raw(&db, "reasoning_overrides", RAW_REASONING).await?]);
        drop((db, agents, account, instance));

        let instance = Instance::connect(&sqlite_url(&disk, "rw")).await?;
        let account = instance.login_account("test", "test-password").await?;
        // Deliberately use the owner handle with an independent Read-only actor.
        let database = account.open_database(&root).await?;
        let actor = DatabaseKey::new(account.get_signing_key(&reader)?);
        // Open in reverse attachment order; current Agent names do not match
        // Session names either. Neither can be used to pair sources.
        let agents = [
            AgentDb::from_database(account.open_database(&fixture.b).await?),
            AgentDb::from_database(account.open_database(&fixture.a).await?),
        ];
        Ok(Self {
            database,
            account,
            instance,
            actor,
            agents,
            fixture,
            disk,
        })
    }

    #[cfg(unix)]
    pub(crate) async fn reconnect(
        self,
    ) -> anyhow::Result<(Instance, AccountSession, tempfile::TempDir)> {
        let Self {
            disk,
            instance,
            account,
            database,
            agents,
            ..
        } = self;
        drop((instance, account, database, agents));
        let instance = Instance::connect(&sqlite_url(&disk, "rw")).await?;
        let account = instance.login_account("test", "test-password").await?;
        Ok((instance, account, disk))
    }

    #[cfg(unix)]
    pub(crate) async fn preview(&self, reviewed: Option<&Review>) -> Result<Preview, Refusal> {
        // Preview the source alone. A separate target must read its own intent.
        self.run(self.source(), reviewed).await
    }

    fn source(&self) -> LegacySession<'_> {
        LegacySession {
            peer: PEER,
            root: &self.fixture.root,
            database: &self.database,
            actor: &self.actor,
        }
    }

    async fn run(
        &self,
        source: LegacySession<'_>,
        reviewed: Option<&Review>,
    ) -> Result<Preview, Refusal> {
        source
            .preview(
                &self.agents,
                &self.fixture.routes,
                &BTreeMap::new(),
                reviewed,
            )
            .await
    }
}

#[tokio::test]
async fn reopened_session_preview_uses_only_verified_cut_and_refuses_stale_review()
-> anyhow::Result<()> {
    let fx = SqliteFixture::reopen().await?;
    let f = &fx.fixture;
    let engine = fx.instance.backend().local_engine().unwrap();
    let agent_a = engine.verified_snapshot(&f.a).await?;
    let agent_b = engine.verified_snapshot(&f.b).await?;

    // The pending edit changes the attachment, selected alias and raw pins.
    // None of those updates belong in a review of the verified ancestor.
    let txn = fx.database.new_transaction_at(&f.at).await?;
    let meta = txn.get_store::<DocStore>(META_STORE).await?;
    let mut agents = f.meta.agents.clone();
    agents[1].display_name = "renamed-second".into();
    meta.set_string("agents", serde_json::to_string(&agents)?)
        .await?;
    meta.delete("agent_models").await?;
    meta.delete("reasoning_overrides").await?;
    let pending = txn.commit().await?;
    let next = Snapshot::from([pending.clone()]);
    engine
        .update_verification_status(&pending, VerificationStatus::Unverified)
        .await?;
    let before = entries(&*engine, &f.root).await?;

    let Preview::NeedsReview(review) = fx.run(fx.source(), None).await.unwrap() else {
        panic!("legacy Session did not yield a review");
    };
    assert_eq!(review.at, f.at);
    for agent in &fx.agents {
        let at = engine.verified_snapshot(&agent.id()).await?;
        let (_, expected) = agent.read_config_bound(&at).await?;
        assert_eq!(review.agents[&agent.id()].config, expected);
    }
    assert_eq!(
        review.agents[&f.a].intent.alias.as_deref(),
        Some("a-common")
    );
    assert_eq!(
        review.agents[&f.b].intent.alias.as_deref(),
        Some("b-special")
    );
    for (root, common, special) in [
        (&f.a, "a-common", "a-special"),
        (&f.b, "b-common", "b-special"),
    ] {
        assert_eq!(
            to_value(&review.agents[root].intent.by_alias)?,
            json!({
                (common): {"reasoning": "provider_default"},
                (special): {"reasoning": {"effort": "none"}}
            })
        );
    }
    assert!(matches!(
        fx.run(fx.source(), Some(&review)).await,
        Ok(Preview::Proposed(_))
    ));
    assert_eq!(engine.verified_snapshot(&f.root).await?, f.at);
    assert_eq!(
        engine.get_verification_status(&pending).await?,
        VerificationStatus::Unverified
    );
    assert_eq!(entries(&*engine, &f.root).await?, before);

    // Once the rename becomes accepted, the previous review cannot be reused.
    assert_eq!(fx.database.verify().await?.verified, 1);
    assert_eq!(
        fx.run(fx.source(), Some(&review)).await,
        Err(Refusal::ReviewedMappingChanged)
    );
    let Preview::NeedsReview(updated) = fx.run(fx.source(), None).await.unwrap() else {
        panic!("updated Session did not yield a review");
    };
    assert_eq!(
        updated.agents[&f.b].intent.alias.as_deref(),
        Some("b-common")
    );
    assert!(
        updated
            .agents
            .values()
            .all(|row| row.intent.by_alias.is_empty())
    );
    assert_eq!(updated.at, next);
    assert_eq!(engine.verified_snapshot(&f.root).await?, next);
    assert_eq!(entries(&*engine, &f.root).await?, before);
    assert_eq!(engine.verified_snapshot(&f.a).await?, agent_a);
    assert_eq!(engine.verified_snapshot(&f.b).await?, agent_b);
    Ok(())
}

#[tokio::test]
async fn reopened_session_preview_binds_exact_agent_revisions_without_promotion()
-> anyhow::Result<()> {
    let fx = SqliteFixture::reopen().await?;
    let f = &fx.fixture;
    let engine = fx.instance.backend().local_engine().unwrap();
    let agent = &fx.agents[1];
    let agent_cut = engine.verified_snapshot(&f.a).await?;
    let (typed_before, reference) = agent.read_config_bound(&agent_cut).await?;

    // Change only a field the typed reader does not know. Routes and typed
    // config stay identical, but the whole stored record and its cut differ.
    let txn = agent.database().new_transaction_at(&agent_cut).await?;
    let Some(Stored::Native(mut fields)) = Stored::read_in(&txn, CONFIG_STORE).await? else {
        panic!("expected a native Agent record");
    };
    fields.insert("future_field".into(), json!("private-config-sentinel"));
    agent_record::stage(&txn, CONFIG_STORE, &fields).await?;
    let pending = txn.commit().await?;
    engine
        .update_verification_status(&pending, VerificationStatus::Unverified)
        .await?;

    let mut before = BTreeMap::new();
    for root in [&f.root, &f.a, &f.b] {
        before.insert(root, entries(&*engine, root).await?);
    }
    let Preview::NeedsReview(review) = fx.run(fx.source(), None).await.unwrap() else {
        panic!("legacy Session did not yield a review");
    };
    assert_eq!(review.agents[&f.a].config, reference);
    assert_eq!(engine.verified_snapshot(&f.a).await?, agent_cut);
    assert_eq!(
        engine.get_verification_status(&pending).await?,
        VerificationStatus::Unverified
    );
    assert!(matches!(
        fx.run(fx.source(), Some(&review)).await,
        Ok(Preview::Proposed(_))
    ));

    assert_eq!(agent.database().verify().await?.verified, 1);
    let accepted = Snapshot::from([pending]);
    let (typed_after, changed) = agent.read_config_bound(&accepted).await?;
    assert_eq!(typed_before, typed_after);
    assert_ne!(reference.record_digest, changed.record_digest);
    assert_eq!(
        fx.run(fx.source(), Some(&review)).await,
        Err(Refusal::ReviewedMappingChanged)
    );
    let Preview::NeedsReview(mut updated) = fx.run(fx.source(), None).await.unwrap() else {
        panic!("changed Agent revision did not require review");
    };
    assert_eq!(updated.agents[&f.a].config, changed);
    assert!(!serde_json::to_string(&updated)?.contains("private-config-sentinel"));
    assert!(matches!(
        fx.run(fx.source(), Some(&updated)).await,
        Ok(Preview::Proposed(_))
    ));
    updated.agents.get_mut(&f.a).unwrap().config.record_digest = "0".repeat(64);
    assert_eq!(
        fx.run(fx.source(), Some(&updated)).await,
        Err(Refusal::ReviewedMappingChanged)
    );
    updated.agents.get_mut(&f.a).unwrap().config = reference;
    assert_eq!(updated, review, "no route or Session mapping changed");
    assert_eq!(engine.verified_snapshot(&f.root).await?, f.at);
    assert_eq!(engine.verified_snapshot(&f.a).await?, accepted);
    for (root, entries_before) in before {
        assert_eq!(entries(&*engine, root).await?, entries_before);
    }
    Ok(())
}

#[tokio::test]
async fn reopened_session_preview_requires_exact_readable_profiled_agent_sources()
-> anyhow::Result<()> {
    let mut fx = SqliteFixture::reopen().await?;
    let f = &fx.fixture;
    let engine = fx.instance.backend().local_engine().unwrap();
    let restricted = fx.account.add_private_key(Some("partial-reader")).await?;
    let (b, a) = (&fx.agents[0], &fx.agents[1]);
    for db in [&fx.database, b.database()] {
        let txn = db.new_transaction().await?;
        txn.get_settings()?
            .set_auth_key(&restricted, AuthKey::active(None, Permission::Read))
            .await?;
        txn.commit().await?;
    }
    let restricted_actor = DatabaseKey::new(fx.account.get_signing_key(&restricted)?);
    let (substitute, _) = create_agent_db(
        &mut fx.account,
        "historic-first",
        &a.read_config().await?,
        &AgentMeta::default(),
    )
    .await?;
    let txn = substitute.database().new_transaction().await?;
    txn.get_settings()?
        .set_auth_key(
            &fx.actor.public_key(),
            AuthKey::active(None, Permission::Read),
        )
        .await?;
    txn.commit().await?;
    let substitute_root = substitute.id();
    let mut before = BTreeMap::new();
    for root in [&f.root, &f.a, &f.b, &substitute_root] {
        before.insert(root, entries(&*engine, root).await?);
    }
    let Preview::NeedsReview(review) = fx.run(fx.source(), None).await.unwrap() else {
        panic!("legacy Session did not yield a review");
    };
    for (sources, why) in [
        (vec![b.clone()], Refusal::MissingAgentSource),
        (vec![b.clone(), b.clone()], Refusal::DuplicateIdentity),
        (vec![b.clone(), substitute], Refusal::OrphanIdentity),
    ] {
        assert_eq!(
            fx.source()
                .preview(&sources, &f.routes, &BTreeMap::new(), Some(&review))
                .await,
            Err(why)
        );
    }
    let refusal = fx
        .run(
            LegacySession {
                actor: &restricted_actor,
                ..fx.source()
            },
            Some(&review),
        )
        .await
        .unwrap_err();
    assert_eq!(
        refusal,
        Refusal::Agent(agent::Refusal::AgentSnapshotUnavailable)
    );
    assert_eq!(
        serde_json::to_value(&refusal)?,
        json!({"agent":"agent_snapshot_unavailable"})
    );
    for (root, entries_before) in before {
        assert_eq!(entries(&*engine, root).await?, entries_before);
    }

    for (raw, why) in [
        (json!({}), Refusal::MissingAgentProfile),
        (
            json!({"inference": null}),
            Refusal::Agent(agent::Refusal::AgentConfigUnavailable),
        ),
    ] {
        agent_record::write(a.database(), CONFIG_STORE, &raw).await?;
        let at = engine.verified_snapshot(&f.a).await?;
        let before = entries(&*engine, &f.a).await?;
        assert_eq!(fx.run(fx.source(), None).await, Err(why));
        assert_eq!(engine.verified_snapshot(&f.a).await?, at);
        assert_eq!(entries(&*engine, &f.a).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn reopened_session_preview_refuses_unauthorized_or_invalid_source_without_writes()
-> anyhow::Result<()> {
    let mut fx = SqliteFixture::reopen().await?;
    let engine = fx.instance.backend().local_engine().unwrap();
    let root = &fx.fixture.root;
    let outsider = fx
        .account
        .add_private_key(Some("not-a-session-reader"))
        .await?;
    let outsider = DatabaseKey::new(fx.account.get_signing_key(&outsider)?);
    let other_root = &fx.fixture.a;
    for (source, why) in [
        (
            LegacySession {
                actor: &outsider,
                ..fx.source()
            },
            Refusal::SessionSnapshotUnavailable,
        ),
        (
            LegacySession {
                root: other_root,
                ..fx.source()
            },
            Refusal::WrongSessionRoot,
        ),
    ] {
        let before = entries(&*engine, root).await?;
        assert_eq!(fx.run(source, None).await, Err(why));
        assert_eq!(entries(&*engine, root).await?, before);
    }
    for (field, raw) in [
        (
            "reasoning_overrides",
            r#"{"[\"first\",\"team/common:v1\"]":null,"[\"first\",\"team/common:v1\"]":"none"}"#,
        ),
        (
            "reasoning_overrides",
            r#"{"private-sentinel": "unknown-effort"}"#,
        ),
        (
            "agent_models",
            r#"{"historic-second":"first:team/common:v1","historic-\u0073econd":"second:anthropic/special"}"#,
        ),
        ("agent_models", "[]"),
        ("agents", "{}"),
    ] {
        let good = engine.verified_snapshot(root).await?;
        let txn = fx.database.new_transaction_at(&good).await?;
        let meta = txn.get_store::<DocStore>(META_STORE).await?;
        let original = meta.get_string(field).await?;
        let cut = Snapshot::from([write_raw(&fx.database, field, raw).await?]);
        let before = entries(&*engine, root).await?;
        let refusal = fx.run(fx.source(), None).await.unwrap_err();
        assert_eq!(refusal, Refusal::InvalidLegacyMetadata);
        assert_eq!(
            serde_json::to_string(&refusal)?,
            r#""invalid_legacy_metadata""#
        );
        assert_eq!(engine.verified_snapshot(root).await?, cut);
        assert_eq!(entries(&*engine, root).await?, before);
        let txn = fx.database.new_transaction_at(&cut).await?;
        assert_eq!(
            txn.get_store::<DocStore>(META_STORE)
                .await?
                .get_string(field)
                .await?,
            raw
        );
        write_raw(&fx.database, field, &original).await?;
    }
    write_raw(&fx.database, KIND_KEY, KIND_AGENT).await?;
    let before = entries(&*engine, root).await?;
    assert_eq!(
        fx.run(fx.source(), None).await,
        Err(Refusal::NotSessionDatabase)
    );
    assert_eq!(entries(&*engine, root).await?, before);
    let legacy = Snapshot::from([write_raw(&fx.database, KIND_KEY, KIND_SESSION).await?]);
    // Even an empty reserved Store is a format trace, not legacy history.
    let txn = fx.database.new_transaction_at(&legacy).await?;
    txn.get_store::<DocStore>("conversation_contract_v1")
        .await?;
    let traced = txn.commit().await?;
    let before = entries(&*engine, root).await?;
    assert_eq!(fx.run(fx.source(), None).await, Err(Refusal::NotLegacy));
    assert_eq!(entries(&*engine, root).await?, before);
    // A second accepted tip is not a cue to pick or merge them.
    let sibling = fx.database.new_transaction_at(&legacy).await?;
    sibling
        .get_store::<DocStore>(META_STORE)
        .await?
        .set_string(DISPLAY_NAME_KEY, "sibling")
        .await?;
    let joined = Snapshot::from([sibling.commit().await?, traced]);
    let before = entries(&*engine, root).await?;
    assert_eq!(
        fx.run(fx.source(), None).await,
        Err(Refusal::SessionNeedsSingleTip)
    );
    assert_eq!(engine.verified_snapshot(root).await?, joined);
    assert_eq!(entries(&*engine, root).await?, before);
    Ok(())
}
