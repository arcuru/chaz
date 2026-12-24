//! Hermetic workspace tests: a fake homeserver and fake session registry,
//! with real Eidetica persistence and a disk/service reopen for recovery.

use super::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex as StdMutex;

use eidetica::backend::{
    BackendImpl,
    database::{InMemory, Sqlite},
};
use eidetica::crdt::{Doc, doc::Value};
use eidetica::store::DocStore;
use eidetica::{Instance, NewAccount};

use super::storage::STORE;

const MANAGER: &str = "@patrick:example.org";
const BOT: &str = "@chaz:example.org";
const LOGIN: &str = "@chaz:example.org";
const AGENT: &str = "chaz";

#[derive(Clone, Copy, Debug)]
enum Create {
    Ok,
    Reject,
    /// The room is created but the response is lost.
    LostResponse,
    /// The request fails without creating anything, ambiguously.
    LostRequest,
}

#[derive(Default)]
struct HomeServer {
    version: String,
    rooms: Vec<(String, RoomSpec)>,
    script: VecDeque<Create>,
    posts: usize,
    fail_once: HashSet<&'static str>,
    invites: Vec<(String, String)>,
    children: Vec<(String, String)>,
    parents: Vec<(String, String)>,
    names: HashMap<String, String>,
    /// Extra rooms that carry a marker (another copy, for ambiguity tests).
    foreign: Vec<(String, Marker)>,
}

#[derive(Clone, Default)]
struct FakeMatrix(Arc<StdMutex<HomeServer>>);

impl FakeMatrix {
    fn fail(&self, op: &'static str) -> anyhow::Result<()> {
        if self.0.lock().unwrap().fail_once.remove(op) {
            anyhow::bail!("injected {op} failure");
        }
        Ok(())
    }
}

impl MatrixOps for FakeMatrix {
    fn bot_id(&self) -> anyhow::Result<String> {
        Ok(BOT.into())
    }
    async fn default_room_version(&self) -> anyhow::Result<String> {
        Ok(self.0.lock().unwrap().version.clone())
    }
    async fn create_room(&self, spec: &RoomSpec) -> Result<String, CreateError> {
        let mut hs = self.0.lock().unwrap();
        hs.posts += 1;
        let id = format!("!room{}:example.org", hs.posts);
        match hs.script.pop_front().unwrap_or(Create::Ok) {
            Create::Ok => {
                hs.rooms.push((id.clone(), spec.clone()));
                Ok(id)
            }
            Create::Reject => Err(CreateError::Rejected("M_FORBIDDEN".into())),
            Create::LostResponse => {
                hs.rooms.push((id, spec.clone()));
                Err(CreateError::Uncertain("connection reset".into()))
            }
            Create::LostRequest => Err(CreateError::Uncertain("timed out".into())),
        }
    }
    async fn find_marked_rooms(&self, marker: &Marker) -> anyhow::Result<Vec<String>> {
        self.fail("lookup")?;
        let hs = self.0.lock().unwrap();
        Ok(hs
            .rooms
            .iter()
            .filter(|(_, s)| &s.marker == marker)
            .map(|(id, _)| id.clone())
            .chain(
                hs.foreign
                    .iter()
                    .filter(|(_, m)| m == marker)
                    .map(|(id, _)| id.clone()),
            )
            .collect())
    }
    async fn invite(&self, room: &str, user: &str) -> anyhow::Result<()> {
        self.fail("invite")?;
        let mut hs = self.0.lock().unwrap();
        let entry = (room.to_string(), user.to_string());
        if !hs.invites.contains(&entry) {
            hs.invites.push(entry);
        }
        Ok(())
    }
    async fn link_child(&self, space: &str, child: &str) -> anyhow::Result<()> {
        self.fail("link_child")?;
        let mut hs = self.0.lock().unwrap();
        hs.children.push((space.into(), child.into()));
        Ok(())
    }
    async fn link_parent(&self, child: &str, space: &str) -> anyhow::Result<()> {
        self.fail("link_parent")?;
        let mut hs = self.0.lock().unwrap();
        hs.parents.push((child.into(), space.into()));
        Ok(())
    }
    async fn name_matches(&self, room: &str, name: &str) -> anyhow::Result<bool> {
        self.fail("name_power")?;
        let hs = self.0.lock().unwrap();
        Ok(hs.names.get(room).map(String::as_str).or_else(|| {
            hs.rooms
                .iter()
                .find(|(id, _)| id == room)
                .map(|(_, spec)| spec.name.as_str())
        }) == Some(name))
    }
    async fn set_name(&self, room: &str, name: &str) -> anyhow::Result<()> {
        self.fail("set_name")?;
        let mut hs = self.0.lock().unwrap();
        hs.names.insert(room.into(), name.into());
        if hs.fail_once.remove("set_name_response") {
            anyhow::bail!("injected lost rename response");
        }
        Ok(())
    }
}

#[derive(Default)]
struct Registry {
    by_source: HashMap<String, String>,
    bindings: HashMap<String, String>,
    labels: HashMap<String, String>,
    proposals: HashMap<(String, String), (String, String)>,
    delivery: HashSet<(String, String)>,
    creates: usize,
    fail_once: HashSet<&'static str>,
}

#[derive(Clone, Default)]
struct FakeSessions(Arc<StdMutex<Registry>>);

impl FakeSessions {
    fn fail(&self, op: &'static str) -> anyhow::Result<()> {
        if self.0.lock().unwrap().fail_once.remove(op) {
            anyhow::bail!("injected {op} failure");
        }
        Ok(())
    }
}

impl SessionOps for FakeSessions {
    fn agent_id(&self) -> anyhow::Result<String> {
        Ok("agent-id".into())
    }
    async fn provision(
        &self,
        room: &str,
        source: &str,
        allow_create: bool,
    ) -> anyhow::Result<String> {
        let mut reg = self.0.lock().unwrap();
        let sid = match reg.by_source.get(source) {
            Some(sid) => sid.clone(),
            None => {
                anyhow::ensure!(
                    allow_create,
                    "session creation outcome is unknown; refusing a replacement"
                );
                reg.creates += 1;
                let sid = format!("session-{}", reg.creates);
                reg.by_source.insert(source.into(), sid.clone());
                sid
            }
        };
        if reg.fail_once.remove("provision") {
            anyhow::bail!("injected failure after DB creation");
        }
        if let Some(bound) = reg.bindings.get(room) {
            anyhow::ensure!(bound == &sid, "room already bound elsewhere");
        }
        reg.bindings.insert(room.into(), sid.clone());
        Ok(sid)
    }
    async fn install_delivery(&self, room: &str, session: &str) -> anyhow::Result<()> {
        self.fail("delivery")?;
        let mut reg = self.0.lock().unwrap();
        anyhow::ensure!(reg.bindings.get(room).map(String::as_str) == Some(session));
        reg.delivery.insert((room.into(), session.into()));
        Ok(())
    }
    async fn check_binding(&self, room: &str, session: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.0
                .lock()
                .unwrap()
                .bindings
                .get(room)
                .map(String::as_str)
                == Some(session),
            "workspace binding changed"
        );
        Ok(())
    }
    async fn set_label(&self, session: &str, label: &str) -> anyhow::Result<bool> {
        self.fail("label")?;
        let previous = self
            .0
            .lock()
            .unwrap()
            .labels
            .insert(session.into(), label.into());
        Ok(previous.as_deref() != Some(label))
    }
    async fn rename_proposal(
        &self,
        room: &str,
        session: &str,
        proposal: &str,
    ) -> anyhow::Result<MatrixRenameProposal> {
        self.check_binding(room, session).await?;
        let registry = self.0.lock().unwrap();
        let (request_id, title) = registry
            .proposals
            .get(&(session.into(), proposal.into()))
            .ok_or_else(|| anyhow::anyhow!("no matching rename proposal in this chat"))?;
        Ok(MatrixRenameProposal {
            request_id: request_id.clone(),
            title: title.clone(),
        })
    }
}

struct Harness {
    _instance: Instance,
    store: WorkspaceStore,
    hs: FakeMatrix,
    reg: FakeSessions,
    ws: Workspace<FakeMatrix, FakeSessions>,
    events: std::sync::atomic::AtomicUsize,
}

async fn harness(version: &str) -> Harness {
    harness_on(Box::new(InMemory::new()), version).await
}

async fn harness_on(backend: Box<dyn BackendImpl>, version: &str) -> Harness {
    let (instance, mut user) =
        Instance::create_backend(backend, NewAccount::with_password("t", "test-password"))
            .await
            .unwrap();
    let mut settings = Doc::new();
    settings.set("name", "chaz_peer");
    let key = user.get_default_key().unwrap();
    let db = user.create_database(settings, &key).await.unwrap();
    let store = WorkspaceStore::new(db, LOGIN);
    let hs = FakeMatrix::default();
    hs.0.lock().unwrap().version = version.into();
    let reg = FakeSessions::default();
    let ws = open(&store, &hs, &reg, AGENT, Some(MANAGER)).await.unwrap();
    Harness {
        _instance: instance,
        store,
        hs,
        reg,
        ws,
        events: Default::default(),
    }
}

async fn open(
    store: &WorkspaceStore,
    hs: &FakeMatrix,
    reg: &FakeSessions,
    agent: &str,
    manager: Option<&str>,
) -> anyhow::Result<Workspace<FakeMatrix, FakeSessions>> {
    Workspace::open(
        store.clone(),
        hs.clone(),
        reg.clone(),
        LOGIN.into(),
        agent.into(),
        manager.map(str::to_string),
    )
    .await
}

impl Harness {
    fn next_event(&self) -> String {
        let n = self
            .events
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("$event{n}")
    }

    async fn send_as(&self, sender: &str, origin: Origin, command: &str) -> String {
        let event = self.next_event();
        self.send_event(sender, origin, command, &event).await
    }

    async fn send_event(&self, sender: &str, origin: Origin, command: &str, event: &str) -> String {
        self.ws
            .handle(Request {
                sender,
                event_id: event,
                room_id: "!dm:example.org",
                origin,
                command,
            })
            .await
            .unwrap()
    }

    async fn send(&self, origin: Origin, command: &str) -> String {
        self.send_as(MANAGER, origin, command).await
    }

    async fn lobby(&self, command: &str) -> String {
        self.send(Origin::Managed(Place::Lobby), command).await
    }

    async fn state(&self) -> WorkspaceState {
        self.store.load().await.unwrap().unwrap()
    }

    async fn setup(&self) -> WorkspaceState {
        let preview = self.send(Origin::Direct, "workspace setup").await;
        assert!(preview.contains("workspace confirm op-1"), "{preview}");
        let done = self.send(Origin::Direct, "workspace confirm op-1").await;
        assert!(
            done.contains("op-1: workspace setup \u{2014} done"),
            "{done}"
        );
        self.state().await
    }

    fn posts(&self) -> usize {
        self.hs.0.lock().unwrap().posts
    }
}

#[tokio::test]
async fn clear_refuses_a_workspace_operation_waiting_for_sync() {
    let h = harness("12").await;
    // A management operation can hold this lock while waiting for a new room's
    // sync echo. The message callback for clear must not wait on that lock.
    let _operation = h.ws.state.lock().await;
    let refusal = tokio::time::timeout(
        Duration::from_secs(1),
        h.ws.clear_chat(MANAGER, "!chat:example.org", |_| async {
            panic!("busy workspace must not start replacement")
        }),
    )
    .await
    .expect("clear blocked the sync callback")
    .unwrap_err();
    assert_eq!(
        refusal.to_string(),
        "workspace is busy; try !chaz clear again later"
    );
}

#[tokio::test]
async fn setup_previews_then_creates_and_reuses_notifications() {
    let h = harness("12").await;
    let preview = h.send(Origin::Direct, "workspace setup").await;
    for expected in [
        "Bot @chaz:example.org on login @chaz:example.org, owning agent chaz (agent-id), manager @patrick:example.org",
        "Room version 12",
        "A Notifications chat with its own session for chaz",
        "permanent, unlimited power",
        "not end-to-end encrypt",
        "No existing sessions or rooms are listed",
    ] {
        assert!(
            preview.contains(expected),
            "missing {expected:?}: {preview}"
        );
    }
    assert_eq!(h.posts(), 0, "a preview creates nothing");
    // Asking again returns the same pending preview, not a second one.
    let again = h.send(Origin::Direct, "workspace setup").await;
    assert!(again.starts_with("op-1:"), "{again}");

    let state = h.setup().await;
    let (space, lobby) = (state.space.clone().unwrap(), state.lobby.clone().unwrap());
    let chat = state
        .chat(NOTIFICATIONS_HANDLE)
        .expect("setup did not create Notifications");
    let session = chat.session_db_id.as_deref().unwrap();
    assert!(chat.ready);
    {
        let hs = h.hs.0.lock().unwrap();
        let roles: Vec<Role> = hs.rooms.iter().map(|(_, s)| s.role).collect();
        assert_eq!(roles, vec![Role::Space, Role::Lobby, Role::Chat]);
        assert_eq!(hs.rooms[2].1.name, "Notifications");
        assert!(hs.rooms.iter().all(|(_, s)| s.room_version == "12"));
        assert_eq!(
            hs.children,
            vec![
                (space.clone(), lobby.clone()),
                (space.clone(), chat.room_id.clone())
            ]
        );
        assert_eq!(
            hs.parents,
            vec![
                (lobby.clone(), space.clone()),
                (chat.room_id.clone(), space.clone())
            ]
        );
        assert_eq!(
            hs.invites,
            vec![
                (space.clone(), MANAGER.into()),
                (lobby.clone(), MANAGER.into()),
                (chat.room_id.clone(), MANAGER.into())
            ],
            "only the manager is invited"
        );
    }
    assert_eq!(h.ws.index().get(&space), Some(Place::Space));
    assert_eq!(h.ws.index().get(&lobby), Some(Place::Lobby));
    assert_eq!(
        h.reg.0.lock().unwrap().creates,
        1,
        "no session for Space or Lobby"
    );
    h.reg.check_binding(&chat.room_id, session).await.unwrap();
    let again = h.send(Origin::Direct, "workspace setup").await;
    assert!(
        again.contains(&format!("Notifications: {}", link(&chat.room_id))),
        "{again}"
    );
    assert_eq!(h.state().await, state);
    assert_eq!(h.posts(), 3);
    assert_eq!(h.reg.0.lock().unwrap().creates, 1);
}

#[tokio::test]
async fn existing_workspace_adds_notifications_only_after_confirmation_and_reconciles_loss() {
    let h = harness("12").await;
    h.send(Origin::Direct, "workspace setup").await;
    // A legacy preview did not ask for Notifications and did not store the field.
    {
        let mut state = h.ws.state.lock().await;
        let state = state.as_mut().unwrap();
        state.operations[0].with_notifications = false;
        h.store.save(state).await.unwrap();
    }
    assert!(!h.state().await.op("op-1").unwrap().with_notifications);
    let reply = h.send(Origin::Direct, "workspace confirm op-1").await;
    assert!(reply.contains("workspace setup — done"), "{reply}");
    assert_eq!(h.posts(), 2);
    // A user-created namesake cannot stand in for the setup-owned destination.
    h.lobby("chat new Notifications").await;
    let original = h.state().await;
    let preview = h.send(Origin::Direct, "workspace setup").await;
    assert!(preview.contains("workspace confirm op-3"), "{preview}");
    assert!(preview.contains("Room version 12"), "{preview}");
    assert_eq!(h.posts(), 3);

    h.hs.0
        .lock()
        .unwrap()
        .script
        .push_back(Create::LostResponse);
    let uncertain = h.send(Origin::Direct, "workspace confirm op-3").await;
    assert!(uncertain.contains("uncertain"), "{uncertain}");
    assert_eq!(h.send(Origin::Direct, "workspace setup").await, uncertain);
    let cancel = h.lobby("workspace cancel op-3").await;
    assert!(
        cancel.contains("retry to reconcile the same room"),
        "{cancel}"
    );
    let done = h.lobby("workspace retry op-3").await;
    assert!(done.contains("done"), "{done}");
    let after = h.state().await;
    assert_eq!(after.space, original.space);
    assert_eq!(after.lobby, original.lobby);
    assert_eq!(after.chat("c1"), original.chat("c1"));
    let chat = after.chat(NOTIFICATIONS_HANDLE).unwrap();
    assert_ne!(chat.room_id, original.chat("c1").unwrap().room_id);
    assert_ne!(
        chat.session_db_id,
        original.chat("c1").unwrap().session_db_id
    );
    assert_eq!(h.posts(), 4);
    assert_eq!(h.reg.0.lock().unwrap().creates, 2);
}

#[tokio::test]
async fn unrecognized_room_version_refuses_setup() {
    for version in ["org.example.custom", "0", "13"] {
        let h = harness(version).await;
        let reply = h.send(Origin::Direct, "workspace setup").await;
        assert!(reply.contains("not recognized"), "{reply}");
        assert!(h.store.load().await.unwrap().is_none());
    }
}

#[tokio::test]
async fn unauthorized_or_misplaced_commands_change_nothing() {
    let h = harness("12").await;
    let other = "@friend:example.org";
    let reply = h.send_as(other, Origin::Direct, "workspace setup").await;
    assert!(
        reply.contains("limited to the configured manager"),
        "{reply}"
    );
    let reply = h.send(Origin::Other, "workspace setup").await;
    assert!(reply.contains("direct chat"), "{reply}");
    assert!(h.store.load().await.unwrap().is_none());

    let before = h.setup().await;
    let posts = h.posts();
    for (sender, origin, cmd) in [
        (other, Origin::Managed(Place::Lobby), "chat new Stolen"),
        (MANAGER, Origin::Direct, "chat new Not here"),
        (MANAGER, Origin::Other, "chat new Not here"),
        (MANAGER, Origin::Other, "workspace status"),
        (
            MANAGER,
            Origin::Managed(Place::Lobby),
            "workspace confirm op-1",
        ),
        (MANAGER, Origin::Managed(Place::Lobby), "chat new"),
        (
            MANAGER,
            Origin::Managed(Place::Lobby),
            "chat new two\u{7}lines",
        ),
    ] {
        let reply = h.send_as(sender, origin, cmd).await;
        assert!(reply.starts_with("!chaz Error:"), "{cmd}: {reply}");
    }
    assert_eq!(h.posts(), posts);
    assert_eq!(h.state().await, before);
    // The Space never replies, even to the manager.
    let none =
        h.ws.handle(Request {
            sender: MANAGER,
            event_id: "$space",
            room_id: "!space",
            origin: Origin::Managed(Place::Space),
            command: "chat list",
        })
        .await;
    assert_eq!(none, None);

    // No manager configured: everything except help refuses.
    let err = open(&h.store, &h.hs, &h.reg, AGENT, None)
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("refusing"), "{err}");
}

#[tokio::test]
async fn a_record_for_another_identity_or_a_malformed_record_refuses() {
    let h = harness("12").await;
    h.setup().await;
    for (agent, manager) in [("other-agent", MANAGER), (AGENT, "@else:example.org")] {
        let err = open(&h.store, &h.hs, &h.reg, agent, Some(manager))
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("refusing"), "{err}");
    }
    for field in ["bot", "agent"] {
        let mut state = h.state().await;
        if field == "bot" {
            state.bot_mxid = "@other:example.org".into();
        } else {
            state.agent_db_id = "other-id".into();
        }
        h.store.save(&state).await.unwrap();
        let err = open(&h.store, &h.hs, &h.reg, AGENT, Some(MANAGER))
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("refusing"), "{err}");
        state.bot_mxid = BOT.into();
        state.agent_db_id = "agent-id".into();
        h.store.save(&state).await.unwrap();
    }
    let txn = h.store.db.new_transaction().await.unwrap();
    let records = txn.get_store::<DocStore>(STORE).await.unwrap();
    let mut bad = records.get_node(&h.store.key).await.unwrap();
    records.set_string(&h.store.key, "{not json").await.unwrap();
    txn.commit().await.unwrap();
    let err = open(&h.store, &h.hs, &h.reg, AGENT, Some(MANAGER))
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("malformed"), "{err}");

    // Incomplete native state must fail this login's startup. The other
    // login's independent key still has no record.
    bad.remove("state.operations");
    let txn = h.store.db.new_transaction().await.unwrap();
    txn.get_store::<DocStore>(STORE)
        .await
        .unwrap()
        .set(&h.store.key, bad)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let err = open(&h.store, &h.hs, &h.reg, AGENT, Some(MANAGER))
        .await
        .err()
        .unwrap();
    assert!(
        format!("{err:#}").contains("missing workspace field operations"),
        "{err:#}"
    );
    assert!(
        WorkspaceStore::new(h.store.db.clone(), "@other:example.org")
            .load()
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn each_new_chat_gets_its_own_room_and_session() {
    let h = harness("12").await;
    let state = h.setup().await;
    let space = state.space.unwrap();
    let a = h.lobby("chat new Bike repair").await;
    assert!(
        a.contains("op-3: new chat \u{201c}Bike repair\u{201d} (c1) \u{2014} done"),
        "{a}"
    );
    assert!(a.contains("Open chat: https://matrix.to/#/"), "{a}");
    let b = h.lobby("chat new Trip plans").await;
    assert!(b.contains("(c2) \u{2014} done"), "{b}");

    let state = h.state().await;
    assert_eq!(state.chats.len(), 3);
    let (c1, c2) = (state.chat("c1").unwrap(), state.chat("c2").unwrap());
    assert_ne!(c1.room_id, c2.room_id);
    assert_ne!(c1.session_db_id, c2.session_db_id);
    assert!(c1.ready && c2.ready);
    {
        let reg = h.reg.0.lock().unwrap();
        assert_eq!(reg.creates, 3);
        assert_eq!(
            reg.bindings[&c1.room_id],
            *c1.session_db_id.as_ref().unwrap()
        );
        assert_eq!(
            reg.labels[c1.session_db_id.as_ref().unwrap()],
            "Bike repair"
        );
        assert!(
            reg.delivery
                .contains(&(c1.room_id.clone(), c1.session_db_id.clone().unwrap()))
        );
    }
    {
        let hs = h.hs.0.lock().unwrap();
        let chat_spec = &hs.rooms.iter().find(|(id, _)| id == &c1.room_id).unwrap().1;
        assert_eq!(chat_spec.role, Role::Chat);
        assert_eq!(chat_spec.name, "Bike repair");
        assert!(hs.children.contains(&(space.clone(), c1.room_id.clone())));
        assert!(hs.invites.contains(&(c1.room_id.clone(), MANAGER.into())));
    }
    assert_eq!(
        h.ws.index().get(&c1.room_id),
        Some(Place::Chat {
            handle: "c1".into(),
            ready: true,
            session_db_id: c1.session_db_id.clone(),
        })
    );
    // The directory lists exactly the workspace's chats.
    let list = h.lobby("chat list").await;
    assert!(
        list.contains("c1 \u{201c}Bike repair\u{201d}") && list.contains("c2"),
        "{list}"
    );
    assert_eq!(list.lines().count(), 4, "{list}");
}

#[tokio::test]
async fn repeated_and_concurrent_delivery_of_one_request_creates_one_chat() {
    let h = harness("12").await;
    h.setup().await;
    let origin = Origin::Managed(Place::Lobby);
    let (a, b) = tokio::join!(
        h.send_event(MANAGER, origin.clone(), "chat new Once", "$same"),
        h.send_event(MANAGER, origin.clone(), "chat new Once", "$same"),
    );
    assert_eq!(a, b);
    let c = h
        .send_event(MANAGER, origin, "chat new Once", "$same")
        .await;
    assert_eq!(a, c);
    assert_eq!(h.state().await.chats.len(), 2);
    assert_eq!(h.posts(), 4, "Space, Lobby, Notifications, one user chat");
    assert_eq!(h.reg.0.lock().unwrap().creates, 2);
    let restarted = open(&h.store, &h.hs, &h.reg, AGENT, Some(MANAGER))
        .await
        .unwrap();
    let receipt = restarted
        .handle(Request {
            sender: MANAGER,
            event_id: "$same",
            room_id: "!lobby",
            origin: Origin::Managed(Place::Lobby),
            command: "chat new Once",
        })
        .await
        .unwrap();
    assert_eq!(receipt, a);
    assert_eq!(h.posts(), 4);
}

#[tokio::test]
async fn installed_workspace_disconnect_shares_the_probe_recovery_epoch() {
    use chaz_core::instance::{
        CleanupCause, ServiceGeneration, retire_service_connection, supervise_service,
    };
    use eidetica::service::ServiceServer;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct Installed<'a> {
        client: Instance,
        failure: Option<anyhow::Error>,
        cleanups: &'a StdMutex<Vec<CleanupCause>>,
        fault: &'a Notify,
    }
    impl ServiceGeneration for Installed<'_> {
        fn instance(&self) -> Instance {
            self.client.clone()
        }
        async fn finished(&mut self) -> anyhow::Result<()> {
            // The transport task has already returned, before the next probe.
            Err(self.failure.take().unwrap())
        }
        async fn shutdown(&mut self, cause: CleanupCause) -> Result<(), String> {
            self.cleanups.lock().unwrap().push(cause);
            if cause == CleanupCause::ServiceProbeFailed {
                self.fault.notify_one();
            }
            Ok(())
        }
    }

    let h = harness("12").await;
    h.setup().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("workspace.sock");
    let service = ServiceServer::bind(h._instance.clone(), &socket)
        .await
        .unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(());
    let task = tokio::spawn(service.run(stopped));
    let cleanups = StdMutex::new(Vec::new());
    let fault = Notify::new();
    let installed = async |disconnect: bool| {
        let client = Instance::connect(format!("unix://{}", socket.display()))
            .await
            .unwrap();
        let user = client.login_account("t", "test-password").await.unwrap();
        let store = WorkspaceStore::new(
            user.open_database(h.store.db.root_id()).await.unwrap(),
            LOGIN,
        );
        if disconnect {
            retire_service_connection(&client);
        }
        let agent = if disconnect { AGENT } else { "wrong-agent" };
        let failure = open(&store, &h.hs, &h.reg, agent, Some(MANAGER))
            .await
            .err()
            .expect("workspace open must fail");
        Installed {
            client,
            failure: Some(failure),
            cleanups: &cleanups,
            fault: &fault,
        }
    };
    let mut permanent = installed(false).await;
    let error = supervise_service(
        &mut permanent,
        || async { panic!("identity failure rebuilt") },
        std::future::pending,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("workspace identity differs"));
    assert_eq!(
        cleanups.lock().unwrap().pop(),
        Some(CleanupCause::GenerationFinished)
    );

    let mut first = installed(true).await;
    let mut replacement = Some(installed(true).await);
    let shutdown = Notify::new();
    let run = supervise_service(
        &mut first,
        || std::future::ready(Ok(replacement.take().expect("second disconnect rebuilt"))),
        || async {
            shutdown.notified().await;
            None
        },
    );
    tokio::pin!(run);
    let error = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            biased;
            result = &mut run => panic!("exited before shutdown: {result:?}"),
            () = fault.notified() => shutdown.notify_one(),
        }
        run.await.unwrap_err()
    })
    .await
    .unwrap();
    assert_eq!(
        *cleanups.lock().unwrap(),
        [
            CleanupCause::GenerationReplacement,
            CleanupCause::ServiceProbeFailed
        ]
    );
    assert!(
        error
            .to_string()
            .contains("before a successful post-reconciliation probe")
    );
    drop(stop);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_lost_create_response_is_reconciled_never_reposted() {
    use eidetica::service::ServiceServer;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("workspace.db").display()
    );
    let h = harness_on(Box::new(Sqlite::connect(&url).await.unwrap()), "12").await;
    h.setup().await;
    h.hs.0
        .lock()
        .unwrap()
        .script
        .push_back(Create::LostResponse);
    let reply = h.lobby("chat new Bike").await;
    assert!(
        reply.contains("uncertain") && reply.contains("will not be sent again"),
        "{reply}"
    );
    let state = h.state().await;
    assert!(state.chat("c1").is_none(), "no room ID is known yet");
    assert_eq!(
        state.op("op-3").unwrap().steps["room.create"],
        Step::Attempted
    );
    // Other management waits for the uncertain operation.
    let busy = h.lobby("chat new Other").await;
    assert!(busy.contains("op-3 is unfinished"), "{busy}");

    h.hs.0.lock().unwrap().fail_once.insert("lookup");
    let held = h.lobby("workspace retry op-3").await;
    assert!(held.contains("cannot check rooms"), "{held}");
    assert_eq!(h.posts(), 4, "a lookup failure never repeats createRoom");

    // Verify the writer, not just its reader: nested records/lists and a
    // native counter must be visible through the pinned DocStore codec.
    let txn = h.store.db.new_transaction().await.unwrap();
    let records = txn.get_store::<DocStore>(STORE).await.unwrap();
    let native = records
        .get_node(&h.store.key)
        .await
        .expect("native workspace Doc");
    assert!(native.is_atomic());
    assert_eq!(native.get("state.next_op"), Some(&Value::Int(3)));
    assert!(native.get("state.operations").unwrap().as_list().is_some());
    // The pre-upgrade reader is not a supported rollback reader.
    assert!(records.get_string(&h.store.key).await.is_err());

    // Install the historical JSON snapshot as if the older bridge had stopped
    // at this point. Reopen the disk, use a new service client, then reconcile.
    let state = h.state().await;
    records
        .set_string(&h.store.key, serde_json::to_string(&state).unwrap())
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let sid = h.store.db.root_id().clone();
    let posts = h.posts();
    let hs = h.hs.clone();
    let reg = h.reg.clone();
    drop(records);
    drop(h);
    let reopened = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match Instance::connect(&url).await {
                Ok(instance) => break instance,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("SQLite instance was not released");
    let socket = dir.path().join("workspace.sock");
    let service = ServiceServer::bind(reopened, &socket).await.unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(());
    let task = tokio::spawn(service.run(stopped));
    let client = Instance::connect(format!("unix://{}", socket.display()))
        .await
        .unwrap();
    let user = client.login_account("t", "test-password").await.unwrap();
    let store = WorkspaceStore::new(user.open_database(&sid).await.unwrap(), LOGIN);
    assert_eq!(store.load().await.unwrap(), Some(state));
    let ws = open(&store, &hs, &reg, AGENT, Some(MANAGER)).await.unwrap();
    let reply = ws
        .handle(Request {
            sender: MANAGER,
            event_id: "$retry",
            room_id: "!lobby",
            origin: Origin::Managed(Place::Lobby),
            command: "workspace retry op-3",
        })
        .await
        .unwrap();
    assert!(reply.contains("done"), "{reply}");
    assert_eq!(
        hs.0.lock().unwrap().posts,
        posts,
        "the create was not sent again"
    );
    assert_eq!(reg.0.lock().unwrap().creates, 2);
    let mut state = store.load().await.unwrap().unwrap();
    assert_eq!(state.chats.len(), 2);
    assert!(state.chat("c1").unwrap().ready);
    assert_eq!(state.op("op-3").unwrap().last_error, None);

    // A full replacement cannot retain a previous list tail, and a counter
    // past i64::MAX still round-trips (without an unchecked signed cast).
    state.operations.pop();
    state.next_op = u64::MAX;
    store.save(&state).await.unwrap();
    let txn = store.db.new_transaction().await.unwrap();
    let records = txn.get_store::<DocStore>(STORE).await.unwrap();
    assert!(records.get_node(&store.key).await.unwrap().is_atomic());
    assert_eq!(store.load().await.unwrap(), Some(state));

    drop(stop);
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        store.load().await.is_err(),
        "unavailable storage is not absence"
    );
}

#[tokio::test]
async fn an_invisible_or_ambiguous_create_stays_held_until_cancelled() {
    let h = harness("12").await;
    h.setup().await;
    h.hs.0.lock().unwrap().script.push_back(Create::LostRequest);
    h.lobby("chat new Bike").await;
    let posts = h.posts();
    for _ in 0..2 {
        let reply = h.lobby("workspace retry op-3").await;
        assert!(
            reply.contains("no room with its marker is visible"),
            "{reply}"
        );
    }
    assert_eq!(h.posts(), posts);

    // Two rooms with this operation's marker: refuse to choose.
    let marker = Marker {
        workspace: h.state().await.workspace_id,
        operation: "op-3".into(),
        role: Role::Chat,
    };
    {
        let mut hs = h.hs.0.lock().unwrap();
        hs.foreign.push(("!a:example.org".into(), marker.clone()));
        hs.foreign.push(("!b:example.org".into(), marker));
    }
    let reply = h.lobby("workspace retry op-3").await;
    assert!(
        reply.contains("2 rooms carry this operation's marker"),
        "{reply}"
    );
    assert!(h.state().await.chat("c1").is_none());

    let reply = h.lobby("workspace cancel op-3").await;
    assert!(reply.contains("Nothing was deleted"), "{reply}");
    let reply = h.lobby("chat new Bike").await;
    assert!(reply.contains("op-4") && reply.contains("done"), "{reply}");
    assert_eq!(h.posts(), posts + 1);
}

#[tokio::test]
async fn a_rejected_create_can_be_retried_explicitly() {
    let h = harness("12").await;
    h.setup().await;
    h.hs.0.lock().unwrap().script.push_back(Create::Reject);
    let reply = h.lobby("chat new Bike").await;
    assert!(
        reply.contains("incomplete") && reply.contains("refused"),
        "{reply}"
    );
    let reply = h.lobby("workspace retry op-3").await;
    assert!(reply.contains("done"), "{reply}");
    assert_eq!(h.state().await.chats.len(), 2);
}

#[tokio::test]
async fn partial_provisioning_reports_state_and_resumes_only_pending_steps() {
    let h = harness("12").await;
    h.setup().await;
    h.reg.0.lock().unwrap().fail_once.insert("provision");
    let reply = h.lobby("chat new Bike").await;
    assert!(reply.contains("incomplete"), "{reply}");
    assert!(reply.contains("Done: room created."), "{reply}");
    assert!(reply.contains("it is not ready for chat"), "{reply}");
    let state = h.state().await;
    let room = state.chat("c1").unwrap().room_id.clone();
    assert_eq!(
        h.ws.index().get(&room),
        Some(Place::Chat {
            handle: "c1".into(),
            ready: false,
            session_db_id: None,
        })
    );
    assert!(
        !h.hs
            .0
            .lock()
            .unwrap()
            .invites
            .iter()
            .any(|(r, _)| r == &room),
        "nobody is invited before the session is ready"
    );

    h.hs.0.lock().unwrap().fail_once.insert("invite");
    let reply = h.lobby("workspace retry op-3").await;
    assert!(reply.contains("its session is ready"), "{reply}");
    assert!(reply.contains("Pending: invitation sent."), "{reply}");
    let posts = h.posts();
    let cancel = h.lobby("workspace cancel op-3").await;
    assert!(cancel.contains("retry it to finish"), "{cancel}");
    let reply = h.lobby("workspace retry op-3").await;
    assert!(reply.contains("done"), "{reply}");
    assert_eq!(h.posts(), posts);
    assert_eq!(h.reg.0.lock().unwrap().creates, 2);
    let hs = h.hs.0.lock().unwrap();
    assert_eq!(hs.children.iter().filter(|(_, c)| c == &room).count(), 1);
}

#[tokio::test]
async fn setup_with_a_failed_link_finishes_on_retry_and_cannot_be_cancelled() {
    let h = harness("11").await;
    h.hs.0.lock().unwrap().fail_once.insert("link_parent");
    h.send(Origin::Direct, "workspace setup").await;
    let reply = h.send(Origin::Direct, "workspace confirm op-1").await;
    assert!(
        reply.contains("incomplete") && reply.contains("Pending: linked back"),
        "{reply}"
    );
    let reply = h.send(Origin::Direct, "workspace cancel op-1").await;
    assert!(reply.contains("retry it to finish"), "{reply}");
    let reply = h.send(Origin::Direct, "workspace retry op-1").await;
    assert!(reply.contains("done"), "{reply}");
    assert_eq!(h.posts(), 3);
}

#[tokio::test]
async fn rename_is_literal_and_reports_partial_success() {
    let h = harness("12").await;
    h.setup().await;
    h.lobby("chat new Bike repair").await;
    h.reg.0.lock().unwrap().fail_once.insert("label");
    let chat = Origin::Managed(Place::Chat {
        handle: "c1".into(),
        ready: true,
        session_db_id: None,
    });
    let reply = h.send(chat.clone(), "chat rename Winter bike").await;
    assert!(reply.contains("Done: room name changed."), "{reply}");
    assert!(reply.contains("Pending: session label set."), "{reply}");
    let state = h.state().await;
    let room = state.chat("c1").unwrap().room_id.clone();
    assert_eq!(
        state.chat("c1").unwrap().label,
        "Bike repair",
        "record waits for completion"
    );
    assert_eq!(h.hs.0.lock().unwrap().names[&room], "Winter bike");

    let cancel = h.lobby("workspace cancel op-4").await;
    assert!(cancel.contains("finish the session label"), "{cancel}");
    let reply = h.lobby("workspace retry op-4").await;
    assert!(
        reply.contains("Done: room name changed, session label changed."),
        "{reply}"
    );
    let state = h.state().await;
    assert_eq!(state.chat("c1").unwrap().label, "Winter bike");
    assert_eq!(state.chat("c1").unwrap().room_id, room);
    let sid = state.chat("c1").unwrap().session_db_id.clone().unwrap();
    assert_eq!(h.reg.0.lock().unwrap().labels[&sid], "Winter bike");
    let already = h.lobby("chat rename c1 Winter bike").await;
    assert!(
        already.contains("Done: room name already matched, session label already matched."),
        "{already}"
    );

    // Lobby form names the chat by handle.
    let reply = h.lobby("chat rename c1 Spring bike").await;
    assert!(reply.contains("done"), "{reply}");
    let reply = h.lobby("chat rename c9 Nope").await;
    assert!(reply.contains("no workspace chat"), "{reply}");
    assert_eq!(h.state().await.chat("c1").unwrap().label, "Spring bike");
}

#[tokio::test]
async fn rename_refuses_a_changed_binding_before_either_label_write() {
    let h = harness("12").await;
    h.setup().await;
    h.lobby("chat new Bike repair").await;
    let before = h.state().await;
    let chat = before.chat("c1").unwrap();
    h.reg
        .0
        .lock()
        .unwrap()
        .bindings
        .insert(chat.room_id.clone(), "other-session".into());
    let reply = h.lobby("chat rename c1 Winter bike").await;
    assert!(reply.contains("incomplete"), "{reply}");
    assert!(!h.hs.0.lock().unwrap().names.contains_key(&chat.room_id));
    assert_eq!(
        h.reg.0.lock().unwrap().labels[chat.session_db_id.as_ref().unwrap()],
        "Bike repair"
    );
    assert_eq!(h.state().await.chats, before.chats);
    h.reg
        .0
        .lock()
        .unwrap()
        .bindings
        .insert(chat.room_id.clone(), chat.session_db_id.clone().unwrap());
    let reply = h.lobby("workspace retry op-4").await;
    assert!(reply.contains("done"), "{reply}");
}

#[tokio::test]
async fn lost_rename_response_cannot_abandon_inconsistent_labels() {
    let h = harness("12").await;
    h.setup().await;
    h.lobby("chat new Bike repair").await;
    h.hs.0.lock().unwrap().fail_once.insert("set_name_response");
    let reply = h.lobby("chat rename c1 Winter bike").await;
    assert!(reply.contains("incomplete"), "{reply}");
    let before = h.state().await;
    let chat = before.chat("c1").unwrap();
    assert_eq!(h.hs.0.lock().unwrap().names[&chat.room_id], "Winter bike");
    assert_eq!(
        h.reg.0.lock().unwrap().labels[chat.session_db_id.as_ref().unwrap()],
        "Bike repair"
    );

    // Cancellation must not turn an unknown Matrix outcome into permission
    // to abandon the pending coordinated rename, even after a restart.
    let restarted = open(&h.store, &h.hs, &h.reg, AGENT, Some(MANAGER))
        .await
        .unwrap();
    let cancel = restarted
        .handle(Request {
            sender: MANAGER,
            event_id: "$cancel",
            room_id: "!lobby",
            origin: Origin::Managed(Place::Lobby),
            command: "workspace cancel op-4",
        })
        .await
        .unwrap();
    assert!(cancel.contains("retry"), "{cancel}");
    let reply = restarted
        .handle(Request {
            sender: MANAGER,
            event_id: "$retry",
            room_id: "!lobby",
            origin: Origin::Managed(Place::Lobby),
            command: "workspace retry op-4",
        })
        .await
        .unwrap();
    assert!(reply.contains("done"), "{reply}");
    let after = h.state().await;
    assert!(
        reply.contains("room name verified after an unconfirmed write"),
        "{reply}"
    );
    assert_eq!(after.chat("c1").unwrap().label, "Winter bike");
    assert_eq!(
        h.reg.0.lock().unwrap().labels[chat.session_db_id.as_ref().unwrap()],
        "Winter bike"
    );
    assert_eq!(after.chat("c1").unwrap().room_id, chat.room_id);
    assert_eq!(after.chat("c1").unwrap().session_db_id, chat.session_db_id);
}

#[tokio::test]
async fn confirmed_rename_requires_the_manager_exact_title_and_live_request_once() {
    let h = harness("12").await;
    h.setup().await;
    h.lobby("chat new Bike repair").await;
    h.lobby("chat new Sibling").await;
    let before = h.state().await;
    let chat = before.chat("c1").unwrap();
    let sibling = before.chat("c2").unwrap();
    let sid = chat.session_db_id.as_deref().unwrap();
    h.reg.0.lock().unwrap().proposals.insert(
        (sid.into(), "proposal".into()),
        ("turn".into(), "Winter bike".into()),
    );
    let confirm = async |sender, room, command| {
        h.ws.handle(Request {
            sender,
            event_id: &h.next_event(),
            room_id: room,
            origin: Origin::Managed(h.ws.index().get(room).unwrap()),
            command,
        })
        .await
        .unwrap()
    };
    let command = "chat confirm-rename proposal Winter bike";
    let outsider = "@guest:example.org";
    h.ws.remember_rename_request(outsider, &chat.room_id, sid, "turn");
    assert!(
        confirm(MANAGER, &chat.room_id, command)
            .await
            .contains("no current unconfirmed manager request")
    );
    h.ws.remember_rename_request(MANAGER, &chat.room_id, sid, "different-turn");
    assert!(
        confirm(MANAGER, &chat.room_id, command)
            .await
            .contains("no current unconfirmed manager request")
    );
    h.ws.remember_rename_request(MANAGER, &chat.room_id, sid, "turn");
    assert!(
        confirm(outsider, &chat.room_id, command)
            .await
            .contains("limited to the configured manager")
    );
    assert!(
        confirm(MANAGER, &sibling.room_id, command)
            .await
            .contains("no matching rename proposal")
    );
    assert!(
        confirm(
            MANAGER,
            &chat.room_id,
            "chat confirm-rename proposal Different title"
        )
        .await
        .contains("does not match")
    );
    assert_eq!(h.state().await, before);

    h.hs.0.lock().unwrap().fail_once.insert("name_power");
    let denied = confirm(MANAGER, &chat.room_id, command).await;
    assert!(denied.contains("injected name_power failure"), "{denied}");
    assert!(!h.hs.0.lock().unwrap().names.contains_key(&chat.room_id));
    assert_eq!(h.reg.0.lock().unwrap().labels[sid], "Bike repair");
    assert_eq!(h.state().await.chats, before.chats);

    // Retry a confirmed operation, not the proposal. Only its literal title
    // can be applied; replay must not create another operation.
    let reply = h.lobby("workspace retry op-5").await;
    assert!(
        reply.contains("room name changed, session label changed"),
        "{reply}"
    );
    let after = h.state().await;
    assert_eq!(after.chat("c1").unwrap().room_id, chat.room_id);
    assert_eq!(
        after.chat("c1").unwrap().session_db_id.as_deref(),
        Some(sid)
    );
    assert_eq!(h.hs.0.lock().unwrap().names[&chat.room_id], "Winter bike");
    assert_eq!(h.reg.0.lock().unwrap().labels[sid], "Winter bike");
    assert!(
        confirm(MANAGER, &chat.room_id, command)
            .await
            .contains("no current unconfirmed manager request")
    );
    assert_eq!(h.state().await, after);
}

#[test]
fn routing_keeps_workspace_rooms_out_of_chat_dispatch() {
    let lobby = Place::Lobby;
    let pending = Place::Chat {
        handle: "c1".into(),
        ready: false,
        session_db_id: None,
    };
    let ready = Place::Chat {
        handle: "c1".into(),
        ready: true,
        session_db_id: None,
    };
    assert_eq!(route(Some(&Place::Space), true, None), Route::Ignore);
    assert_eq!(
        route(Some(&Place::Space), true, Some("chat list")),
        Route::Ignore
    );
    assert_eq!(
        route(None, true, None),
        Route::Ignore,
        "unlisted marked room"
    );
    assert_eq!(route(None, true, Some("workspace status")), Route::Ignore);
    assert_eq!(route(Some(&lobby), true, None), Route::Notice(LOBBY_ONLY));
    assert_eq!(
        route(Some(&lobby), true, Some("info")),
        Route::Notice(LOBBY_ONLY)
    );
    assert_eq!(
        route(Some(&lobby), true, Some("chat new X")),
        Route::Workspace
    );
    assert_eq!(route(Some(&pending), true, None), Route::Notice(NOT_READY));
    assert_eq!(
        route(Some(&pending), true, Some("model x")),
        Route::Notice(NOT_READY)
    );
    assert_eq!(route(Some(&ready), true, None), Route::Normal);
    assert_eq!(route(Some(&ready), true, Some("info")), Route::Normal);
    assert_eq!(
        route(Some(&ready), true, Some("attach s")),
        Route::Notice(FIXED_BINDING)
    );
    assert_eq!(
        route(Some(&ready), true, Some("detach")),
        Route::Notice(FIXED_BINDING)
    );
    assert_eq!(
        route(Some(&ready), true, Some("rename")),
        Route::Notice(LITERAL_RENAME)
    );
    assert_eq!(
        route(Some(&ready), true, Some("chat rename Y")),
        Route::Workspace
    );
    assert_eq!(route(None, false, None), Route::Normal);
    assert_eq!(route(None, false, Some("attach s")), Route::Normal);
    assert_eq!(
        route(None, false, Some("workspace setup")),
        Route::Workspace
    );
}

#[test]
fn created_rooms_are_private_encrypted_and_invite_nobody() {
    let spec = |role, version: &str| RoomSpec {
        role,
        name: "Bike".into(),
        topic: None,
        room_version: version.into(),
        manager: MANAGER.into(),
        marker: Marker {
            workspace: "ws".into(),
            operation: "op-2".into(),
            role,
        },
    };
    let state_of = |req: &matrix_sdk::ruma::api::client::room::create_room::v3::Request| {
        req.initial_state
            .iter()
            .map(|raw| serde_json::from_str::<serde_json::Value>(raw.json().get()).unwrap())
            .map(|v| {
                (
                    v["type"].as_str().unwrap().to_string(),
                    v["content"].clone(),
                )
            })
            .collect::<HashMap<_, _>>()
    };
    for (role, version) in [(Role::Chat, "12"), (Role::Lobby, "11"), (Role::Space, "12")] {
        let req = live::create_request(&spec(role, version), BOT).unwrap();
        assert!(req.invite.is_empty(), "invitations are a later step");
        assert!(!req.is_direct);
        assert_eq!(
            req.visibility,
            matrix_sdk::ruma::api::client::room::Visibility::Private
        );
        assert_eq!(req.room_version.as_ref().unwrap().as_str(), version);
        let state = state_of(&req);
        assert_eq!(state["m.room.join_rules"]["join_rule"], "invite");
        assert_eq!(
            state["m.room.history_visibility"]["history_visibility"],
            "joined"
        );
        assert_eq!(state["m.room.guest_access"]["guest_access"], "forbidden");
        assert_eq!(state[MARKER_TYPE]["operation"], "op-2");
        assert_eq!(state[MARKER_TYPE]["role"], role.as_str());
        assert_eq!(
            state.contains_key("m.room.encryption"),
            role != Role::Space,
            "{role:?}"
        );
        let power: serde_json::Value = serde_json::from_str(
            req.power_level_content_override
                .as_ref()
                .unwrap()
                .json()
                .get(),
        )
        .unwrap();
        assert_eq!(power["users"][MANAGER], 100);
        assert_eq!(
            power["users"].get(BOT).is_some(),
            version == "11",
            "v12 creators must not be listed"
        );
        let creation = req
            .creation_content
            .as_ref()
            .map(|raw| serde_json::from_str::<serde_json::Value>(raw.json().get()).unwrap());
        assert_eq!(
            creation.unwrap()["type"],
            if role == Role::Space {
                serde_json::json!("m.space")
            } else {
                serde_json::Value::Null
            }
        );
    }
}

#[test]
fn workspace_is_marked_before_initial_state_or_create_response() {
    for role in [Role::Space, Role::Lobby, Role::Chat] {
        let spec = RoomSpec {
            role,
            name: "Pending".into(),
            topic: None,
            room_version: "12".into(),
            manager: MANAGER.into(),
            marker: Marker {
                workspace: "ws".into(),
                operation: "op-2".into(),
                role,
            },
        };
        let request = live::create_request(&spec, BOT).unwrap();
        // Synapse can expose the creator's join before processing initial_state
        // or returning createRoom. Neither the local index nor the mutable
        // marker event exists at this boundary. Only genesis is guaranteed.
        let creation = request
            .creation_content
            .as_ref()
            .map(|raw| serde_json::from_str::<serde_json::Value>(raw.json().get()).unwrap())
            .unwrap_or_default();
        assert_eq!(
            creation[MARKER_TYPE],
            serde_json::to_value(&spec.marker).unwrap()
        );
        let early_state = [
            serde_json::json!({"type": "m.room.create", "content": creation}),
            serde_json::json!({"type": "m.room.member", "state_key": BOT,
                               "content": {"membership": "join"}}),
        ];
        assert!(early_state.iter().any(live::is_workspace_state));
        assert!(!live::is_workspace_state(&serde_json::json!({
            "type": "m.room.create", "content": {"creator": BOT}
        })));
        assert!(
            live::is_workspace_state(&serde_json::json!({
                "type": MARKER_TYPE, "content": {}
            })),
            "older mutable markers remain excluded too"
        );
    }
}
