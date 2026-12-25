//! Durable jobs pin their target's Role instructions, not its individual configuration.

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
const LOST_ACK_TASK: &str = "Reconcile the pre-restart Role job";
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
async fn explicit_role_jobs_pin_order_and_recheck_on_adoption() -> anyhow::Result<()> {
    use crate::session::execution::ordered_starts;
    use crate::session::jobs::{PinnedTargetKind, read_job_rejection};

    const PARENT: &str = "dispatcher";
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("route.db").display()
    );
    let (instance, mut user) = Box::pin(Instance::create_backend(
        Box::new(Sqlite::connect(&url).await?),
        NewAccount::with_password("explicit-role-jobs", PASSWORD),
    ))
    .await?;
    for (name, addendum) in [(A, ADDENDUM_A), (B, ADDENDUM_B), (PARENT, "")] {
        Box::pin(create_agent_db(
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
        ))
        .await?;
    }
    // The Role name intentionally collides with the direct target below.
    let (role, key) = Box::pin(RoleDb::create(&mut user, B, R1)).await?;
    let revision = role.read(None).await?.revision;
    let role_id = role.id().to_string();
    let (server, mock) = Box::pin(boot(instance, user)).await?;
    let a = server.agent_index().find_by_name(A).unwrap().db_id;
    let b = server.agent_index().find_by_name(B).unwrap().db_id;
    server
        .role_routes
        .set(std::collections::HashMap::from([
            (role_id.clone(), vec![a.to_string(), b.to_string()]),
            (a.to_string(), vec![a.to_string(), a.to_string()]),
            (b.to_string(), vec![a.to_string(), "beta".into()]),
        ]))
        .unwrap();
    for agent in [&a, &b] {
        Box::pin(server.bind_role(agent, role.id(), &revision, &key)).await?;
        Box::pin(server.set_role_routing(agent, true)).await?;
    }
    let parent_id = parent(&server, PARENT).await;
    let initial = server.registry().list_sessions().await?.len();
    for (address, reason) in [
        (&parent_id, "missing Role preference"),
        (&a.to_string(), "duplicate Agent"),
        (&b.to_string(), "invalid Agent DB ID"),
    ] {
        let error = Box::pin(server.submit_role_job(&parent_id, address, "invalid order"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
    // A is unknown, then known but denied admission. Neither case can
    // fall through to B even though it could handle this job.
    server.mark_hosted_indices_complete();
    let alpha = server.agent_index().find_by_id(&a).unwrap();
    server.agent_index().unregister(&a);
    let unknown = Box::pin(server.submit_role_job(&parent_id, &role_id, "unknown"))
        .await
        .unwrap_err();
    assert_eq!(unknown.to_string(), "Role candidate not hosted");
    server.agent_index().register(alpha);
    for depth in [0, 2] {
        Box::pin(server.update_agent_config(&a, false, false, |cfg| {
            cfg.max_spawn_depth = Some(depth);
            Ok(())
        }))
        .await?;
        if depth == 0 {
            let denied = Box::pin(server.submit_role_job(&parent_id, &role_id, "denied"))
                .await
                .unwrap_err();
            assert_eq!(denied.to_string(), "spawn depth exceeds Agent ceiling");
        }
    }
    assert_eq!(server.registry().list_sessions().await?.len(), initial);

    // Exercise the actual tool on a persisted parent turn, including the
    // individual alias when an Agent and a Role have the same name.
    use crate::tool::Tool;
    let (sid, db) = server.registry().open_session(&parent_id).await?;
    let mut session = Session::new(sid, db).await;
    let turn = session
        .add_entry(crate::session::SessionEntry {
            sender: PARENT.into(),
            content: "dispatch".into(),
            timestamp: chrono::Utc::now(),
            entry_type: crate::session::EntryType::Ack,
            metadata: None,
            routing: None,
        })
        .await?;
    let mut ctx = crate::test_support::tool_context(
        Arc::new(tokio::sync::Mutex::new(session)),
        server.tools.clone(),
    );
    ctx.turn_request_id = Some(turn);
    let tool = crate::tools::SpawnAgent {
        server: Default::default(),
    };
    tool.server.set(server.clone());
    for (kind, target, agent, addendum, task) in [
        (PinnedTargetKind::Role, A, &a, ADDENDUM_A, "First eligible"),
        (PinnedTargetKind::Direct, B, &b, ADDENDUM_B, "Direct beta"),
        (
            PinnedTargetKind::Role,
            B,
            &b,
            ADDENDUM_B,
            "Skip opted-out alpha",
        ),
    ] {
        if kind == PinnedTargetKind::Role && target == B {
            Box::pin(server.set_role_routing(&a, false)).await?;
        }
        let args = if kind == PinnedTargetKind::Role {
            serde_json::json!({"role_ref": role_id, "task": task})
        } else {
            serde_json::json!({"agent": target, "task": task})
        };
        let response: serde_json::Value =
            serde_json::from_str(&tool.execute(args, &ctx).await.unwrap())?;
        assert_eq!(response["state"], "pending");
        let id = response["session_db_id"].as_str().unwrap();
        Box::pin(assert_dispatch(&server, &mock, id, task, &[addendum, R1])).await;
        let (_, child) = server.registry().open_session(id).await?;
        let accepted = read_accepted_job(&child).await?.expect("accepted job");
        assert_eq!(accepted.parent_id, parent_id);
        let pin = accepted.pin.expect("bound target pin");
        assert_eq!(pin.target_kind, kind);
        assert_eq!(pin.agent_id, agent.to_string());
        assert_eq!(pin.role.role_id, role_id);
        assert_eq!(pin.role.revision, revision);
        assert_eq!(ordered_starts(&child).await?.len(), 1);
    }

    Box::pin(server.set_role_routing(&b, false)).await?;
    let published = server.registry().list_sessions().await?.len();
    assert_eq!(
        Box::pin(server.submit_role_job(&parent_id, &role_id, "No eligible Agent"))
            .await
            .unwrap_err()
            .to_string(),
        "no eligible Role candidate"
    );
    assert_eq!(server.registry().list_sessions().await?.len(), published);

    Box::pin(server.set_role_routing(&b, true)).await?;
    let races = [
        "Forged direct",
        "New earlier match",
        "Pending opt-out",
        "Pending adoption",
        "Pending retirement",
    ];
    let second = role.publish(&revision, R2).await?;
    for task in races {
        let prefer_a = task != "New earlier match";
        Box::pin(server.set_role_routing(&a, prefer_a)).await?;
        let id = Box::pin(server.submit_role_job(&parent_id, &role_id, task)).await?;
        let (_, child) = server.registry().open_session(&id).await?;
        let request = SessionRegistry::read_job_request(&child).await?;
        let pin = request.pin.expect("pending Role pin");
        assert_eq!(pin.target_kind, PinnedTargetKind::Role);
        assert_eq!(pin.agent_id, if prefer_a { &a } else { &b }.to_string());
        assert_eq!(server.job_status(&id).await?.state, JobState::Pending);

        match task {
            "Forged direct" => {
                // Direct dispatch to A would be legal, but this was not one.
                let txn = child.new_transaction().await?;
                let store = txn.get_store::<DocStore>("job_request").await?;
                let mut record = store
                    .get_all()
                    .await?
                    .get("v2")
                    .unwrap()
                    .as_doc()
                    .unwrap()
                    .clone();
                let mut forged = pin;
                forged.target_kind = PinnedTargetKind::Direct;
                record.set("pin", serde_json::to_string(&forged)?);
                store.set_node("v2", record).await?;
                txn.commit().await?;
            }
            "New earlier match" => {
                Box::pin(server.set_role_routing(&a, true)).await?;
            }
            "Pending opt-out" => {
                Box::pin(server.set_role_routing(&a, false)).await?;
            }
            "Pending adoption" => {
                Box::pin(server.bind_role(&a, role.id(), &second, &key)).await?;
            }
            _ => role.retire(&second).await?,
        }
        for _ in 0..2 {
            assert!(Box::pin(server.adopt_indexed_job(&id)).await?);
        }
        assert!(read_job_rejection(&child).await?.is_some(), "{task}");
        assert!(read_accepted_job(&child).await?.is_none(), "{task}");
        assert!(
            crate::session::try_read_meta_from_db(&child)
                .await?
                .agents
                .is_empty()
        );
        assert!(ordered_starts(&child).await?.is_empty(), "{task}");
    }
    server.shutdown().await;
    assert_eq!(mock.recorded_calls().len(), 3);
    assert_eq!(
        server.registry().list_sessions().await?.len(),
        published + races.len()
    );
    Ok(())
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
            let (old_id, old_acceptance, historical_id, invalid_id, routed_id, parents, reader) =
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
                    // Lose the response *after* the catalog commit. Reconcile
                    // just the returned handle, without a second submission.
                    server
                        .role_routes
                        .set(std::collections::HashMap::from([(
                            role.id().to_string(),
                            vec![a.to_string(), b.to_string()],
                        )]))
                        .unwrap();
                    for id in [&a, &b] {
                        server.set_role_routing(id, true).await?;
                    }
                    let before = server.registry().list_sessions().await?;
                    server
                        .lose_publication_ack
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    let error = Box::pin(server.submit_role_job(
                        &parent_b,
                        &role.id().to_string(),
                        LOST_ACK_TASK,
                    ))
                    .await
                    .unwrap_err()
                    .to_string();
                    let mut after = server.registry().list_sessions().await?;
                    after.retain(|row| {
                        !before
                            .iter()
                            .any(|old| old.session_db_id == row.session_db_id)
                    });
                    assert_eq!(after.len(), 1);
                    let routed_id = after.pop().unwrap().session_db_id;
                    assert!(error.contains("outcome uncertain") && error.contains(&routed_id));
                    assert!(server.adopt_indexed_job(&routed_id).await?);
                    assert_eq!(server.job_status(&routed_id).await?.state, JobState::Queued);
                    let second = role.publish(&first, R2).await?;
                    server.bind_role(&a, role.id(), &second, &reader).await?;
                    role.retire(&second).await?;
                    // Read the queued records without running them. The mock assertions
                    // after restart below check the corresponding actual requests.
                    {
                        use crate::inspection::{Target, inspect_agents};
                        let user = server.registry().user_lock().await;
                        for (id, target) in [(&old_id, Target::Direct), (&routed_id, Target::Role)]
                        {
                            let report = Box::pin(inspect_agents(
                                &user,
                                &Default::default(),
                                None,
                                &a.to_string(),
                                Some(&b.to_string()),
                                Some(id),
                            ))
                            .await;
                            let rendered = format!("{report:?}");
                            for private in [
                                R1,
                                R2,
                                ADDENDUM_A,
                                ADDENDUM_B,
                                old_task,
                                LOST_ACK_TASK,
                                &reader.to_string(),
                            ] {
                                assert!(!rendered.contains(private));
                            }
                            let primary = report.primary.unwrap();
                            let alternate = report.comparison.unwrap().unwrap();
                            assert!(primary.individual.inline && alternate.individual.inline);
                            assert!(alternate.session.is_none());
                            let adopted = primary.common.unwrap().unwrap();
                            let members = adopted.local.unwrap().members;
                            assert!(members.contains(&a) && members.contains(&b));
                            assert_eq!(adopted.role.selected, second);
                            let other = alternate.common.unwrap().unwrap();
                            assert_eq!(other.role.selected, first);
                            assert_eq!(other.role.current, second);
                            let assignment = primary.session.unwrap().unwrap().assignment.unwrap();
                            assert_eq!(assignment.target, target);
                            assert_eq!(assignment.acceptance.unwrap().tools, 0);
                            let pin = assignment.pin.unwrap().unwrap();
                            assert_eq!(pin.selected, first);
                            assert_eq!(pin.current, second);
                            assert!(pin.retired);
                        }
                    }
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
                        routed_id,
                        (parent_a, parent_b),
                        reader,
                    ))
                })
                .await??;

            let (parent_a, parent_b) = parents;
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

            // No routes on the restarted Server. A is now unbound and the
            // Role retired; neither condition rewrites the accepted choice.
            let count = server.registry().list_sessions().await?.len();
            assert_dispatch(
                &server,
                &mock,
                &routed_id,
                LOST_ACK_TASK,
                &[ADDENDUM_A, R1, LIVE_SKILL],
            )
            .await;
            let (_, routed) = server.registry().open_session(&routed_id).await?;
            let pin = read_accepted_job(&routed).await?.unwrap().pin.unwrap();
            assert_eq!(
                pin.target_kind,
                crate::session::jobs::PinnedTargetKind::Role
            );
            assert_eq!(pin.agent_id, a.to_string());
            assert!(server.adopt_indexed_job(&routed_id).await?);
            assert_eq!(
                crate::session::execution::ordered_starts(&routed)
                    .await?
                    .len(),
                1
            );
            assert_eq!(server.registry().list_sessions().await?.len(), count);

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
            {
                use crate::inspection::{ReadFailure, inspect_agents};
                let user = server.registry().user_lock().await;
                let report = Box::pin(inspect_agents(
                    &user,
                    &Default::default(),
                    None,
                    &a.to_string(),
                    Some(&b.to_string()),
                    Some(&routed_id),
                ))
                .await;
                let rendered = format!("{report:?}");
                assert!(!rendered.contains(&root.to_string()));
                assert!(!rendered.contains(&pin.role.revision));
                assert!(matches!(
                    report.comparison.unwrap().unwrap().common,
                    Some(Err(ReadFailure::Denied))
                ));
                let job = report
                    .primary
                    .unwrap()
                    .session
                    .unwrap()
                    .unwrap()
                    .assignment
                    .unwrap();
                assert!(matches!(job.pin, Some(Err(ReadFailure::Denied))));
            }
            assert!(server.validate_accepted_job(&child).await.is_err());
            assert!(server.validate_accepted_job(&routed).await.is_err());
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
