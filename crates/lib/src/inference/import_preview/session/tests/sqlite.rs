use super::*;
use crate::{
    agent_db::{AgentDbConfig, AgentMeta, create_agent_db},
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

async fn entries(engine: &dyn BackendImpl, root: &ID) -> anyhow::Result<BTreeSet<ID>> {
    Ok(engine
        .get_tree(root)
        .await?
        .iter()
        .map(|e| e.id())
        .collect())
}

struct SqliteFixture {
    database: Database,
    account: AccountSession,
    instance: Instance,
    actor: DatabaseKey,
    fixture: Fixture,
    _disk: tempfile::TempDir,
}

impl SqliteFixture {
    async fn reopen() -> anyhow::Result<Self> {
        let disk = tempfile::tempdir()?;
        let url = format!(
            "sqlite://{}?mode=rwc",
            disk.path().join("legacy.db").display()
        );
        let (instance, mut account) = Instance::create_backend(
            Box::new(Sqlite::connect(&url).await?),
            NewAccount::with_password("test", "test-password"),
        )
        .await?;
        let owner = account.get_default_key()?;
        let reader = account.add_private_key(Some("preview-reader")).await?;
        let db = account.create_database(Doc::new(), &owner).await?;
        let root = db.root_id().clone();
        let mut roots = Vec::new();
        for name in ["first", "second"] {
            let (agent, _) = create_agent_db(
                &mut account,
                name,
                &AgentDbConfig::default(),
                &AgentMeta::default(),
            )
            .await?;
            roots.push(agent.id());
        }
        let mut fixture = Fixture::with_roots(roots.remove(0), roots.remove(0));
        fixture
            .routes
            .push(choice(&fixture.a, "third", "unmodified", "a-unmodified"));
        fixture.profiles = profiles(&fixture.routes);
        fixture.root = root.clone();
        let txn = db.new_transaction().await?;
        txn.get_settings()?
            .set_auth_key(&reader, AuthKey::active(None, Permission::Read))
            .await?;
        stage_marker(&txn, KIND_SESSION, "legacy fixture").await?;
        txn.commit().await?;
        update_meta_on_db(&db, |meta| meta.clone_from(&fixture.meta)).await?;
        fixture.at = Snapshot::from([write_raw(&db, "reasoning_overrides", RAW_REASONING).await?]);
        drop((db, account, instance));

        let instance = Instance::connect(&url).await?;
        let account = instance.login_account("test", "test-password").await?;
        // Deliberately use the owner handle with an independent Read-only actor.
        let database = account.open_database(&root).await?;
        let actor = DatabaseKey::new(account.get_signing_key(&reader)?);
        Ok(Self {
            database,
            account,
            instance,
            actor,
            fixture,
            _disk: disk,
        })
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
                &self.fixture.profiles,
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
    assert_eq!(review, f.review());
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
            r#"{"historic-second":"first:team/common:v1","historic-\u0073econd":"second:team/special"}"#,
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
