//! Shared recurring schedule fires against independent peer-local session runtimes.

use super::*;
use crate::agent_db::{AgentDb, ScheduleTarget};
use crate::routine::RoutineEngine;
use crate::session::{SessionRegistry, SessionStatus};
use crate::test_support::{MockBackend, MockHost};
use eidetica::auth::Permission;
use eidetica::auth::types::AuthKey;
use eidetica::sync::transports::http::HttpTransport;
use eidetica::sync::{Address, Sync};
use eidetica::{Database, entry::ID};
use std::cell::Cell;
use std::time::Duration;
use tokio::sync::oneshot;

type RetargetPause = (oneshot::Sender<()>, oneshot::Receiver<()>);

tokio::task_local! {
    static RETARGET_PAUSE: Cell<Option<RetargetPause>>;
}

// Pause after the old fire has validated its payload and observed the missing
// local runtime, so the race test doesn't just exercise the stale-entry guard.
pub(in crate::server) async fn pause_for_retarget() {
    if let Ok(Some((arrived, resume))) = RETARGET_PAUSE.try_with(Cell::take) {
        arrived.send(()).unwrap();
        resume.await.unwrap();
    }
}

#[test]
fn recurring_pinned_schedule_skips_missing_and_foreign_runtimes() {
    run(false, false);
}

#[test]
fn recurring_scoped_pinned_schedule_skips_missing_and_foreign_runtimes() {
    run(true, false);
}

#[test]
fn stale_recurring_pinned_schedule_does_not_disable_retarget() {
    run(false, true);
}

#[test]
fn stale_recurring_scoped_pinned_schedule_does_not_disable_retarget() {
    run(true, true);
}

fn run(scoped: bool, retarget: bool) {
    // The full scheduled turn needs more stack in the unoptimized profile.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    tokio::time::timeout(ASYNC_TEST_TIMEOUT, Box::pin(exercise(scoped, retarget)))
                        .await
                        .expect("schedule fixture stalled");
                });
        })
        .unwrap()
        .join()
        .unwrap();
}

struct Peer {
    server: Arc<Server>,
    registry: Arc<SessionRegistry>,
    mock: Arc<MockBackend>,
    sync: Arc<Sync>,
    backend: BackendManager,
}

impl Peer {
    async fn new() -> Self {
        let (_, secrets_registry) = crate::test_support::fresh_session_registry().await;
        let mock = Arc::new(MockBackend::new());
        let backend = BackendManager::with_mock(
            mock.clone(),
            crate::security::SecretStore::new(secrets_registry.chaz_peer().clone()).await,
        );
        let (instance, server, registry) = server_fixture_backend(
            Arc::new(MockHost::new()),
            Arc::new(crate::test_support::context_hub().await),
            Some(backend.clone()),
        )
        .await;
        instance.enable_sync().await.unwrap();
        Self {
            server,
            registry,
            mock,
            sync: instance.sync().unwrap(),
            backend,
        }
    }

    async fn register(&self, db: &Database) {
        self.server
            .register_session(db, self.backend.clone(), Some("alpha".into()), None)
            .await
            .unwrap();
    }

    async fn session_status(&self, sid: &str) -> SessionStatus {
        self.registry
            .list_sessions()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.session_db_id == sid)
            .unwrap()
            .status
    }

    // Grant this peer write access and actually bootstrap the tree, rather
    // than sharing a local database handle with the home server.
    async fn adopt(&self, db: &Database, address: &Address) -> Database {
        let mut user = self.registry.user_for_tests().await;
        let key = user.get_default_key().unwrap();
        let signing = user.get_signing_key(&key).unwrap();
        let permission = Permission::Write(10);
        let txn = db.new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_auth_key(&key, AuthKey::active(None, permission))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        db.share().await.unwrap();
        self.sync
            .sync_with_peer_for_bootstrap_with_key(
                address,
                db.root_id(),
                &signing,
                "peer",
                permission,
            )
            .await
            .unwrap();
        self.sync.flush().await.unwrap();
        let (identity, _) = Database::find_sigkeys(self.registry.instance(), db.root_id(), &key)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        user.map_key(&key, db.root_id(), identity).await.unwrap();
        user.open_database(db.root_id()).await.unwrap()
    }
}

async fn schedule_payload(
    engine: &RoutineEngine,
    owner: &ID,
    row: &Schedule,
) -> AgentSchedulePayload {
    let mut payload = AgentSchedulePayload {
        owner_agent_db_id: owner.to_string(),
        schedule_id: row.id.clone(),
        generation: None,
        prompt: row.prompt.clone(),
        target: serde_json::to_value(&row.target).unwrap(),
        one_shot: false,
    };
    payload.generation = Some(
        engine
            .current_generation(&payload.routine_id())
            .await
            .unwrap(),
    );
    payload
}

async fn schedule_row(adb: &AgentDb, id: &str) -> (String, Schedule) {
    adb.find_schedule_row(id).await.unwrap().unwrap()
}

async fn assert_skip(peer: &Peer, adb: &AgentDb, payload: AgentSchedulePayload) {
    let tips = adb.database().snapshot().await.unwrap().into_tips();
    let calls = peer.mock.recorded_calls().len();
    Box::pin(peer.server.fire_agent_schedule(payload))
        .await
        .unwrap();
    // No reservation/refund or audit write, even if the visible row would match.
    assert_eq!(adb.database().snapshot().await.unwrap().into_tips(), tips);
    assert_eq!(peer.mock.recorded_calls().len(), calls);
}

async fn exercise(scoped: bool, retarget: bool) {
    let home = Box::pin(Peer::new()).await;
    let peer = Box::pin(Peer::new()).await;
    home.sync
        .register_transport("http", HttpTransport::builder().bind("127.0.0.1:0"))
        .await
        .unwrap();
    home.sync.accept_connections().await.unwrap();
    let address = Address::http(home.sync.get_server_address_for("http").await.unwrap());
    peer.sync
        .register_transport("http", HttpTransport::builder())
        .await
        .unwrap();

    let (entry, home_adb) = seed_agent(&home.server, &home.registry, "alpha").await;
    let peer_adb_id = peer
        .adopt(home_adb.database(), &address)
        .await
        .root_id()
        .clone();
    assert_eq!(peer_adb_id, entry.db_id);
    let peer_key = peer.registry.default_pubkey().await.unwrap();
    assert_ne!(peer_key, entry.pubkey);
    let signing = peer
        .registry
        .user_for_tests()
        .await
        .get_signing_key(&peer_key)
        .unwrap();
    peer.server.agent_index().register(DbEntry {
        pubkey: peer_key,
        ..entry.clone()
    });
    let peer_adb = peer.server.open_agent_db_by_name("alpha").await.unwrap();
    let sync_agent = || async {
        peer.sync
            .sync_with_peer_as(&address, Some(&entry.db_id), Some(&signing))
            .await
            .unwrap();
        peer.sync.flush().await.unwrap();
        home.sync.flush().await.unwrap();
    };

    let (_, home_session) = home.registry.create_session(Some("cli")).await.unwrap();
    let sid = home_session.root_id().to_string();
    home.registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    home.register(&home_session).await;
    let peer_session = peer.adopt(&home_session, &address).await;
    peer.registry
        .upsert_session_catalog(&sid, Some("cli"), None)
        .await
        .unwrap();
    assert!(home.server.peer_is_home_for(&sid, "alpha").await);
    assert!(!peer.server.peer_is_home_for(&sid, "alpha").await);
    assert!(home.server.is_session_open(&sid).await);
    assert!(!peer.server.is_session_open(&sid).await);
    assert_eq!(home.session_status(&sid).await, SessionStatus::Active);
    assert_eq!(peer.session_status(&sid).await, SessionStatus::Active);

    let target = |sid: &str| {
        if scoped {
            ScheduleTarget::ScopedPinned {
                session_db_id: sid.into(),
                scope: crate::grants::JobScope {
                    tools: vec![],
                    capabilities: Default::default(),
                },
            }
        } else {
            ScheduleTarget::Pinned {
                session_db_id: sid.into(),
            }
        }
    };
    let mut row = Schedule::new(
        "checkin",
        Trigger::Interval {
            period: Duration::from_secs(3600),
        },
        "check in",
        target(&sid),
    );
    row.max_fires = Some(3);
    home_adb.upsert_schedule(row.clone()).await.unwrap();
    let before = schedule_row(&home_adb, &row.id).await;
    assert_eq!(before.1, row);
    sync_agent().await;
    assert_eq!(schedule_row(&peer_adb, &row.id).await, before);
    let owner = entry.db_id.to_string();
    let peer_engine = schedule_engine_for(&peer.server, &peer.registry, &owner, &peer_adb).await;
    let peer_payload = schedule_payload(&peer_engine, &entry.db_id, &row).await;

    if retarget {
        let (_, replacement_session) = home.registry.create_session(Some("cli")).await.unwrap();
        let replacement_sid = replacement_session.root_id().to_string();
        home.registry
            .attach_agent_to_session(&replacement_sid, &entry)
            .await
            .unwrap();
        home.register(&replacement_session).await;
        let (arrived, reached) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let (result, replacement) = tokio::join!(
            RETARGET_PAUSE.scope(
                Cell::new(Some((arrived, resume))),
                Box::pin(peer.server.fire_agent_schedule(peer_payload))
            ),
            async {
                reached.await.unwrap();
                row.target = target(&replacement_sid);
                row.prompt = "replacement prompt".into();
                home_adb.upsert_schedule(row.clone()).await.unwrap();
                sync_agent().await;
                let replacement = schedule_row(&home_adb, &row.id).await;
                assert_ne!(replacement.0, before.0);
                assert_eq!(replacement.1, row);
                assert_eq!(schedule_row(&peer_adb, &row.id).await, replacement);
                release.send(()).unwrap();
                replacement
            }
        );
        result.unwrap();
        assert_eq!(schedule_row(&peer_adb, &row.id).await, replacement);
        sync_agent().await;
        assert_eq!(schedule_row(&home_adb, &row.id).await, replacement);
        assert!(peer_adb.list_schedule_fires().await.unwrap().is_empty());
        assert!(peer.mock.recorded_calls().is_empty());
    } else {
        assert_skip(&peer, &peer_adb, peer_payload.clone()).await;
        assert_eq!(schedule_row(&peer_adb, &row.id).await, before);
        sync_agent().await;
        assert_eq!(schedule_row(&home_adb, &row.id).await, before);

        peer.register(&peer_session).await;
        assert!(peer.server.is_session_open(&sid).await);
        let skips = peer.server.home_skip_count(&sid, "alpha").await;
        assert_skip(&peer, &peer_adb, peer_payload).await;
        assert_eq!(peer.server.home_skip_count(&sid, "alpha").await, skips + 1);
        assert_eq!(schedule_row(&peer_adb, &row.id).await, before);

        let home_engine =
            schedule_engine_for(&home.server, &home.registry, &owner, &home_adb).await;
        let home_payload = schedule_payload(&home_engine, &entry.db_id, &row).await;
        home.mock.push_text("scheduled response");
        Box::pin(home.server.fire_agent_schedule(home_payload.clone()))
            .await
            .unwrap();
        assert_eq!(home.mock.recorded_calls().len(), 1);
        let fires = home_adb.list_schedule_fires().await.unwrap();
        assert_eq!(fires.len(), 1);
        assert_eq!(fires[0].schedule_id, row.id);
        assert_eq!(fires[0].session_db_id, sid);
        assert!(!fires[0].fresh);
        let after_fire = schedule_row(&home_adb, &row.id).await;
        row.fire_count = 1;
        assert_eq!(after_fire.1, row);
        sync_agent().await;
        assert_eq!(schedule_row(&peer_adb, &row.id).await, after_fire);

        home.registry.mark_session_closed(&sid).await.unwrap();
        home.server.deregister_session(&sid).await;
        assert_eq!(home.session_status(&sid).await, SessionStatus::Closed);
        assert!(!home.server.is_session_open(&sid).await);
        assert_eq!(
            home_engine
                .current_generation(&home_payload.routine_id())
                .await,
            home_payload.generation
        );
        assert_skip(&home, &home_adb, home_payload).await;
        assert_eq!(schedule_row(&home_adb, &row.id).await, after_fire);
        sync_agent().await;
        assert_eq!(schedule_row(&peer_adb, &row.id).await, after_fire);
        assert_eq!(peer.session_status(&sid).await, SessionStatus::Active);
    }

    home.server.shutdown().await;
    peer.server.shutdown().await;
    home.sync.stop_server().await.unwrap();
}
