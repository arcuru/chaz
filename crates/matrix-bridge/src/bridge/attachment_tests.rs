//! Disposable session registries and loopback Matrix HTTP only; no models.
use super::*;
use chaz_core::{
    agent::AgentRegistry,
    agent_db::{AgentDbConfig, AgentMeta, create_agent_db},
    session::{BridgeEventRole, EntryRouting, SessionRegistry, TransportRef},
    types::ConversationId,
};
use eidetica::{Database, Instance, NewAccount, backend::database::InMemory, store::DocStore};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path_regex, query_param},
};

const LOGIN: &str = "@bot:example.com";
const ROOM: &str = "!one:example.com";
const OTHER_ROOM: &str = "!two:example.com";

fn channels(stopped: tokio::sync::watch::Receiver<bool>) -> Channels {
    Channels {
        outbound: OutboundScope::new(stopped.clone()),
        ack_gate: Default::default(),
        bindings: Arc::new(Mutex::new(Some(HashMap::new()))),
        stopped,
        observer_tasks: Default::default(),
        feedback: Default::default(),
    }
}

struct Fixture {
    _instance: Instance,
    registry: Arc<SessionRegistry>,
    agent: DbEntry,
}
impl Fixture {
    async fn new() -> Self {
        let (instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("attachment", "test-password"),
        )
        .await
        .unwrap();
        let (agent_db, pubkey) = create_agent_db(
            &mut user,
            "default",
            &AgentDbConfig::default(),
            &AgentMeta {
                display_name: Some("default".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        instance.enable_sync().await.unwrap();
        let registry = Arc::new(
            SessionRegistry::new(instance.clone(), user, {
                let agents = AgentRegistry::default();
                agents
                    .register(chaz_core::agent::Agent::from_db_config(
                        "default",
                        &Default::default(),
                    ))
                    .unwrap();
                Arc::new(agents)
            })
            .await
            .unwrap(),
        );
        Self {
            _instance: instance,
            registry,
            agent: DbEntry {
                db_id: agent_db.id(),
                pubkey,
                display_name: "default".into(),
            },
        }
    }
    async fn bound(&self) -> Database {
        self.registry
            .get_or_create_conversational_channel_session(&self.agent, LOGIN, "matrix", LOGIN, ROOM)
            .await
            .unwrap()
            .1
    }
    async fn server(&self) -> Arc<Server> {
        use chaz_core::{
            backends::BackendManager,
            extension::ExtensionHub,
            hosted_index::HostedIndex,
            security::{LeakDetector, LeakPolicy, SecurityContext},
            tool::{ToolPolicyRegistry, ToolRegistry},
            tool_host::NativeToolHost,
        };
        let index = HostedIndex::empty("agent");
        index.register(self.agent.clone());
        Server::new(
            self.registry.clone(),
            self.registry.agents.clone(),
            index,
            HostedIndex::empty("bank"),
            HostedIndex::empty("skill_bank"),
            Arc::new(ToolRegistry::new()),
            Arc::new(ToolPolicyRegistry::empty()),
            SecurityContext {
                leak_detector: LeakDetector::new(LeakPolicy::default()),
                auto_approved_tools: HashSet::new(),
                approval_callback: None,
            },
            HashMap::new(),
            Default::default(),
            Arc::new(NativeToolHost::new()),
            Arc::new(ExtensionHub::new()),
            BackendManager::new(
                &None,
                SecretStore::new(self.registry.chaz_peer().clone()).await,
            ),
            Arc::new(chaz_core::mcp::McpRegistry::new()),
            None,
        )
    }
    fn route(&self, db: &Database) -> Arc<ChannelRoute> {
        let (stop, _) = tokio::sync::watch::channel(false);
        Arc::new(ChannelRoute {
            registry: Arc::downgrade(&self.registry),
            agent: self.agent.clone(),
            login_id: LOGIN.into(),
            channel: ROOM.into(),
            session_db_id: db.root_id().to_string(),
            active: Mutex::new(true),
            stop,
            ack_gate: Default::default(),
            feedback: Default::default(),
        })
    }
    async fn legacy_bind(&self, db: &Database, room: &str) {
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<DocStore>("transport_bindings")
            .await
            .unwrap()
            .set_string(
                serde_json::to_string(&("matrix", LOGIN, room)).unwrap(),
                "matrix",
            )
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }
}

#[tokio::test]
async fn pending_startup_room_does_not_hold_healthy_persisted_delivery() {
    let fx = Fixture::new().await;
    let (_http, room) = mock_room().await;
    let stalled = fx.bound().await;
    let (_, healthy) = fx
        .registry
        .get_or_create_conversational_channel_session(&fx.agent, LOGIN, "matrix", LOGIN, OTHER_ROOM)
        .await
        .unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let attached = Arc::new(channels(stopped));
    let startup = Arc::new(HashMap::from([(
        ROOM.into(),
        Arc::new(bootstrap::StartupRoom::default()),
    )]));
    let mut owner = JoinSet::new();
    let bindings = attached.clone();
    let server = fx.server().await;
    owner.spawn(async move {
        attach_registered_channels(
            &server,
            &room.client(),
            &bindings,
            LOGIN,
            "default",
            Arc::new(ApprovalRelay {
                slots: Mutex::default(),
            }),
            &workspace::RoomIndex::default(),
            &startup,
            true,
        )
        .await;
    });
    let healthy_key = (OTHER_ROOM.into(), healthy.root_id().to_string());
    let stalled_key = (ROOM.into(), stalled.root_id().to_string());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let installed = {
                let bindings = attached.bindings.lock().await;
                let bindings = bindings.as_ref().unwrap();
                assert!(!bindings.contains_key(&stalled_key));
                bindings.contains_key(&healthy_key)
            };
            if installed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a healthy room's existing binding should attach without any incoming event");
    assert!(
        owner.try_join_next().is_none(),
        "the other room is still pending"
    );
    owner.shutdown().await;
    stop.send_replace(true);
    let bindings = attached.bindings.lock().await.take().unwrap();
    for binding in bindings.into_values() {
        binding.finish().await;
    }
}

pub(super) async fn mock_room() -> (MockServer, Room) {
    mock_room_with_state(Vec::new()).await
}

async fn mock_room_with_state(state: Vec<serde_json::Value>) -> (MockServer, Room) {
    let http = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex("/_matrix/client/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions": ["v1.11"]})))
        .mount(&http)
        .await;
    Mock::given(method("POST"))
        .and(path_regex("/_matrix/client/v3/keys/.*"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "one_time_key_counts": {}, "device_keys": {}, "failures": {}
        })))
        .mount(&http)
        .await;
    let mut sync = json!({
        "next_batch": "s1", "rooms": {"join": {ROOM: {
            "state": {"events": [
                {"type":"m.room.create", "state_key":"", "sender":LOGIN, "event_id":"$create", "origin_server_ts":1,
                 "content":{"creator":LOGIN,"room_version":"10"}},
                {"type":"m.room.member", "state_key":LOGIN, "sender":LOGIN, "event_id":"$join", "origin_server_ts":2,
                 "content":{"membership":"join"}}
            ]},
            "timeline": {"events":[], "limited":false, "prev_batch":"s0"}
        }}}
    });
    sync["rooms"]["join"][OTHER_ROOM] = sync["rooms"]["join"][ROOM].clone();
    sync["rooms"]["join"][ROOM]["state"]["events"]
        .as_array_mut()
        .unwrap()
        .extend(state);
    Mock::given(method("GET"))
        .and(path_regex("/_matrix/client/v3/sync"))
        .respond_with(ResponseTemplate::new(200).set_body_json(sync))
        .mount(&http)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(
            "/_matrix/client/v3/rooms/.*/state/m.room.encryption/",
        ))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"errcode":"M_NOT_FOUND", "error":"unencrypted fixture"})),
        )
        .mount(&http)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex(
            "/_matrix/client/v3/rooms/.*/send/m.room.message/.*",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"event_id":"$sent"})))
        .mount(&http)
        .await;
    let client = matrix_sdk::Client::builder()
        .homeserver_url(http.uri())
        .build()
        .await
        .unwrap();
    client
        .restore_session(
            serde_json::from_value::<matrix_sdk::authentication::matrix::MatrixSession>(json!({
                "user_id":LOGIN, "device_id":"DEVICE", "access_token":"disposable"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    client
        .sync_once(matrix_sdk::config::SyncSettings::default())
        .await
        .unwrap();
    let room = client
        .get_room(&matrix_sdk::ruma::RoomId::parse(ROOM).unwrap())
        .unwrap();
    (http, room)
}

#[tokio::test]
async fn room_info_observes_explicit_cached_state_without_fetching() {
    let events = [
        ("name", json!({"name":"Bike repair"})),
        ("join_rules", json!({"join_rule":"invite"})),
        ("history_visibility", json!({"history_visibility":"joined"})),
        ("encryption", json!({"algorithm":"m.megolm.v1.aes-sha2"})),
    ]
    .into_iter()
    .map(|(kind, content)| {
        json!({
            "type": format!("m.room.{kind}"), "state_key": "", "sender": LOGIN,
            "event_id": format!("${kind}"), "origin_server_ts": 3, "content": content,
        })
    })
    .collect();
    let (http, room) = mock_room_with_state(events).await;
    let facts = room_info::observe(&room, true).await.unwrap();
    assert_eq!(facts.name.as_deref(), Some("Bike repair"));
    assert!(facts.workspace_chat);
    assert_eq!(facts.join_rule.as_deref(), Some("invite"));
    assert_eq!(facts.history_visibility.as_deref(), Some("joined"));
    assert_eq!(facts.encrypted, Some(true));

    let other = room
        .client()
        .get_room(&matrix_sdk::ruma::RoomId::parse(OTHER_ROOM).unwrap())
        .unwrap();
    let facts = room_info::observe(&other, false).await.unwrap();
    assert_eq!(facts.name, None);
    assert!(!facts.workspace_chat);
    assert_eq!(facts.join_rule, None);
    assert_eq!(facts.history_visibility, None);
    assert_eq!(facts.encrypted, None);
    assert!(
        http.received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| !request.url.path().contains("/state"))
    );
}

fn approval_request() -> chaz_core::session::SessionEntry {
    chaz_core::bridge::approval_request_entry(
        "default",
        &chaz_core::tool::ToolApprovalInfo {
            name: "shell".into(),
            arguments_display: "test".into(),
            risk_level: chaz_core::tool::RiskLevel::High,
        },
        std::time::Duration::from_secs(120),
    )
    .1
}

async fn outbound(db: &Database, room: &str, id: &str) {
    let mut session = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
    session
        .add_entry(chaz_core::session::SessionEntry::new_bridge_event(
            "default",
            BridgeEventRole::Outbound,
            id,
            Some(EntryRouting {
                destinations: vec![TransportRef {
                    transport: "matrix".into(),
                    login_id: LOGIN.into(),
                    channel: room.into(),
                    sender: None,
                    sender_display: None,
                    message_id: Some(id.into()),
                }],
                ..Default::default()
            }),
        ))
        .await
        .unwrap();
}

async fn sent(http: &MockServer) -> Vec<serde_json::Value> {
    http.received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method == "PUT" && r.url.path().contains("/send/m.room.message/"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[tokio::test]
async fn outbound_route_refuses_both_ambiguities_and_explicit_detach_restores_original() {
    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let route = fx.route(&db);
    drop(route.guard().await.unwrap());
    let (http, room) = mock_room().await;
    let store = DeliveryStore::new(fx.registry.chaz_peer().clone());
    let reconciler = DeliveryReconciler::attach(
        db.clone(),
        store,
        DeliveryBinding::new("matrix", LOGIN, ROOM, db.root_id().to_string()),
        fx.registry.agents.clone(),
        "default".into(),
        |body| vec![body.to_owned()],
        {
            let route = route.clone();
            let room = room.clone();
            move |chunk| {
                Box::pin(send_response_chunk(
                    RoomTarget::timeline(room.clone()),
                    route.clone(),
                    chunk,
                    OutboundScope::new(route.stop.subscribe()),
                ))
            }
        },
    )
    .await
    .unwrap();
    // Positive control: the exact production send closure really reaches HTTP.
    outbound(&db, ROOM, "before-conflict").await;
    reconciler.run_pass().await;
    assert_eq!(
        sent(&http).await.len(),
        1,
        "{:?}",
        http.received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path())
            .collect::<Vec<_>>()
    );

    fx.legacy_bind(&db, "!two:example.com").await;
    outbound(&db, ROOM, "held-multi-room").await;
    reconciler.run_pass().await;
    assert_eq!(sent(&http).await.len(), 1);
    fx.registry
        .detach_channel_session(&fx.agent, LOGIN, "matrix", LOGIN, "!two:example.com", None)
        .await
        .unwrap();
    reconciler.run_pass().await;
    assert_eq!(sent(&http).await.len(), 2);
    assert_eq!(fx.bound().await.root_id(), db.root_id());

    let (_, duplicate) = fx
        .registry
        .create_session(Some("legacy-duplicate"))
        .await
        .unwrap();
    fx.legacy_bind(&duplicate, ROOM).await;
    fx.registry
        .ensure_session_host(&duplicate.root_id().to_string(), &fx.agent)
        .await
        .unwrap();
    let agent_db = fx
        .registry
        .open_agent_db(&fx.agent.db_id, None)
        .await
        .unwrap()
        .unwrap();
    agent_db
        .expose_session_on(&duplicate.root_id().to_string(), LOGIN)
        .await
        .unwrap();
    outbound(&db, ROOM, "held-multi-session").await;
    reconciler.run_pass().await;
    assert_eq!(sent(&http).await.len(), 2);
    fx.registry
        .detach_channel_session(
            &fx.agent,
            LOGIN,
            "matrix",
            LOGIN,
            ROOM,
            Some(&duplicate.root_id().to_string()),
        )
        .await
        .unwrap();
    reconciler.run_pass().await;
    assert_eq!(sent(&http).await.len(), 3);
    assert_eq!(fx.bound().await.root_id(), db.root_id());
    reconciler.stop();
}

#[tokio::test]
async fn approval_observation_never_blocks_the_committing_writer_on_its_route_gate() {
    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let route = fx.route(&db);
    let (_http, room) = mock_room().await;
    let pending = Arc::new(ApprovalRelay {
        slots: Mutex::new(HashMap::new()),
    });
    let watcher = attach_approval_watcher(&db, RoomTarget::timeline(room), pending, route.clone())
        .await
        .unwrap();
    let gate = route.guard().await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        outbound(&db, ROOM, "writer-holds-route"),
    )
    .await
    .expect("a callback must only invalidate, not wait on a gate held by the committing writer");
    drop(gate);
    route.stop.send_replace(true);
    drop(watcher);
}

#[tokio::test]
async fn feedback_removal_freezes_at_acceptance_and_reset_rejects_late_acknowledgements() {
    use chaz_core::{
        bridge::delivery::MatrixReplyChunk,
        session::{MatrixEmoji, SessionEntry, TurnRequestId},
    };
    use matrix_sdk::ruma::{event_id, room_id, user_id};

    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let route = fx.route(&db);
    let room = room_id!("!one:example.com");
    let mut session = Session::new(ConversationId(db.root_id().to_string()), db).await;
    let mut cache = feedback::Feedback::default();
    let mut chunk = MatrixReplyChunk {
        request_id: TurnRequestId::parse("request"),
        final_id: TurnRequestId::parse("final"),
        outbound_id: "outbound".into(),
        index: 0,
        total: 2,
    };
    cache.accept_input(chunk.request_id.clone(), room, &route);
    assert!(cache.reserve(&chunk, &route));
    let first = event_id!("$first");
    let second = event_id!("$second");
    cache.acknowledge(&chunk, &route, first.to_owned());
    chunk.index = 1;
    assert!(cache.reserve(&chunk, &route));
    cache.acknowledge(&chunk, &route, second.to_owned());

    let react = |cache: &mut feedback::Feedback,
                 target: &matrix_sdk::ruma::EventId,
                 id: &matrix_sdk::ruma::EventId| {
        cache.react(
            room,
            &route,
            target,
            id.to_owned(),
            user_id!("@reactor:example.com").to_owned(),
            MatrixEmoji::ThumbsUp,
        );
    };
    let deleted = event_id!("$deleted-before-add");
    cache.invalidate_event(room, deleted);
    react(&mut cache, first, deleted);
    assert!(cache.sample(&route, &session, "default").is_empty());
    session
        .add_entry(SessionEntry::new_bridge_event(
            "default",
            BridgeEventRole::Receipt,
            "",
            Some(EntryRouting {
                reply_to: Some(chunk.outbound_id.clone()),
                ..Default::default()
            }),
        ))
        .await
        .unwrap();
    assert!(
        cache.sample(&route, &session, "default").is_empty(),
        "replay added a removed event"
    );

    let a = event_id!("$reaction-on-first-chunk");
    let b = event_id!("$reaction-on-second-chunk");
    react(&mut cache, first, a);
    react(&mut cache, first, a);
    react(&mut cache, second, b);
    cache.invalidate_event(room, a);
    let sample = cache.sample(&route, &session, "default");
    let frozen = serde_json::to_value(feedback::Feedback::snapshot(&sample).unwrap()).unwrap();
    cache.consume(&route, sample);
    cache.invalidate_event(room, b);
    react(&mut cache, first, a);
    assert_eq!(frozen, json!([{"final_id":"final", "counts":{"👍":1}}]));
    let removed = cache.sample(&route, &session, "default");
    assert_eq!(
        removed.len(),
        1,
        "zero is a change against the accepted one"
    );
    assert!(feedback::Feedback::snapshot(&removed).is_none());

    cache.reset_channel(&route.channel);
    chunk.index = 0;
    assert!(
        !cache.reserve(&chunk, &route),
        "a retry after clear needs a new input reservation"
    );
    cache.acknowledge(&chunk, &route, first.to_owned());
    assert!(cache.route_for(room, first).is_none());
}

#[tokio::test]
async fn detach_stops_delivery_and_approval_observers_without_history_replay() {
    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let route = fx.route(&db);
    let (http, room) = mock_room().await;
    // Ordinary local history and a previously addressed different room stay local.
    let mut session = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
    session
        .add_entry(chaz_core::session::SessionEntry {
            sender: "default".into(),
            content: "old local final".into(),
            timestamp: chrono::Utc::now(),
            entry_type: chaz_core::session::EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    outbound(&db, "!old:example.com", "old output").await;
    let pending = Arc::new(ApprovalRelay {
        slots: Mutex::new(HashMap::new()),
    });
    let approval = attach_approval_watcher(
        &db,
        RoomTarget::timeline(room.clone()),
        pending.clone(),
        route.clone(),
    )
    .await
    .unwrap();
    let reconciler = DeliveryReconciler::attach(
        db.clone(),
        DeliveryStore::new(fx.registry.chaz_peer().clone()),
        DeliveryBinding::new("matrix", LOGIN, ROOM, db.root_id().to_string()),
        fx.registry.agents.clone(),
        "default".into(),
        |body| vec![body.to_owned()],
        {
            let route = route.clone();
            let room = room.clone();
            move |chunk| {
                Box::pin(send_response_chunk(
                    RoomTarget::timeline(room.clone()),
                    route.clone(),
                    chunk,
                    OutboundScope::new(route.stop.subscribe()),
                ))
            }
        },
    )
    .await
    .unwrap();
    assert!(
        sent(&http).await.is_empty(),
        "attach must not replay old local/other-room output"
    );
    session.add_entry(approval_request()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while pending.slots.lock().await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        sent(&http).await.len(),
        1,
        "positive approval delivery control"
    );
    assert_eq!(pending.slots.lock().await.len(), 1);
    // A decision holds the route gate while committing to this same session.
    // The deferred watcher must not deadlock that commit.
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        resolve_pending_approval(
            &pending,
            &RoomTarget::timeline(room.clone()),
            "@human:example.com",
            false,
        ),
    )
    .await
    .unwrap();
    assert!(pending.slots.lock().await.is_empty());
    assert_eq!(sent(&http).await.len(), 2);
    let channel = AttachedChannel {
        _target: Arc::new(RoomTarget::timeline(room.clone())),
        delivery: reconciler.clone(),
        approval,
        route: route.clone(),
        typing: typing::attach(&db, room, route.stop.subscribe())
            .await
            .unwrap(),
    };
    fx.registry
        .detach_channel_session(&fx.agent, LOGIN, "matrix", LOGIN, ROOM, None)
        .await
        .unwrap();
    channel.finish().await;
    session.add_entry(approval_request()).await.unwrap();
    outbound(&db, ROOM, "after-detach").await;
    // Even reattaching the same persisted binding cannot revive old observers.
    fx.registry
        .attach_conversational_channel_session(&fx.agent, LOGIN, "matrix", LOGIN, ROOM, &db)
        .await
        .unwrap();
    session.add_entry(approval_request()).await.unwrap();
    reconciler.run_pass().await;
    assert_eq!(sent(&http).await.len(), 2);
    assert!(route.guard().await.is_err());
    let history = Session::new(ConversationId(db.root_id().to_string()), db).await;
    assert!(
        history
            .entries()
            .iter()
            .any(|entry| entry.content == "old local final")
    );
}

#[tokio::test]
async fn incomplete_clear_recovers_one_replacement_and_keeps_the_old_transcript() {
    let fx = Fixture::new().await;
    let old = fx.bound().await;
    let mut old_session =
        Session::new(ConversationId(old.root_id().to_string()), old.clone()).await;
    old_session
        .add_entry(chaz_core::bridge::inbound_user_entry(
            "matrix",
            LOGIN,
            ROOM,
            "@manager:example.com",
            None,
            "old sentinel",
            Some("$old".into()),
        ))
        .await
        .unwrap();
    let server = fx.server().await;
    let (http, room) = mock_room().await;
    let target = RoomTarget::timeline(room.clone());
    let clear_event = matrix_sdk::ruma::EventId::parse("$clear").unwrap();
    Mock::given(method("GET"))
        .and(path_regex("/_matrix/client/v3/rooms/.*/context/.*clear$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "end":"after-clear", "event":{"event_id":"$clear"}
        })))
        .expect(1)
        .mount(&http)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("/_matrix/client/v3/rooms/.*/messages"))
        .and(query_param("dir", "f"))
        .and(query_param("from", "after-clear"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "start":"after-clear", "chunk":[{"event_id":"$fresh"}]
        })))
        .mount(&http)
        .await;
    // A malformed checkpoint quarantines this binding, not the whole login.
    let tx = old.new_transaction().await.unwrap();
    tx.get_store::<DocStore>("meta")
        .await
        .unwrap()
        .set_string(
            format!("matrix_join_window:{ROOM}"),
            r#"{"current":"$join"}"#,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    mock_join_window(&http).await;
    let history = Arc::new(JoinHistory::new(
        server.clone(),
        BridgeDb::from_database(fx.registry.chaz_peer().clone()),
        Arc::new(Config::default()),
        LOGIN.into(),
        "default".into(),
        workspace::RoomIndex::default(),
    ));
    let gate = Arc::new(bootstrap::StartupRoom::default());
    let mut jobs = tokio::task::JoinSet::new();
    assert!(!gate.can_repair(Some("clear")));
    gate.start(&mut jobs, history.clone(), room.clone());
    jobs.join_next().await.unwrap().unwrap();
    assert!(!gate.ready());
    for verb in [None, Some("attach"), Some("detach"), Some("info")] {
        assert!(!gate.can_repair(verb));
    }
    assert!(gate.can_repair(Some("clear")));
    let agent = fx
        .registry
        .open_agent_db(&fx.agent.db_id, None)
        .await
        .unwrap()
        .unwrap();
    let before = agent.database().snapshot().await.unwrap();
    for _ in 0..2 {
        let err = history.bootstrap(&room).await.unwrap_err();
        assert_eq!(err.to_string(), "could not record Matrix join checkpoint");
        assert_eq!(agent.database().snapshot().await.unwrap(), before);
    }
    let slot = history.room(ROOM);
    let mut window = slot.lock().await;
    history
        .bootstrap_locked(&room, false, &mut window)
        .await
        .unwrap();
    assert!(window.is_prejoin("$prejoin-0"));
    assert!(!window.is_prejoin(clear_event.as_str()));
    drop(window);
    let store = clear::Store::new(&server, LOGIN.into());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let attached = Arc::new(Channels {
        bindings: Arc::new(Mutex::new(None)), // fail at install, after the durable replacement
        ..channels(stopped)
    });
    let approvals = Arc::new(ApprovalRelay {
        slots: Mutex::default(),
    });
    let clear = clear::Clear {
        store: &store,
        server: &server,
        owning_agent: "default",
        attached: &attached,
        approvals: &approvals,
    };
    let error = clear
        .run(&target, None, "@manager:example.com", &clear_event, None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Matrix generation stopped");
    assert!(fx.route(&old).guard().await.is_err());
    let (_, first) = fx
        .registry
        .find_channel_session(&fx.agent, LOGIN, "matrix", LOGIN, ROOM)
        .await
        .unwrap()
        .expect("replacement was already bound when observer installation failed");
    assert_ne!(first.root_id(), old.root_id());

    // Reopen the journal as a fresh bridge generation would. A retry uses
    // the first clear event/marker, not the new command to create another DB.
    let store = clear::Store::new(&server, LOGIN.into());
    let pending = store.read(ROOM).await.unwrap().unwrap();
    assert!(pending.is_pending());
    *attached.bindings.lock().await = Some(HashMap::new());
    let clear = clear::Clear {
        store: &store,
        ..clear
    };
    let retry = matrix_sdk::ruma::EventId::parse("$retry").unwrap();
    let id = clear
        .run(&target, None, "@manager:example.com", &retry, Some(pending))
        .await
        .unwrap();
    assert_eq!(id, first.root_id().to_string());
    let complete = store.read(ROOM).await.unwrap().unwrap();
    assert!(!complete.is_pending());
    assert_eq!(complete.event_id, clear_event);

    // A cold event cache can't infer the cutoff from the empty DB. Positively
    // prove a fresh event, and reject replay of both the command and old turn.
    let mut cutoff = clear::Cutoff::default();
    assert!(cutoff.allows(&room, &complete, "$fresh").await.unwrap());
    assert!(!cutoff.allows(&room, &complete, "$old").await.unwrap());
    assert!(!cutoff.allows(&room, &complete, "$clear").await.unwrap());
    assert!(store.read(OTHER_ROOM).await.unwrap().is_none());

    gate.after_clear(&mut jobs, history.clone(), room.clone());
    jobs.join_next().await.unwrap().unwrap();
    assert!(gate.ready());
    history.bootstrap(&room).await.unwrap();
    let window = slot.lock().await;
    assert!(window.is_prejoin("$prejoin-0"));
    assert!(window.is_prejoin("$prejoin-99"));
    assert!(!window.is_prejoin("$prejoin-100"));
    assert!(!window.is_prejoin("$live"));
    assert!(!window.is_prejoin("$join"));
    drop(window);
    http.verify().await;
    assert!(
        Session::try_new(ConversationId(id), first)
            .await
            .unwrap()
            .entries()
            .is_empty()
    );
    assert!(
        Session::try_new(ConversationId(old.root_id().to_string()), old)
            .await
            .unwrap()
            .entries()
            .iter()
            .any(|entry| entry.content == "old sentinel")
    );
    stop.send_replace(true);
    for channel in attached.bindings.lock().await.take().unwrap().into_values() {
        channel.finish().await;
    }
}

async fn mock_join_window(http: &MockServer) {
    // Cold bootstrap retains at most one bounded page of IDs ordered by the
    // server, including pre-clear IDs, but doesn't copy any message bodies.
    Mock::given(method("GET"))
        .and(path_regex("/_matrix/client/v3/rooms/.*/state$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "event_id":"$join", "type":"m.room.member", "state_key": LOGIN,
            "content":{"membership":"join"}
        }])))
        .mount(http)
        .await;
    let before: Vec<_> = (0..101).map(|i| json!({
        "event_id": format!("$prejoin-{i}"), "type": "m.room.message",
        "sender": "@manager:example.com", "content": {"msgtype":"m.text", "body":"pre-join sentinel"},
        "origin_server_ts": 999999
    })).collect();
    Mock::given(method("GET"))
        .and(path_regex(r"/_matrix/client/v3/rooms/.*/context/.*join$"))
        .and(query_param("limit", "200"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "start":"older", "event":{"event_id":"$join", "origin_server_ts":20},
            "events_before":before, "events_after":[{"event_id":"$live", "origin_server_ts":1}]
        })))
        .expect(1)
        .mount(http)
        .await;
}

#[tokio::test]
async fn detach_recovers_delivery_after_startup_refused_legacy_ambiguity() {
    for duplicate_room in [false, true] {
        let fx = Fixture::new().await;
        let original = fx.bound().await;
        let (http, room) = mock_room().await;
        let (detach_room, detach_id) = if duplicate_room {
            let (_, duplicate) = fx.registry.create_session(Some("duplicate")).await.unwrap();
            fx.legacy_bind(&duplicate, ROOM).await;
            let sid = duplicate.root_id().to_string();
            fx.registry
                .ensure_session_host(&sid, &fx.agent)
                .await
                .unwrap();
            fx.registry
                .open_agent_db(&fx.agent.db_id, None)
                .await
                .unwrap()
                .unwrap()
                .expose_session_on(&sid, LOGIN)
                .await
                .unwrap();
            (room.clone(), sid)
        } else {
            fx.legacy_bind(&original, OTHER_ROOM).await;
            (
                room.client()
                    .get_room(&matrix_sdk::ruma::RoomId::parse(OTHER_ROOM).unwrap())
                    .unwrap(),
                String::new(),
            )
        };
        let server = fx.server().await;
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let attached = Arc::new(channels(stopped));
        let pending = Arc::new(ApprovalRelay {
            slots: Mutex::new(HashMap::new()),
        });
        attach_registered_channels(
            &server,
            &room.client(),
            &attached,
            LOGIN,
            "default",
            pending.clone(),
            &workspace::RoomIndex::default(),
            &StartupRooms::default(),
            false,
        )
        .await;
        outbound(&original, ROOM, "pending-before-recovery").await;
        assert!(
            sent(&http).await.is_empty(),
            "legacy shape duplicate_room={duplicate_room}"
        );
        handle_detach(
            &detach_id,
            detach_room,
            server.clone(),
            LOGIN,
            "default",
            attached.clone(),
            pending,
            workspace::RoomIndex::default(),
            StartupRooms::default(),
        )
        .await;
        let recovered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if sent(&http)
                    .await
                    .iter()
                    .any(|body| body["body"] == "pending-before-recovery")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        for channel in attached.bindings.lock().await.take().unwrap().into_values() {
            channel.finish().await;
        }
        server.shutdown().await;
        recovered
            .expect("explicit detach must resume surviving delivery without new input or restart");
        assert_eq!(fx.bound().await.root_id(), original.root_id());
    }
}

#[tokio::test]
async fn detach_cancels_an_inflight_approval_post_before_draining_its_route() {
    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let route = fx.route(&db);
    let (http, room) = mock_room().await;
    Mock::given(method("PUT"))
        .and(path_regex(
            "/_matrix/client/v3/rooms/.*/send/m.room.message/.*",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"event_id":"$delayed"}))
                .set_delay(std::time::Duration::from_secs(60)),
        )
        .with_priority(1)
        .mount(&http)
        .await;
    let pending = Arc::new(ApprovalRelay {
        slots: Mutex::new(HashMap::new()),
    });
    let approval = attach_approval_watcher(
        &db,
        RoomTarget::timeline(room.clone()),
        pending,
        route.clone(),
    )
    .await
    .unwrap();
    let delivery = DeliveryReconciler::attach(
        db.clone(),
        DeliveryStore::new(fx.registry.chaz_peer().clone()),
        DeliveryBinding::new("matrix", LOGIN, ROOM, db.root_id().to_string()),
        fx.registry.agents.clone(),
        "default".into(),
        |body| vec![body.to_owned()],
        |_| Box::pin(async { anyhow::bail!("no outbound rows in this fixture") }),
    )
    .await
    .unwrap();
    let channel = AttachedChannel {
        _target: Arc::new(RoomTarget::timeline(room.clone())),
        delivery,
        approval,
        typing: typing::attach(&db, room, route.stop.subscribe())
            .await
            .unwrap(),
        route,
    };
    let mut session = Session::new(ConversationId(db.root_id().to_string()), db).await;
    session.add_entry(approval_request()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while sent(&http).await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("approval must reach the blocked HTTP send");
    tokio::time::timeout(std::time::Duration::from_secs(2), channel.finish())
        .await
        .expect("detach must cancel the approval post before waiting for its route gate");
}

#[tokio::test]
async fn reattach_waits_for_the_old_observers_to_finish() {
    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let server = fx.server().await;
    let (http, room) = mock_room().await;
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let attached = Arc::new(channels(stopped));
    let pending = Arc::new(ApprovalRelay {
        slots: Mutex::new(HashMap::new()),
    });
    attach_once(
        &attached,
        &db,
        RoomTarget::timeline(room.clone()),
        &server,
        LOGIN,
        "default",
        pending.clone(),
    )
    .await
    .unwrap();
    let sid = db.root_id().to_string();
    let old_route = attached
        .bindings
        .lock()
        .await
        .as_ref()
        .unwrap()
        .get(&(ROOM.into(), sid.clone()))
        .unwrap()
        .route
        .clone();
    let inflight = old_route.guard().await.unwrap();
    let detaching = tokio::spawn(handle_detach(
        "",
        room.clone(),
        server.clone(),
        LOGIN,
        "default",
        attached.clone(),
        pending.clone(),
        workspace::RoomIndex::default(),
        StartupRooms::default(),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while chaz_core::session::is_bound(&db, "matrix", LOGIN, ROOM)
            .await
            .unwrap()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("detach must reach observer draining");
    let mut attaching = tokio::spawn({
        let room = room.clone();
        let server = server.clone();
        let attached = attached.clone();
        async move {
            handle_attach(
                &sid,
                &RoomTarget::timeline(room),
                server,
                LOGIN,
                "default",
                attached,
                pending,
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !chaz_core::session::is_bound(&db, "matrix", LOGIN, ROOM)
            .await
            .unwrap()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reattach must record its binding");
    // Its binding is recorded, but installation must wait for the old route's
    // final release rather than report success against a dying observer.
    let early = tokio::time::timeout(std::time::Duration::from_millis(100), &mut attaching).await;
    drop(inflight);
    tokio::time::timeout(std::time::Duration::from_secs(5), detaching)
        .await
        .unwrap()
        .unwrap();
    if early.is_err() {
        tokio::time::timeout(std::time::Duration::from_secs(5), attaching)
            .await
            .unwrap()
            .unwrap();
    }
    outbound(&db, ROOM, "after-concurrent-reattach").await;
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if sent(&http)
                .await
                .iter()
                .any(|body| body["body"] == "after-concurrent-reattach")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    for channel in attached.bindings.lock().await.take().unwrap().into_values() {
        channel.finish().await;
    }
    server.shutdown().await;
    assert!(
        early.is_err(),
        "reattach acknowledged before the old observers finished"
    );
    delivered.expect("the replacement route must deliver new addressed output");
    assert!(old_route.guard().await.is_err());
}

#[tokio::test]
async fn approval_reaction_cannot_resolve_another_rooms_request() {
    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let prompt = OwnedEventId::try_from("$prompt").unwrap();
    let pending = Arc::new(ApprovalRelay {
        slots: Mutex::new(HashMap::from([(
            prompt.clone(),
            PendingApproval {
                session_db: db.clone(),
                request_id: "request".into(),
                room_id: ROOM.into(),
                route: fx.route(&db),
                seq: 0,
            },
        )])),
    });
    let reaction = || {
        serde_json::from_value::<OriginalSyncReactionEvent>(serde_json::json!({
            "type": "m.reaction", "event_id": "$reaction", "sender": "@human:example.org",
            "origin_server_ts": 1, "content": {"m.relates_to": {
                "rel_type": "m.annotation", "event_id": "$prompt", "key": "✅",
            }},
        }))
        .unwrap()
    };
    handle_approval_reaction(reaction(), pending.clone(), "!sibling:example.org").await;
    let session = Session::new(
        chaz_core::types::ConversationId(db.root_id().to_string()),
        db.clone(),
    )
    .await;
    assert!(
        chaz_core::bridge::existing_decision(session.entries(), "request").is_none(),
        "a sibling reaction must not authorize this request"
    );
    assert!(
        pending.slots.lock().await.contains_key(&prompt),
        "wrong-room reaction must not consume the prompt"
    );
    handle_approval_reaction(reaction(), pending.clone(), ROOM).await;
    let session = Session::new(
        chaz_core::types::ConversationId(db.root_id().to_string()),
        db,
    )
    .await;
    assert_eq!(
        chaz_core::bridge::existing_decision(session.entries(), "request"),
        Some(ApprovalDecision::Approve)
    );
    assert!(pending.slots.lock().await.is_empty());
}

#[tokio::test]
async fn matrix_response_stop_drains_only_acknowledged_chunks() {
    use std::time::Duration;

    for acknowledged in [false, true] {
        let fx = Fixture::new().await;
        let db = fx.bound().await;
        let server = fx.server().await;
        let (http, room) = mock_room().await;
        if !acknowledged {
            Mock::given(method("PUT"))
                .and(path_regex("/send/m.room.message/.*"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"event_id":"$late"}))
                        .set_delay(Duration::from_secs(60)),
                )
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&http)
                .await;
        }
        let attach = async || {
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let attached = Arc::new(channels(stopped));
            attach_once(
                &attached,
                &db,
                RoomTarget::timeline(room.clone()),
                &server,
                LOGIN,
                "default",
                Arc::new(ApprovalRelay {
                    slots: Mutex::default(),
                }),
            )
            .await
            .unwrap();
            let channel = attached
                .bindings
                .lock()
                .await
                .take()
                .unwrap()
                .into_values()
                .next()
                .unwrap();
            (stop, channel)
        };
        let receipts = async || {
            Session::new(ConversationId(db.root_id().to_string()), db.clone())
                .await
                .entries()
                .iter()
                .filter(|entry| entry.bridge_role() == Some(BridgeEventRole::Receipt))
                .count()
        };
        let (stop, channel) = attach().await;
        let route = channel.route.clone();
        let gate = route.ack_gate.1.lock().await;
        let write = tokio::spawn({
            let db = db.clone();
            async move { outbound(&db, ROOM, "response").await }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            if acknowledged {
                route.ack_gate.0.notified().await;
            } else {
                while sent(&http).await.is_empty() {
                    tokio::task::yield_now().await;
                }
            }
        })
        .await
        .expect("response must reach the intended SDK boundary");
        stop.send_replace(true);
        let mut finish = Box::pin(channel.finish());
        if acknowledged {
            assert!(futures::poll!(&mut finish).is_pending());
        }
        drop(gate);
        tokio::time::timeout(Duration::from_secs(5), finish)
            .await
            .unwrap();
        write.await.unwrap();
        assert_eq!(receipts().await, usize::from(acknowledged));
        let (_stop, next) = tokio::time::timeout(Duration::from_secs(5), attach())
            .await
            .unwrap();
        let paths: Vec<_> = http
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.url.path().to_owned())
            .filter(|p| p.contains("/send/m.room.message/"))
            .collect();
        assert_eq!(paths.len(), if acknowledged { 1 } else { 2 });
        assert_eq!(
            paths.first(),
            paths.last(),
            "retry must reuse the transaction"
        );
        assert_eq!(receipts().await, 1);
        next.finish().await;
        server.shutdown().await;
    }
}

#[tokio::test]
async fn cancelled_matrix_attachment_is_reused_by_same_generation_retry() {
    use tokio::time::{Duration, timeout};
    const LIMIT: Duration = Duration::from_secs(5);
    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let server = fx.server().await;
    let (http, room) = mock_room().await;
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let attached = Arc::new(channels(stopped));
    let pending = Arc::new(ApprovalRelay {
        slots: Mutex::default(),
    });
    outbound(&db, ROOM, "response").await;

    let install = || {
        attach_once(
            &attached,
            &db,
            RoomTarget::timeline(room.clone()),
            &server,
            LOGIN,
            "default",
            pending.clone(),
        )
    };
    let ack = attached.ack_gate.1.lock().await;
    let mut first = Box::pin(install());
    tokio::select! {
        result = &mut first => panic!("attachment finished before acknowledgement was released: {result:?}"),
        result = timeout(LIMIT, attached.ack_gate.0.notified()) => {
            result.expect("initial pass must reach SDK acknowledgement");
        }
    }
    // A workspace timeout drops this future, not the generation or the
    // admitted initial pass. Hold that pass at acknowledgement across retry.
    drop(first);
    assert!(
        attached.bindings.try_lock().is_err(),
        "registration must still own publication after caller cancellation"
    );
    let mut retry = Box::pin(install());
    assert!(futures::poll!(&mut retry).is_pending());
    drop(ack);
    timeout(LIMIT, retry).await.unwrap().unwrap();

    assert_eq!(attached.observer_tasks.lock().unwrap().len(), 2);
    assert_eq!(sent(&http).await.len(), 1);
    let channels = attached.bindings.lock().await.take().unwrap();
    assert_eq!(channels.len(), 1);
    channels.into_values().next().unwrap().finish().await;
    let session = Session::new(ConversationId(db.root_id().to_string()), db).await;
    assert_eq!(
        session
            .entries()
            .iter()
            .filter(|entry| entry.bridge_role() == Some(BridgeEventRole::Receipt))
            .count(),
        1
    );
    server.shutdown().await;
}

#[tokio::test]
async fn forced_matrix_stop_drains_startup_ack() {
    force_stop_after_ack(true).await;
}

#[tokio::test]
async fn forced_matrix_stop_drains_subscription_ack() {
    force_stop_after_ack(false).await;
}

async fn force_stop_after_ack(startup_send: bool) {
    use tokio::time::{Duration, timeout};
    const LIMIT: Duration = Duration::from_secs(5);
    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let server = fx.server().await;
    let (http, room) = mock_room().await;
    let (fence, receiver) = tokio::sync::watch::channel(false);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let attached = Arc::new(Channels {
        outbound: OutboundScope::new(receiver),
        ..channels(stopped)
    });
    let generation = attached.outbound.clone();
    let ack = attached.ack_gate.clone();
    let held = ack.1.lock().await;
    let lifetime = ChannelLifetime {
        stop,
        tasks: attached.observer_tasks.clone(),
    };
    let install = {
        let server = server.clone();
        let client = room.client();
        move |attached: AttachedChannels| async move {
            attach_registered_channels(
                &server,
                &client,
                &attached,
                LOGIN,
                "default",
                Arc::new(ApprovalRelay {
                    slots: Mutex::default(),
                }),
                &workspace::RoomIndex::default(),
                &StartupRooms::default(),
                true,
            )
            .await;
        }
    };
    if startup_send {
        outbound(&db, ROOM, "response").await;
    }
    let (retired, startup_stopped) = tokio::sync::oneshot::channel();
    let transport = tokio::spawn({
        let db = db.clone();
        async move {
            let mut startup = JoinSet::new();
            startup.spawn(install(attached.clone()));
            if startup_send {
                attached.outbound.stopped().await;
                lifetime.stop.send_replace(true);
                startup.shutdown().await;
                retired.send(()).unwrap();
            } else {
                startup.join_next().await.unwrap().unwrap();
                outbound(&db, ROOM, "response").await;
            }
            // Forced teardown drops these without AttachedChannel::finish.
            std::future::pending::<()>().await;
            drop((lifetime, attached));
        }
    });
    timeout(LIMIT, ack.0.notified())
        .await
        .expect("SDK acknowledged the send");
    fence.send_replace(true);
    if startup_send {
        timeout(LIMIT, startup_stopped).await.unwrap().unwrap();
    }
    transport.abort();
    assert!(transport.await.unwrap_err().is_cancelled());
    let drain = generation.drain();
    tokio::pin!(drain);
    assert!(
        futures::poll!(drain.as_mut()).is_pending(),
        "replacement must wait for persistence"
    );
    drop(held);
    timeout(LIMIT, drain).await.unwrap();
    let session = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
    assert_eq!(
        session
            .entries()
            .iter()
            .filter(|entry| {
                entry.bridge_role() == Some(BridgeEventRole::Receipt)
                    && entry.routing.as_ref().and_then(|r| r.reply_to.as_deref())
                        == Some("response")
            })
            .count(),
        1
    );

    // Fresh attachment must find the progress, not just the shared receipt.
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let next = Arc::new(channels(stopped));
    attach_once(
        &next,
        &db,
        RoomTarget::timeline(room),
        &server,
        LOGIN,
        "default",
        Arc::new(ApprovalRelay {
            slots: Mutex::default(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(sent(&http).await.len(), 1);
    for binding in next.bindings.lock().await.take().unwrap().into_values() {
        binding.finish().await;
    }
    server.shutdown().await;
}

#[tokio::test]
async fn forced_matrix_abort_releases_pending_delivery_retry() {
    let fx = Fixture::new().await;
    let db = fx.bound().await;
    let server = fx.server().await;
    let (http, room) = mock_room().await;
    Mock::given(method("PUT"))
        .and(path_regex(
            "/_matrix/client/v3/rooms/.*/send/m.room.message/.*",
        ))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "errcode": "M_FORBIDDEN", "error": "offline"
        })))
        .with_priority(1)
        .mount(&http)
        .await;
    outbound(&db, ROOM, "pending").await;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let attached = Arc::new(channels(stopped));
    let lifetime = ChannelLifetime {
        stop,
        tasks: attached.observer_tasks.clone(),
    };
    attach_once(
        &attached,
        &db,
        RoomTarget::timeline(room),
        &server,
        LOGIN,
        "default",
        Arc::new(ApprovalRelay {
            slots: Mutex::new(HashMap::new()),
        }),
    )
    .await
    .unwrap();
    let channels = attached.bindings.lock().await.take().unwrap();
    let delivery = &channels.values().next().unwrap().delivery;
    assert_eq!(sent(&http).await.len(), 1);
    assert!(Arc::strong_count(delivery) > 1, "retry must own delivery");
    let weak = Arc::downgrade(delivery);

    // An aborted bridge drops its lifetime without running AttachedChannel::finish.
    // Keep the old Instance alive, as on a latched generation fault.
    let bridge = tokio::spawn(async move {
        let _lifetime = lifetime;
        std::future::pending::<()>().await;
    });
    bridge.abort();
    assert!(bridge.await.unwrap_err().is_cancelled());
    delivery.run_pass().await;
    drop(channels);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("retired retry must release delivery rather than reschedule");
    assert!(db.instance().is_ok());
    assert_eq!(sent(&http).await.len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn room_watcher_shutdown_drains_sends_and_releases_the_client_lease() {
    use std::time::Duration;

    for blocked_send in [false, true] {
        let fx = Fixture::new().await;
        let db = fx.bound().await;
        let server = fx.server().await;
        let (http, room) = mock_room().await;
        let dir = tempfile::tempdir().unwrap();
        let lease = crate::store_lock::StoreLock::acquire(dir.path()).unwrap();
        room.client().add_event_handler_context(Arc::new(lease));
        Mock::given(method("PUT"))
            .and(path_regex(
                "/_matrix/client/v3/rooms/.*/send/m.room.message/.*",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"event_id":"$delayed"}))
                    .set_delay(Duration::from_secs(60)),
            )
            .with_priority(1)
            .mount(&http)
            .await;
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let attached = Arc::new(channels(stopped));
        attach_once(
            &attached,
            &db,
            RoomTarget::timeline(room.clone()),
            &server,
            LOGIN,
            "default",
            Arc::new(ApprovalRelay {
                slots: Mutex::new(HashMap::new()),
            }),
        )
        .await
        .unwrap();
        if blocked_send {
            let mut session =
                Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
            session.add_entry(approval_request()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while sent(&http).await.is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("approval watcher must reach the held Matrix send");
        }
        drop(room);
        assert!(
            crate::store_lock::StoreLock::acquire(dir.path()).is_err(),
            "the channel-owned Room must retain the lease"
        );
        let channels = attached.bindings.lock().await.take().unwrap();
        // Keep an external reconciler clone alive, like a pending callback.
        let deliveries: Vec<_> = channels.values().map(|c| c.delivery.clone()).collect();
        tokio::time::timeout(Duration::from_secs(5), async {
            futures::future::join_all(channels.into_values().map(AttachedChannel::finish)).await;
        })
        .await
        .expect("shutdown must drain even a blocked send");
        assert!(
            crate::store_lock::StoreLock::acquire(dir.path()).is_ok(),
            "watchers and callbacks must release the client while the database and reconciler remain alive"
        );
        drop(deliveries);
        server.shutdown().await;
    }
}
