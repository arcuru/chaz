//! Per-room join cutoff and generation-owned startup retries.
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use anyhow::Context;
use chaz_core::{
    bridge_db::BridgeDb, config::Config, instance::ConnectedInstance, server::Server,
    session::matrix_join,
};
use matrix_sdk::{
    Room, RoomState,
    ruma::{UserId, api::client::state::get_state_events::v3::Request as RoomStateRequest},
};
use tokio::{
    sync::{Mutex, Semaphore, watch},
    task::JoinSet,
    time::Instant,
};
use tracing::{error, info};

use super::{
    clear,
    history::prejoin_ids,
    owning_agent_entry,
    threads::{RoomMode, read_room_mode},
    workspace,
};

// Preserve the normal startup path for rooms that finish quickly, without
// waiting for every join cutoff before starting Matrix sync.
pub(super) const STARTUP_GRACE: Duration = Duration::from_secs(3);
const MAX_CONCURRENT_STARTUP_ROOMS: usize = 8;
const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct StartupRoom {
    ready: watch::Sender<bool>,
    attempt: StdMutex<Attempt>,
}

#[derive(Default)]
struct Attempt {
    running: bool,
    repair: Option<Repair>,
    retry_after: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Repair {
    Binding,
    Checkpoint,
}

impl std::fmt::Display for Repair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Binding => "could not resolve Matrix room binding",
            Self::Checkpoint => "could not record Matrix join checkpoint",
        })
    }
}

impl StartupRoom {
    pub(super) fn ready(&self) -> bool {
        *self.ready.borrow()
    }

    // This only admits a command to the normal join and clear cutoff checks.
    // A rejected checkpoint never grants access to the old session.
    pub(super) fn can_repair(&self, verb: Option<&str>) -> bool {
        let attempt = self.attempt.lock().unwrap();
        !attempt.running
            && matches!(
                (attempt.repair, verb),
                (Some(Repair::Binding), Some("attach" | "detach"))
                    | (Some(Repair::Checkpoint), Some("clear"))
            )
    }

    pub(super) fn after_clear(
        self: &Arc<Self>,
        jobs: &mut JoinSet<()>,
        history: Arc<JoinHistory>,
        room: Room,
    ) {
        self.attempt.lock().unwrap().retry_after = None;
        self.start(jobs, history, room);
    }

    pub(super) async fn wait_ready(&self) {
        // The sender lives with this room. A failed attempt leaves it false;
        // restored outbound bindings can attach after a later successful retry.
        let _ = self.ready.subscribe().wait_for(|ready| *ready).await;
    }

    pub(super) fn start(
        self: &Arc<Self>,
        jobs: &mut JoinSet<()>,
        history: Arc<JoinHistory>,
        room: Room,
    ) {
        let mut attempt = self.attempt.lock().unwrap();
        if self.ready()
            || attempt.running
            || attempt
                .retry_after
                .is_some_and(|when| when > Instant::now())
        {
            return;
        }
        attempt.running = true;
        attempt.repair = None;
        drop(attempt);
        while let Some(result) = jobs.try_join_next() {
            if let Err(error) = result {
                error!(%error, "Matrix startup join worker failed");
            }
        }
        let attempt = Running(self.clone());
        jobs.spawn(async move {
            // Own the attempt even if the task is cancelled before its first poll.
            let _permit = history
                .startup_slots
                .acquire()
                .await
                .expect("startup limit is never closed");
            match history.bootstrap(&room).await {
                Ok(_) if room.state() == RoomState::Joined => {
                    attempt.0.ready.send_replace(true);
                }
                Ok(_) => {}
                Err(error) => {
                    attempt.0.attempt.lock().unwrap().repair =
                        error.downcast_ref::<Repair>().copied();
                    error!(room_id = %room.room_id(), "Matrix join cutoff unavailable: {error:#}");
                }
            }
        });
    }
}

struct Running(Arc<StartupRoom>);
impl Drop for Running {
    fn drop(&mut self) {
        let mut attempt = self.0.attempt.lock().unwrap();
        attempt.running = false;
        attempt.retry_after = Some(Instant::now() + RETRY_INTERVAL);
    }
}

pub(super) type StartupRooms = Arc<HashMap<String, Arc<StartupRoom>>>;

pub(super) struct JoinHistory {
    server: Arc<Server>,
    bridge_db: BridgeDb,
    config: Arc<Config>,
    login_id: String,
    owning_agent: String,
    workspace_rooms: workspace::RoomIndex,
    startup_slots: Semaphore,
    // Independent room locks; the map lock never spans an RPC.
    rooms: StdMutex<HashMap<String, Arc<Mutex<RoomHistory>>>>,
    pub(super) clears: clear::Store,
}

#[derive(Default)]
pub(super) struct RoomHistory {
    join: Option<JoinWindow>,
    pub(super) cutoff: clear::Cutoff,
}

impl RoomHistory {
    pub(super) fn is_prejoin(&self, event_id: &str) -> bool {
        self.join
            .as_ref()
            .is_some_and(|window| window.before.contains(event_id))
    }
}

struct JoinWindow {
    join_id: String,
    before: HashSet<String>,
    published: Option<eidetica::entry::ID>,
    binding_checked: bool,
}

impl JoinHistory {
    pub(super) fn new(
        server: Arc<Server>,
        bridge_db: BridgeDb,
        config: Arc<Config>,
        login_id: String,
        owning_agent: String,
        workspace_rooms: workspace::RoomIndex,
    ) -> Self {
        let clears = clear::Store::new(&server, login_id.clone());
        Self {
            server,
            bridge_db,
            config,
            login_id,
            owning_agent,
            workspace_rooms,
            startup_slots: Semaphore::new(MAX_CONCURRENT_STARTUP_ROOMS),
            rooms: Default::default(),
            clears,
        }
    }

    /// Serialize live routing and clear with startup and rejoin bootstrap.
    pub(super) fn room(&self, id: &str) -> Arc<Mutex<RoomHistory>> {
        self.rooms
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_default()
            .clone()
    }

    pub(super) async fn bootstrap(&self, room: &Room) -> anyhow::Result<()> {
        let id = room.room_id().as_str();
        let slot = self.room(id);
        let mut state = slot.lock().await;
        let clear = self.clears.read(id).await?;
        self.bootstrap_locked(room, !clear.is_some_and(|r| r.is_pending()), &mut state)
            .await
    }

    pub(super) async fn bootstrap_locked(
        &self,
        room: &Room,
        allow_binding: bool,
        state: &mut RoomHistory,
    ) -> anyhow::Result<()> {
        let Self {
            server,
            bridge_db,
            login_id,
            owning_agent,
            workspace_rooms,
            ..
        } = self;
        // Workspace rooms never get a bootstrapped session: the Space and Lobby
        // have none, and each chat's session is provisioned by its operation.
        if room.state() != RoomState::Joined
            || workspace_rooms.get(room.room_id().as_str()).is_some()
        {
            state.join = None;
            return Ok(());
        }
        let room_id = room.room_id().as_str();
        let user_id = room.own_user_id();
        tokio::time::timeout(JOIN_TIMEOUT, async {
            let Some(join_id) = current_join(room, user_id).await? else {
                state.join = None;
                return Ok(());
            };
            if state
                .join
                .as_ref()
                .is_none_or(|window| window.join_id != join_id)
            {
                let before = prejoin_ids(room, &join_id).await?;
                confirm_join(room, user_id, &join_id).await?;
                state.join = Some(JoinWindow {
                    join_id,
                    before,
                    published: None,
                    binding_checked: false,
                });
            }
            let window = state.join.as_mut().expect("join window established");
            // Clear or explicit binding repair can run without creating a
            // session first, but delayed events still face the join cutoff.
            if !allow_binding || window.binding_checked {
                return Ok(());
            }
            // Threaded rooms deliberately have no room-wide session.
            if read_room_mode(bridge_db, login_id, room_id).await? != RoomMode::ThreadedSessions {
                let agent = owning_agent_entry(server, owning_agent)
                    .ok_or_else(|| anyhow::anyhow!("owning agent {owning_agent} not hosted"))?;
                // Publish once to refresh sync and wake the daemon. On a
                // checkpoint retry, re-resolve the actual exposed binding
                // without appending an identical registry row each time.
                let registry = server.registry();
                let retry = if let Some(id) = &window.published {
                    registry
                        .find_channel_session(&agent, login_id, "matrix", login_id, room_id)
                        .await
                        .context(Repair::Binding)?
                        .filter(|(_, db)| db.root_id() == id)
                } else {
                    None
                };
                let db = match retry {
                    Some((_, db)) => db,
                    None => {
                        let (_, db) = registry
                            .get_or_create_conversational_channel_session(
                                &agent, login_id, "matrix", login_id, room_id,
                            )
                            .await
                            .context(Repair::Binding)?;
                        window.published = Some(db.root_id().clone());
                        db
                    }
                };
                let (_connection, db) = self.checkpoint_db(db).await?;
                confirm_join(room, user_id, &window.join_id).await?;
                matrix_join::record(&db, room_id, &window.join_id)
                    .await
                    .context(Repair::Checkpoint)?;
            }
            window.binding_checked = true;
            info!(room_id, "Matrix join cutoff ready");
            Ok(())
        })
        .await
        .context("timed out establishing the Matrix join cutoff")?
    }

    // Keep startup IO off the live service connection. Opening checkpoint
    // metadata never loads the session transcript.
    async fn checkpoint_db(
        &self,
        db: eidetica::Database,
    ) -> anyhow::Result<(Option<ConnectedInstance>, eidetica::Database)> {
        if db.instance()?.remote_connection().is_some() {
            let connection = chaz_core::instance::connect(&self.config).await?;
            let auth = db
                .auth_identity()
                .context("Matrix session has no signing identity")?;
            let opened = match auth.hint().pubkey.as_ref() {
                Some(key) => {
                    connection
                        .user
                        .open_database_with_key(db.root_id(), key)
                        .await?
                }
                None => connection.user.open_database(db.root_id()).await?,
            };
            anyhow::ensure!(
                opened.auth_identity() == Some(auth),
                "Matrix session signing identity changed"
            );
            Ok((Some(connection), opened))
        } else {
            Ok((None, db))
        }
    }
}

async fn current_join(room: &Room, user_id: &UserId) -> anyhow::Result<Option<String>> {
    let client = room.client();
    // The SDK's local state cache can lack our own member event after a
    // restored login. Read current state from the homeserver instead.
    let state = client
        .send(RoomStateRequest::new(room.room_id().to_owned()))
        .await?;
    // A room created by a workspace operation the record does not list (an
    // uncertain or cancelled create) is excluded too, by its marker state.
    let state_events = state
        .room_state
        .iter()
        .map(|raw| serde_json::from_str::<serde_json::Value>(raw.json().get()))
        .collect::<Result<Vec<_>, _>>()?;
    if state_events.iter().any(workspace::live::is_workspace_state) {
        return Ok(None);
    }
    let join_id = state
        .room_state
        .iter()
        .find(|raw| {
            raw.get_field::<String>("state_key")
                .ok()
                .flatten()
                .as_deref()
                == Some(user_id.as_str())
                && raw.get_field::<String>("type").ok().flatten().as_deref()
                    == Some("m.room.member")
        })
        .ok_or_else(|| anyhow::anyhow!("own membership state missing"))?;
    anyhow::ensure!(
        join_id
            .get_field::<serde_json::Value>("content")?
            .and_then(|content| content.get("membership")?.as_str().map(str::to_owned))
            .as_deref()
            == Some("join"),
        "own membership state is not a joined event"
    );
    Ok(Some(
        join_id
            .get_field::<String>("event_id")?
            .context("join event has no ID")?,
    ))
}

async fn confirm_join(room: &Room, user_id: &UserId, expected: &str) -> anyhow::Result<()> {
    // Sync can observe a leave or rejoin while a cold startup job is fetching.
    // Never publish the older cutoff as ready for that new membership.
    anyhow::ensure!(
        room.state() == RoomState::Joined
            && current_join(room, user_id).await?.as_deref() == Some(expected),
        "Matrix membership changed while establishing the join cutoff"
    );
    Ok(())
}
