//! Direct jobs pin their target's Role instructions at acceptance, not its live skills.

use super::{MAX_CONCURRENT_LLM_CALLS, Server};
use crate::agent::AgentRegistry;
use crate::agent_db::{AgentDbConfig, AgentMeta, SKILLS_STORE, Skill, create_agent_db};
use crate::backends::BackendManager;
use crate::extension::{
    Extension, HookKind, Scope, ScopeCtx, instance::InstantiateFuture, manifest::ExtensionManifest,
};
use crate::extensions::skills::SkillsExtension;
use crate::role_db::RoleDb;
use crate::runtime::RuntimeMessage;
use crate::session::SessionRegistry;
use crate::session::jobs::{JobState, read_accepted_job};
use crate::test_support::{MockBackend, context_hub, permissive_security};
use eidetica::auth::types::{AuthKey, Permission, SigKey};
use eidetica::backend::database::Sqlite;
use eidetica::store::Table;
use eidetica::{AccountSession, Instance, NewAccount};
use std::sync::Arc;
use std::time::Duration;

const PASSWORD: &str = "test-password";
const A: &str = "alpha";
const B: &str = "beta";
const ADDENDUM_A: &str = "alpha-private-addendum";
const ADDENDUM_B: &str = "beta-private-addendum";
const R1: &str = "shared-role-first-instructions";
const R2: &str = "shared-role-second-instructions";
const LIVE_SKILL: &str = "alpha-live-skill-catalog-marker";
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
    for marker in [ADDENDUM_A, ADDENDUM_B, R1, R2, LIVE_SKILL] {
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
            let (old_id, old_acceptance, parent_a, parent_b, reader) = tokio::spawn(async move {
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
                let downgrade = server
                    .submit_agent_job(&parent_b, A, "staged before binding")
                    .await?;
                for id in [&a, &b] {
                    server.bind_role(id, role.id(), &first, &reader).await?;
                }
                let stale = server
                    .submit_agent_job(&parent_b, &a.to_string(), "staged before adoption")
                    .await?;
                let held = server
                    .semaphore
                    .clone()
                    .try_acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)?;
                let old_id = server.submit_agent_job(&parent_b, A, old_task).await?;
                let (_, child) = server.registry().open_session(&old_id).await?;
                assert!(server.adopt_indexed_job(&old_id).await?);
                let accepted = read_accepted_job(&child)
                    .await?
                    .expect("durable acceptance before Role update");
                assert_eq!(accepted.definition.target, A);
                let pin = accepted.pin.as_ref().unwrap();
                assert_eq!(pin.agent_id, a.to_string());
                assert_eq!(pin.role.revision, first);
                assert!(!serde_json::to_string(&accepted)?.contains(R1));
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
                Ok::<_, anyhow::Error>((old_id, accepted, parent_a, parent_b, reader))
            })
            .await??;

            // Restart Chaz, not the storage owner. No Server, index, registry,
            // AccountSession or model mock is reused on the second boot.
            let user = instance.login_account("role-jobs", PASSWORD).await?;
            let (server, mock) = Box::pin(boot(instance, user)).await?;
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
