//! Executable example for the scoped-schedules user guide.
use super::*;
use crate::agent_db::{BankPermission, MemoryBankRef, MemoryEntry, ScheduleTarget};
use crate::grants::{Allowlist, FsGrant, Grants, JobScope};
use crate::role_db::RoleDb;
use crate::test_support::MockBackend;
use crate::tool::{Tool, ToolDescriptor, ToolError};
use crate::tool_host::{Capability, CapabilityResult, NativeToolHost};
use crate::tools::{ReadFile, SearchBackend, WebSearch, WriteFile};
use eidetica::auth::types::{AuthKey, Permission, SigKey};
use serde_json::{Value, json};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;

const QUERY: &str = "rust ownership guide";
const PUBLIC_RESULT: &str = "https://doc.rust-lang.org/book/ch04-00-understanding-ownership.html";
const HISTORY: &str = "HISTORY_SENTINEL: discuss lantern gardening";
const RECALL: &str = "RECALL_SENTINEL: lavender lens";
const SYSTEM: &str = "OWNER_PROMPT_SENTINEL";
const ROLE: &str = "COMMON_ROLE_SENTINEL";
const READ: &str = "INTERNAL_READ_SENTINEL";
const FINAL: &str = "Disposable todo recorded.";

// Use the real file grant check and real web_search tool, but no real HTTP
// or non-fixture filesystem calls. Unexpected capabilities fail closed.
struct OfflineHost {
    root: PathBuf,
    native: NativeToolHost,
    searches: AtomicUsize,
}

impl ToolHost for OfflineHost {
    fn request<'a>(
        &'a self,
        capability: &'a Capability,
        grants: &'a Grants,
    ) -> Pin<Box<dyn Future<Output = Result<CapabilityResult, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            match capability {
                Capability::HttpRequest { url, method, .. }
                    if url
                        == "https://search.example/search?q=rust+ownership+guide&format=json"
                        && method == "GET" =>
                {
                    self.searches.fetch_add(1, Ordering::SeqCst);
                    Ok(CapabilityResult::HttpResponse(
                        crate::tool_host::HttpResponse {
                            status: 200,
                            headers: Default::default(),
                            body: serde_json::to_vec(&json!({"results": [{
                                "title": "Understanding Ownership", "url": PUBLIC_RESULT,
                                "content": "The Rust Programming Language"
                            }]}))
                            .unwrap(),
                        },
                    ))
                }
                Capability::FileRead { path } | Capability::FileWrite { path, .. }
                    if std::path::Path::new(path).parent().is_some_and(|parent| {
                        parent == self.root || parent == self.root.join("allowed")
                    }) =>
                {
                    self.native.request(capability, grants).await
                }
                other => panic!("unexpected fixture capability: {other:?}"),
            }
        })
    }

    fn name(&self) -> &str {
        "offline-schedule-fixture"
    }
}

struct CountReads(Arc<AtomicUsize>);

impl Tool for CountReads {
    fn descriptor(&self) -> ToolDescriptor {
        ReadFile.descriptor()
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        ReadFile.execute(args, ctx)
    }
}

async fn run_once(
    server: &Server,
    owner: &DbEntry,
    adb: &crate::agent_db::AgentDb,
    id: &str,
    prompt: &str,
    target: ScheduleTarget,
) {
    let stale_target = match &target {
        ScheduleTarget::ScopedPinned { session_db_id, .. } => Some(ScheduleTarget::Pinned {
            session_db_id: session_db_id.clone(),
        }),
        _ => None,
    };
    let mut schedule = Schedule::new(
        id,
        Trigger::Interval {
            period: std::time::Duration::from_secs(1),
        },
        prompt,
        target,
    );
    schedule.max_fires = Some(1);
    adb.upsert_schedule(schedule).await.unwrap();
    if let Some(stale_target) = stale_target {
        // An old dispatch must not execute against a row that is now scoped,
        // even if the engine on this peer has not reloaded the row yet.
        server
            .fire_agent_schedule(AgentSchedulePayload {
                owner_agent_db_id: owner.db_id.to_string(),
                schedule_id: id.into(),
                generation: None,
                prompt: prompt.into(),
                target: serde_json::to_value(stale_target).unwrap(),
                one_shot: false,
            })
            .await
            .unwrap();
        assert_eq!(adb.find_schedule(id).await.unwrap().unwrap().fire_count, 0);
    }
    server
        .routine_engine()
        .unwrap()
        .register_agent(&owner.db_id.to_string(), adb)
        .await
        .unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        while !adb
            .list_schedule_fires()
            .await
            .unwrap()
            .iter()
            .any(|fire| fire.schedule_id == id)
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("bounded interval {id} must fire"));
    assert!(!adb.find_schedule(id).await.unwrap().unwrap().enabled);
}

#[tokio::test]
async fn scoped_schedule_search_and_todo() {
    let (_instance, registry) = crate::test_support::fresh_session_registry().await;
    let index = HostedIndex::empty("agent");
    let banks = HostedIndex::empty("bank");
    let skills = HostedIndex::empty("skill_bank");
    let tools = Arc::new(ToolRegistry::new());
    let mcp = Arc::new(crate::mcp::McpRegistry::new());
    let slot = crate::instance::ServerSlot::default();
    let mut hub = crate::extension::ExtensionHub::new();
    hub.set_session_registry(registry.clone());
    hub.set_hosted_index(index.clone());
    hub.set_peer_handles(Arc::new(crate::extension::PeerHandles {
        registry: registry.clone(),
        agent_index: index.clone(),
        memory_bank_index: banks.clone(),
        skill_bank_index: skills.clone(),
        embedder: None,
        secrets: None,
        server_slot: slot.clone(),
        mcp_registry: mcp.clone(),
        agent_state_allowlist: Default::default(),
        tool_registry: tools.clone(),
    }));
    hub.set_context_strategy_grant(&Default::default()).unwrap();
    hub.install_all(vec![
        Arc::new(crate::extensions::context::BaselineContext),
        Arc::new(crate::extensions::agent_schedule::AgentScheduleExtension::new(slot.clone())),
        Arc::new(crate::extensions::memory::MemoryExtension::new(
            registry.clone(),
            index.clone(),
            banks.clone(),
            None,
        )),
    ])
    .await
    .unwrap();
    let hub = Arc::new(hub);

    let dir = tempfile::tempdir().unwrap();
    let allowed = dir.path().join("allowed");
    std::fs::create_dir(&allowed).unwrap();
    let todo = allowed.join("todo.md");
    let other = allowed.join("other.md");
    let outside = dir.path().join("outside.md");
    let internal = dir.path().join("internal.txt");
    std::fs::write(&internal, READ).unwrap();
    let host = Arc::new(OfflineHost {
        root: dir.path().to_owned(),
        native: NativeToolHost::new(),
        searches: AtomicUsize::new(0),
    });
    let reads = Arc::new(AtomicUsize::new(0));
    tools.register(CountReads(reads.clone()));
    tools.register(WebSearch::new(vec![SearchBackend::Searxng {
        base_url: "https://search.example".into(),
    }]));
    tools.register(WriteFile);
    tools.register(crate::tools::Calculate);
    let model = Arc::new(MockBackend::new());
    let mut security = crate::test_support::permissive_security();
    security.auto_approved_tools.insert("write_file".into());
    let server = Server::new(
        registry.clone(),
        registry.agents.clone(),
        index,
        banks,
        skills,
        tools,
        Arc::new(crate::tool::ToolPolicyRegistry::empty()),
        security,
        HashMap::new(),
        Default::default(),
        host.clone(),
        hub.clone(),
        BackendManager::with_mock(model.clone(), crate::test_support::empty_secrets().await),
        mcp,
        Some(crate::instance::ExecutorCapability::for_test()),
    );
    slot.set(server.clone());
    let (owner, adb) = seed_agent(&server, &registry, "owner").await;
    let mut cfg = adb.read_config().await.unwrap();
    cfg.system_prompt = SYSTEM.into();
    cfg.tools = Some(
        ["read_file", "web_search", "write_file"]
            .map(String::from)
            .to_vec(),
    );
    adb.write_config(&cfg).await.unwrap();
    let (role_id, revision, admin, reader) = Box::pin(async {
        let mut account = registry.user_for_tests().await;
        let (role, admin_key) = RoleDb::create(&mut account, "schedule-role", ROLE)
            .await
            .unwrap();
        let role_id = role.id().clone();
        let admin = account
            .open_database_with_key(&role_id, &admin_key)
            .await
            .unwrap();
        let reader = account.add_private_key(None).await.unwrap();
        let txn = admin.new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_auth_key(&reader, AuthKey::active(None, Permission::Read))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        account
            .map_key(&reader, &role_id, SigKey::from_pubkey(&reader))
            .await
            .unwrap();
        (
            role_id,
            role.read(None).await.unwrap().revision,
            admin,
            reader,
        )
    })
    .await;
    Box::pin(server.bind_role(&owner.db_id, &role_id, &revision, &reader))
        .await
        .unwrap();
    let (bank, pubkey) = registry
        .create_new_memory_bank("schedule-notes", &Default::default())
        .await
        .unwrap();
    let bank_id = bank.id();
    registry
        .grant_on_memory_bank(
            &bank_id,
            &owner.pubkey,
            "schedule owner",
            BankPermission::Read,
        )
        .await
        .unwrap();
    adb.attach_memory_bank(MemoryBankRef {
        name: "schedule-notes".into(),
        db_id: bank_id.to_string(),
        permission: BankPermission::Read,
    })
    .await
    .unwrap();
    server.memory_bank_index().register(DbEntry {
        db_id: bank_id,
        display_name: "schedule-notes".into(),
        pubkey,
    });
    crate::tools::write_memory_entry(
        bank.database(),
        MemoryEntry {
            key: "lantern gardening".into(),
            value: RECALL.into(),
            timestamp: Utc::now(),
            tags: vec![],
        },
        None,
        None,
    )
    .await
    .unwrap();

    let (sid, db) = registry.create_session(Some("scoped-test")).await.unwrap();
    registry
        .attach_agent_to_session(&sid.0, &owner)
        .await
        .unwrap();
    let mut session = Session::new(sid.clone(), db.clone()).await;
    session
        .update_meta(|meta| {
            meta.capabilities.fs = Some(FsGrant {
                allow_write: Allowlist::Only(vec![allowed.display().to_string()]),
                ..Default::default()
            });
        })
        .await
        .unwrap();
    session
        .add_entry(SessionEntry {
            sender: "fixture".into(),
            content: HISTORY.into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();

    // Register after seeding history so it is the watcher baseline. Give
    // the interactive path no backend so it cannot call a model.
    server
        .register_session(
            &db,
            BackendManager::new(&None, crate::test_support::empty_secrets().await),
            Some(owner.display_name.clone()),
            None,
        )
        .await
        .unwrap();
    let engine = crate::routine::RoutineEngine::new(registry.chaz_peer().clone(), Some(hub))
        .await
        .unwrap();
    server.set_routine_engine(engine.clone());
    let runner = tokio::spawn(engine.clone().run());
    let read_args = json!({"path": internal, "offset": null, "limit": null}).to_string();
    model.push_tool_calls([("control-read".into(), "read_file".into(), read_args.clone())]);
    model.push_text("Broad owner control finished.");
    run_once(
        &server,
        &owner,
        &adb,
        "control",
        "Run the internal-read positive control.",
        ScheduleTarget::Pinned {
            session_db_id: sid.0.clone(),
        },
    )
    .await;
    let calls = model.recorded_calls();
    assert_eq!(calls.len(), 2);
    for marker in [ROLE, SYSTEM, HISTORY, RECALL] {
        assert!(
            format!("{:?}", calls[0].messages).contains(marker),
            "broad call missing {marker}: {:?}",
            calls[0].messages
        );
    }
    assert!(format!("{:?}", calls[1].messages).contains(READ));
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    // Revoke just the selected Role reader. The bound Agent and its session
    // retain their authority; only turns that need the common text must stop.
    let txn = admin.new_transaction().await.unwrap();
    txn.get_settings()
        .unwrap()
        .revoke_auth_key(&reader)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let prompt = format!(
        "Search the public web for '{QUERY}'. Write a single Markdown todo to {} to read the Rust Book result, including its URL.",
        todo.display()
    );
    let content = format!("- [ ] Read the Rust Book: {PUBLIC_RESULT}\n");
    model.push_tool_calls([
        ("read".into(), "read_file".into(), read_args),
        (
            "owner-denied".into(),
            "calculate".into(),
            json!({"expression":"1+1"}).to_string(),
        ),
        (
            "search".into(),
            "web_search".into(),
            json!({"query": QUERY, "max_results": 1}).to_string(),
        ),
    ]);
    model.push_tool_calls(
        [("other", &other), ("outside", &outside), ("todo", &todo)].map(|(id, path)| {
            (
                id.into(),
                "write_file".into(),
                json!({"path": path, "content": content}).to_string(),
            )
        }),
    );
    model.push_text(FINAL);
    run_once(
        &server,
        &owner,
        &adb,
        "scoped",
        &prompt,
        ScheduleTarget::ScopedPinned {
            session_db_id: sid.0.clone(),
            scope: JobScope {
                tools: ["web_search", "write_file", "calculate"]
                    .map(String::from)
                    .to_vec(),
                capabilities: Grants {
                    fs: Some(FsGrant {
                        allow_write: Allowlist::Only(vec![
                            todo.display().to_string(),
                            outside.display().to_string(),
                        ]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
        },
    )
    .await;
    engine.stop();
    runner.abort();
    let _ = runner.await;

    let calls = model.recorded_calls();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[2].messages, [runtime::RuntimeMessage::System(prompt)]);
    for call in &calls[2..] {
        assert_eq!(
            call.tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            ["web_search", "write_file"].into_iter().collect()
        );
        for marker in [ROLE, SYSTEM, HISTORY, RECALL, READ] {
            assert!(
                !format!("{:?}", call.messages).contains(marker),
                "scoped call leaked {marker}"
            );
        }
    }
    let result = |round: usize, id: &str| {
        calls[round]
            .messages
            .iter()
            .find_map(|message| match message {
                runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == id => {
                    Some(content.as_str())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no tool result for {id}"))
    };
    assert!(result(3, "read").contains("Unknown tool: read_file"));
    assert!(result(3, "owner-denied").contains("Unknown tool: calculate"));
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "scoped request ran the read handler"
    );
    assert_eq!(host.searches.load(Ordering::SeqCst), 1);
    assert!(result(3, "search").contains(PUBLIC_RESULT));
    for (id, path) in [("outside", &outside), ("other", &other)] {
        assert!(result(4, id).contains("outside the allowed paths"));
        assert!(!path.exists());
    }
    assert_eq!(std::fs::read_to_string(todo).unwrap(), content);
    let fires = adb.list_schedule_fires().await.unwrap();
    assert_eq!(fires.len(), 2);
    assert!(
        fires
            .iter()
            .any(|fire| fire.schedule_id == "scoped" && fire.session_db_id == sid.0)
    );
    assert!(
        Session::new(sid.clone(), db)
            .await
            .entries()
            .iter()
            .any(|entry| entry.entry_type == EntryType::Message && entry.content == FINAL)
    );
    let target = ScheduleTarget::Pinned {
        session_db_id: sid.0,
    };
    let prompt = "This ordinary bound wake must not reach the model.";
    let denied = Schedule::new(
        "revoked-role",
        Trigger::Interval {
            period: std::time::Duration::from_secs(1),
        },
        prompt,
        target.clone(),
    );
    adb.upsert_schedule(denied).await.unwrap();
    assert!(
        server
            .fire_agent_schedule(AgentSchedulePayload {
                owner_agent_db_id: owner.db_id.to_string(),
                schedule_id: "revoked-role".into(),
                generation: None,
                prompt: prompt.into(),
                target: serde_json::to_value(target).unwrap(),
                one_shot: false,
            })
            .await
            .is_err(),
        "ordinary bound wake must fail closed after Role reader revocation"
    );
    assert_eq!(model.recorded_calls().len(), 5);
    eprintln!(
        "scoped schedule: public search observed once; todo reread; no ambient context; read handler did not run; forbidden writes denied"
    );
    server.shutdown().await;
    slot.clear();
}
