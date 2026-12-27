//! Direct jobs pin their target's Role instructions, not its individual configuration.

use super::{MAX_CONCURRENT_LLM_CALLS, Server};
use crate::agent::AgentRegistry;
use crate::agent_db::{AgentDbConfig, AgentMeta, SKILLS_STORE, Skill, create_agent_db};
use crate::backends::BackendManager;
use crate::extension::{
    Extension, HookKind, Scope, ScopeCtx, instance::InstantiateFuture, manifest::ExtensionManifest,
};
use crate::extensions::skills::SkillsExtension;
use crate::role_db::{RoleBinding, RoleDb};
use crate::runtime::RuntimeMessage;
use crate::session::jobs::{JobState, read_accepted_job};
use crate::session::{Session, SessionRegistry};
use crate::test_support::{MockBackend, context_hub, permissive_security};
use eidetica::auth::types::{AuthKey, Permission, SigKey};
use eidetica::backend::database::Sqlite;
use eidetica::store::{DocStore, Table};
use eidetica::{AccountSession, Database, Instance, NewAccount};
use std::sync::Arc;
use std::time::Duration;

const PASSWORD: &str = "test-password";
const A: &str = "alpha";
const B: &str = "beta";
const ADDENDUM_A: &str = "alpha-private-addendum";
const ADDENDUM_B: &str = "beta-private-addendum";
const R1: &str = "shared-role-first-instructions";
const R2: &str = "shared-role-second-instructions";
const SAME_NAME_ROLE: &str = "different-role-with-the-same-name";
const LEGACY_ROLE: &str = "legacy-session-role-metadata";
const LIVE_SKILL: &str = "alpha-live-skill-catalog-marker";
const HISTORICAL_TASK: &str = "Run the already accepted unbound review";
const INVALID_PIN_TASK: &str = "Review after the accepted pin becomes invalid";
const DONE: &str = "fixture job finished";

/// Keep the real per-session catalog but skip the Global disk scan and tools.
struct DbOnlySkills(SkillsExtension);

impl Extension for DbOnlySkills {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn supported_hooks(&self) -> &[HookKind] {
        self.0.supported_hooks()
    }

    fn manifest(&self) -> ExtensionManifest {
        self.0.manifest()
    }

    fn scopes(&self) -> &[Scope] {
        &[Scope::PerSession]
    }

    fn instantiate<'a>(&'a self, ctx: ScopeCtx<'a>) -> InstantiateFuture<'a> {
        self.0.instantiate(ctx)
    }
}

async fn boot(
    instance: Instance,
    user: AccountSession,
) -> anyhow::Result<(Arc<Server>, Arc<MockBackend>)> {
    let (agents_index, banks, skill_banks) = crate::hosted_index::build_from_user(&user).await?;
    let agents = Arc::new(AgentRegistry::default());
    let registry = Arc::new(SessionRegistry::new(instance, user, agents.clone()).await?);
    let mut hub = context_hub().await;
    hub.install_all(vec![Arc::new(DbOnlySkills(SkillsExtension::new(
        registry.clone(),
        agents_index.clone(),
        skill_banks.clone(),
    )))])
    .await?;
    let mock = Arc::new(MockBackend::new());
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    let server = Server::new(
        registry,
        agents,
        agents_index,
        banks,
        skill_banks,
        Default::default(),
        Arc::new(crate::tool::ToolPolicyRegistry::empty()),
        permissive_security(),
        Default::default(),
        Default::default(),
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(hub),
        backend,
        Arc::new(crate::mcp::McpRegistry::new()),
        Some(crate::instance::ExecutorCapability::for_test()),
    );
    server
        .load_hosted_agents(server.agent_index().list(), &[])
        .await;
    // Explicit adoption lets us control exactly when each persisted job is runnable.
    Ok((server, mock))
}

async fn parent(server: &Server, agent: &str) -> String {
    let entry = server.agent_index().find_by_name(agent).unwrap();
    let (id, _) = server.registry().create_session(Some("cli")).await.unwrap();
    server
        .registry()
        .attach_agent_to_session(&id.0, &entry)
        .await
        .unwrap();
    id.0
}

async fn add_live_skill(server: &Server) {
    let entry = server.agent_index().find_by_name(A).unwrap();
    let db = server
        .registry()
        .open_agent_db(&entry.db_id, Some(&entry.pubkey))
        .await
        .unwrap()
        .unwrap();
    let txn = db.database().new_transaction().await.unwrap();
    txn.get_store::<Table<Skill>>(SKILLS_STORE)
        .await
        .unwrap()
        .insert(Skill {
            name: "fixture-skill".into(),
            description: LIVE_SKILL.into(),
            body: "Fixture skill body".into(),
            timestamp: chrono::Utc::now(),
            tags: Vec::new(),
        })
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

/// A reversible storage fault after durable acceptance, not a rejected new submission.
async fn replace_stored_pin(
    db: &Database,
    mut acceptance: crate::session::jobs::AcceptedAgentJob,
    revision: Option<&str>,
) -> anyhow::Result<()> {
    let txn = db.new_transaction().await?;
    let store = txn.get_store::<DocStore>("job_request").await?;
    let doc = store.get_all().await?;
    let mut request = doc
        .get("v2")
        .and_then(eidetica::crdt::doc::Value::as_doc)
        .expect("bound request")
        .clone();
    if let Some(revision) = revision {
        // Keep both records consistent so validation reaches exact Role lookup.
        acceptance.pin.as_mut().unwrap().role.revision = revision.into();
    }
    request.set(
        "pin",
        serde_json::to_string(&acceptance.pin.as_ref().unwrap())?,
    );
    store.set_node("v2", request).await?;
    // Only the fixture bypasses the strict writer, to exercise the reader.
    txn.get_store::<DocStore>("job_acceptance")
        .await?
        .set_string("v2", serde_json::to_string(&acceptance)?)
        .await?;
    txn.commit().await?;
    Ok(())
}

async fn assert_dispatch(
    server: &Server,
    mock: &MockBackend,
    id: &str,
    task: &str,
    expected: &[&str],
) {
    let before = mock.recorded_calls().len();
    mock.push_text(DONE);
    assert!(server.adopt_indexed_job(id).await.unwrap(), "adopt {task}");
    assert_eq!(
        server
            .wait_job(id, Duration::from_secs(15))
            .await
            .unwrap()
            .state,
        JobState::Succeeded {
            text: Some(DONE.into())
        },
        "dispatch {task}"
    );
    let calls = mock.recorded_calls();
    assert_eq!(calls.len(), before + 1, "exactly one request for {task}");
    let call = &calls[before];
    assert!(call.tools.is_empty());
    assert!(
        call.messages
            .iter()
            .any(|msg| matches!(msg, RuntimeMessage::User(text) if text.contains(task))),
        "{task}: {call:?}"
    );
    let request = format!("{:?}", call.messages);
    for marker in [
        ADDENDUM_A,
        ADDENDUM_B,
        R1,
        R2,
        SAME_NAME_ROLE,
        LEGACY_ROLE,
        LIVE_SKILL,
    ] {
        if expected.contains(&marker) {
            assert!(
                call.messages.iter().any(
                    |msg| matches!(msg, RuntimeMessage::System(text) if text.contains(marker))
                ),
                "missing {marker} for {task}: {call:?}"
            );
        } else {
            assert!(
                !request.contains(marker),
                "unexpected {marker} for {task}: {call:?}"
            );
        }
    }
}

#[tokio::test]
async fn queued_bound_direct_job_refreshes_individual_config_after_capacity() -> anyhow::Result<()>
{
    const OLD_MODEL: &str = "alpha-original-model";
    const NEW_MODEL: &str = "alpha-updated-model";
    const TASK: &str = "Review using the accepted Role";

    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("queued.db").display()
    );
    let (instance, mut user) = Box::pin(Instance::create_backend(
        Box::new(Sqlite::connect(&url).await?),
        NewAccount::with_password("queued-role-job", PASSWORD),
    ))
    .await?;
    for (name, addendum) in [(A, ADDENDUM_A), (B, ADDENDUM_B)] {
        Box::pin(create_agent_db(
            &mut user,
            name,
            &AgentDbConfig {
                system_prompt: addendum.into(),
                model: Some(if name == A { OLD_MODEL } else { "beta-model" }.into()),
                tools: Some(vec!["calculate".into(), "get_time".into()]),
                max_spawn_depth: Some(2),
                ..Default::default()
            },
            &AgentMeta::default(),
        ))
        .await?;
    }
    let (role, key) = Box::pin(RoleDb::create(&mut user, "reviewer", R1)).await?;
    let first = role.read(None).await?.revision;
    let (server, mock) = Box::pin(boot(instance, user)).await?;
    server.tools.register(crate::tools::Calculate);
    server.tools.register(crate::tools::GetTime);
    let target = server.agent_index().find_by_name(A).unwrap();
    Box::pin(server.bind_role(&target.db_id, role.id(), &first, &key)).await?;
    let target_db = server
        .registry()
        .open_agent_db(&target.db_id, Some(&target.pubkey))
        .await?
        .unwrap();
    let parent_b = parent(&server, B).await;
    let held = server
        .semaphore
        .clone()
        .try_acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)?;
    let before = server.owned_tasks.lock().unwrap().len();
    let id = Box::pin(server.submit_agent_job(&parent_b, A, TASK)).await?;
    assert!(Box::pin(server.adopt_indexed_job(&id)).await?);

    // This fixture has no other runnable turns or task producers. The server
    // tracks the capacity waiter after resolving the target for dispatch.
    tokio::time::timeout(Duration::from_secs(15), async {
        while server.owned_tasks.lock().unwrap().len() == before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("server did not install the job capacity waiter");
    assert_eq!(server.owned_tasks.lock().unwrap().len(), before + 1);
    assert!(server.processing.lock().await.contains(&id));
    assert_eq!(server.job_status(&id).await?.state, JobState::Queued);
    assert!(mock.recorded_calls().is_empty());

    let (_, child) = server.registry().open_session(&id).await?;
    let accepted = read_accepted_job(&child)
        .await?
        .expect("accepted bound job");
    assert_eq!(accepted.parent_id, parent_b);
    assert_eq!(accepted.definition.target, A);
    assert_eq!(accepted.definition.allowed_tools, ["calculate", "get_time"]);
    assert_eq!(accepted.pin.as_ref().unwrap().role.revision, first);

    let mut cfg = target_db.read_config().await?;
    cfg.model = Some(NEW_MODEL.into());
    cfg.tools = Some(vec!["calculate".into()]);
    let RoleBinding::V1 { pin, .. } = cfg.role_binding.as_ref().expect("target bound to Role");
    assert_eq!(pin.revision, first);
    target_db.write_config(&cfg).await?;
    let second = role.publish(&first, R2).await?;
    Box::pin(server.bind_role(&target.db_id, role.id(), &second, &key)).await?;

    mock.push_text(DONE);
    drop(held);
    assert_eq!(
        server.wait_job(&id, Duration::from_secs(15)).await?.state,
        JobState::Succeeded {
            text: Some(DONE.into())
        }
    );
    server.shutdown().await;
    assert_eq!(read_accepted_job(&child).await?, Some(accepted));
    let calls = mock.recorded_calls();
    let [call] = calls.as_slice() else {
        panic!("expected one backend request: {calls:?}");
    };
    let tools: Vec<_> = call.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(
        (call.model.as_str(), tools.as_slice()),
        (NEW_MODEL, &["calculate"][..])
    );
    assert!(
        call.messages.iter().any(|msg| matches!(msg,
            RuntimeMessage::System(text) if text.contains(R1) && text.contains(ADDENDUM_A)
        )),
        "missing the accepted Role or target addendum: {call:?}"
    );
    assert!(
        !call.messages.iter().any(|msg| matches!(msg,
            RuntimeMessage::System(text) if text.contains(R2) || text.contains(ADDENDUM_B)
        )),
        "unexpected current Role or parent addendum: {call:?}"
    );
    assert!(
        call.messages.iter().any(|msg| matches!(msg,
            RuntimeMessage::User(text) if text.contains(TASK)
        )),
        "missing job directive: {call:?}"
    );
    Ok(())
}

#[tokio::test]
async fn direct_jobs_keep_accepted_role_across_restart_and_unbind() -> anyhow::Result<()> {
    tokio::time::timeout(
        Duration::from_secs(120),
        Box::pin(async {
            let dir = tempfile::tempdir()?;
            let url = format!("sqlite://{}?mode=rwc", dir.path().join("jobs.db").display());
            let old_task = "Run the pre-restart review";
            let (instance, user, role, reader, admin_key) = Box::pin(async {
                let (instance, mut user) = Instance::create_backend(
                    Box::new(Sqlite::connect(&url).await?),
                    NewAccount::with_password("role-jobs", PASSWORD),
                )
                .await?;
                for (name, addendum) in [(A, ADDENDUM_A), (B, ADDENDUM_B)] {
                    create_agent_db(
                        &mut user,
                        name,
                        &AgentDbConfig {
                            system_prompt: addendum.into(),
                            model: Some("test-model".into()),
                            tools: Some(Vec::new()),
                            max_spawn_depth: Some(2),
                            ..Default::default()
                        },
                        &AgentMeta::default(),
                    )
                    .await?;
                }
                let (role, admin_key) = RoleDb::create(&mut user, "reviewer", R1).await?;
                let (same_name, _) = RoleDb::create(&mut user, "reviewer", SAME_NAME_ROLE).await?;
                assert_ne!(role.id(), same_name.id());
                assert_eq!(
                    role.read(None).await?.display_name,
                    same_name.read(None).await?.display_name
                );
                let reader = user.add_private_key(None).await?;
                let admin = user.open_database_with_key(role.id(), &admin_key).await?;
                let txn = admin.new_transaction().await?;
                txn.get_settings()?
                    .set_auth_key(&reader, AuthKey::active(None, Permission::Read))
                    .await?;
                txn.commit().await?;
                user.map_key(&reader, role.id(), SigKey::from_pubkey(&reader))
                    .await?;
                let read_only = user.open_database_with_key(role.id(), &reader).await?;
                assert_eq!(read_only.current_permission().await?, Permission::Read);

                Ok::<_, anyhow::Error>((instance, user, role, reader, admin_key))
            })
            .await?;
            // Give the pre-restart executor its own task. Await its shutdown
            // before constructing any of the new executor's resources.
            let root = role.id().clone();
            let owner = instance.clone();
            let (old_id, old_acceptance, historical_id, invalid_id, parent_a, parent_b, reader) =
                tokio::spawn(async move {
                    let (server, mock) = Box::pin(boot(owner, user)).await?;
                    let a = server.agent_index().find_by_name(A).unwrap().db_id;
                    let b = server.agent_index().find_by_name(B).unwrap().db_id;
                    let first = role.read(None).await?.revision;
                    assert!(
                        server
                            .bind_role(&a, role.id(), &"0".repeat(64), &reader)
                            .await
                            .is_err()
                    );
                    let (parent_a, parent_b) = (parent(&server, A).await, parent(&server, B).await);
                    let held = server
                        .semaphore
                        .clone()
                        .try_acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)?;
                    let historical_id = server
                        .submit_agent_job(&parent_b, A, HISTORICAL_TASK)
                        .await?;
                    assert!(server.adopt_indexed_job(&historical_id).await?);
                    let (sid, historical_db) =
                        server.registry().open_session(&historical_id).await?;
                    assert!(
                        read_accepted_job(&historical_db)
                            .await?
                            .unwrap()
                            .pin
                            .is_none()
                    );
                    Session::new(sid, historical_db)
                        .await
                        .update_meta(|meta| {
                            meta.role_name = Some("reviewer".into());
                            meta.role_prompt = Some(LEGACY_ROLE.into());
                        })
                        .await?;
                    let downgrade = server
                        .submit_agent_job(&parent_b, A, "staged before binding")
                        .await?;
                    for id in [&a, &b] {
                        server.bind_role(id, role.id(), &first, &reader).await?;
                    }
                    let stale = server
                        .submit_agent_job(&parent_b, &a.to_string(), "staged before adoption")
                        .await?;
                    let old_id = server.submit_agent_job(&parent_b, A, old_task).await?;
                    let (_, child) = server.registry().open_session(&old_id).await?;
                    assert!(server.adopt_indexed_job(&old_id).await?);
                    let accepted = read_accepted_job(&child)
                        .await?
                        .expect("durable acceptance before Role update");
                    assert_eq!(accepted.definition.target, A);
                    let pin = accepted.pin.as_ref().unwrap();
                    assert_eq!(pin.agent_id, a.to_string());
                    assert_eq!(pin.role.role_id, role.id().to_string());
                    assert_eq!(pin.role.revision, first);
                    assert!(!serde_json::to_string(&accepted)?.contains(R1));
                    let invalid_id = server
                        .submit_agent_job(&parent_b, A, INVALID_PIN_TASK)
                        .await?;
                    assert!(server.adopt_indexed_job(&invalid_id).await?);
                    assert_eq!(
                        server.job_status(&invalid_id).await?.state,
                        JobState::Queued
                    );
                    let second = role.publish(&first, R2).await?;
                    server.bind_role(&a, role.id(), &second, &reader).await?;
                    role.retire(&second).await?;
                    assert_eq!(
                        server
                            .bind_role(&b, role.id(), &second, &reader)
                            .await
                            .unwrap_err()
                            .to_string(),
                        "Role retired"
                    );
                    for id in [downgrade, stale] {
                        assert!(server.adopt_indexed_job(&id).await?);
                        let (_, db) = server.registry().open_session(&id).await?;
                        assert!(read_accepted_job(&db).await?.is_none());
                        assert!(
                            crate::session::jobs::read_job_rejection(&db)
                                .await?
                                .unwrap()
                                .contains("adopted Role differs")
                        );
                    }
                    server.shutdown().await;
                    assert!(
                        mock.recorded_calls().is_empty(),
                        "old job must not start before restart"
                    );
                    drop(held);
                    Ok::<_, anyhow::Error>((
                        old_id,
                        accepted,
                        historical_id,
                        invalid_id,
                        parent_a,
                        parent_b,
                        reader,
                    ))
                })
                .await??;

            // Restart Chaz, not the storage owner. No Server, index, registry,
            // AccountSession or model mock is reused on the second boot.
            let user = instance.login_account("role-jobs", PASSWORD).await?;
            let (server, mock) = Box::pin(boot(instance, user)).await?;
            let (_, invalid_db) = server.registry().open_session(&invalid_id).await?;
            let valid = read_accepted_job(&invalid_db)
                .await?
                .expect("accepted bound job");
            let missing_revision = "0".repeat(64);
            for (revision, expected_error) in [
                (missing_revision.as_str(), "unknown Role revision"),
                ("not-a-revision", "malformed JSON job record"),
            ] {
                replace_stored_pin(&invalid_db, valid.clone(), Some(revision)).await?;
                assert_eq!(
                    server
                        .adopt_indexed_job(&invalid_id)
                        .await
                        .unwrap_err()
                        .to_string(),
                    expected_error
                );
                assert!(
                    mock.recorded_calls().is_empty(),
                    "invalid pin reached the backend"
                );
            }
            replace_stored_pin(&invalid_db, valid, None).await?;
            assert_dispatch(
                &server,
                &mock,
                &invalid_id,
                INVALID_PIN_TASK,
                &[ADDENDUM_A, R1],
            )
            .await;
            assert_dispatch(
                &server,
                &mock,
                &historical_id,
                HISTORICAL_TASK,
                &[ADDENDUM_A],
            )
            .await;
            for (target, parent, task, addendum, role) in [
                (
                    A,
                    &parent_b,
                    "Review with alpha's adopted revision",
                    ADDENDUM_A,
                    R2,
                ),
                (
                    B,
                    &parent_a,
                    "Review with beta's original revision",
                    ADDENDUM_B,
                    R1,
                ),
            ] {
                let id = server.submit_agent_job(parent, target, task).await?;
                assert_dispatch(&server, &mock, &id, task, &[addendum, role]).await;
                if target == A {
                    // Old acceptance predates this change; beta must not see it either.
                    add_live_skill(&server).await;
                }
            }

            let a = server.agent_index().find_by_name(A).unwrap().db_id;
            server.unbind_role(&a).await?;
            assert_dispatch(
                &server,
                &mock,
                &old_id,
                old_task,
                &[ADDENDUM_A, R1, LIVE_SKILL],
            )
            .await;
            let (_, child) = server.registry().open_session(&old_id).await?;
            assert_eq!(read_accepted_job(&child).await?, Some(old_acceptance));

            let task = "Review after alpha unbound the Role";
            let id = server.submit_agent_job(&parent_b, A, task).await?;
            assert_dispatch(&server, &mock, &id, task, &[ADDENDUM_A, LIVE_SKILL]).await;

            // A previously validated pin is not a grant. The Account still has
            // Admin, but the exact adopted reader must remain authorized.
            let before = mock.recorded_calls().len();
            let b = server.agent_index().find_by_name(B).unwrap().db_id;
            server.set_role_routing(&b, true).await?;
            let admin = server
                .registry()
                .user_lock()
                .await
                .open_database_with_key(&root, &admin_key)
                .await?;
            let txn = admin.new_transaction().await?;
            txn.get_settings()?.revoke_auth_key(&reader).await?;
            txn.commit().await?;
            assert!(server.validate_accepted_job(&child).await.is_err());
            let denied = server
                .submit_agent_job(&parent_a, B, "reader revoked")
                .await?;
            assert!(server.adopt_indexed_job(&denied).await.is_err());
            let (_, denied_db) = server.registry().open_session(&denied).await?;
            assert!(read_accepted_job(&denied_db).await?.is_none());
            server.set_role_routing(&b, false).await?;
            server.unbind_role(&b).await?;
            assert_eq!(mock.recorded_calls().len(), before);
            server.shutdown().await;
            Ok(())
        }),
    )
    .await
    .expect("Role job restart scenario stalled")
}
