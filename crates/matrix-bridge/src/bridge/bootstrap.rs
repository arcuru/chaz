//! Per-room join cutoff and generation-owned startup/history retries.
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use anyhow::Context;
use chaz_core::{
    bridge_db::BridgeDb, config::Config, instance::ConnectedInstance, server::Server,
    session::Session, types::ConversationId,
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
use tracing::error;

use super::{
    clear,
    history::read_room_history,
    owning_agent_entry,
    threads::{RoomMode, read_room_mode},
    workspace,
};

// Preserve the normal startup path for rooms that finish quickly, without
// waiting for all room histories before starting Matrix sync.
pub(super) const STARTUP_GRACE: Duration = Duration::from_secs(3);
const MAX_CONCURRENT_STARTUP_ROOMS: usize = 8;
const HISTORY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct StartupRoom {
    ready: watch::Sender<bool>,
    attempt: StdMutex<Attempt>,
}

#[derive(Default)]
struct Attempt {
    running: bool,
    binding_unavailable: bool,
    retry_after: Option<Instant>,
}

impl StartupRoom {
    pub(super) fn ready(&self) -> bool {
        *self.ready.borrow()
    }

    pub(super) fn can_repair_binding(&self) -> bool {
        let attempt = self.attempt.lock().unwrap();
        !attempt.running && attempt.binding_unavailable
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
        attempt.binding_unavailable = false;
        drop(attempt);
        while let Some(result) = jobs.try_join_next() {
            if let Err(error) = result {
                error!(%error, "Matrix startup history worker failed");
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
            match history.backfill(&room, true).await {
                Ok(_) if room.state() == RoomState::Joined => {
                    attempt.0.ready.send_replace(true);
                }
                Ok(_) => {}
                Err(error) => {
                    attempt.0.attempt.lock().unwrap().binding_unavailable =
                        error.is::<ResolveBinding>();
                    error!(room_id = %room.room_id(), "Join history backfill failed: {error:#}");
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
    backfilled: Option<BackfilledRoom>,
    pub(super) cutoff: clear::Cutoff,
}

#[derive(Debug)]
struct ResolveBinding;

impl std::fmt::Display for ResolveBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("could not resolve Matrix room binding")
    }
}

struct BackfilledRoom {
    join_id: String,
    prejoin_ids: HashSet<String>,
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

    /// Serialize live routing and clear with any startup/rejoin import.
    pub(super) fn room(&self, id: &str) -> Arc<Mutex<RoomHistory>> {
        self.rooms
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_default()
            .clone()
    }

    /// Bootstrap a joined room before routing live events. Retry failures without
    /// caching a join cutoff until the whole history boundary has succeeded.
    pub(super) async fn backfill(
        &self,
        room: &Room,
        import: bool,
    ) -> anyhow::Result<HashSet<String>> {
        let id = room.room_id().as_str();
        let slot = self.room(id);
        let mut state = slot.lock().await;
        let clear = self.clears.read(id).await?;
        self.backfill_locked(room, import, clear.as_ref(), &mut state)
            .await
    }

    pub(super) async fn backfill_locked(
        &self,
        room: &Room,
        import: bool,
        clear: Option<&clear::Record>,
        state: &mut RoomHistory,
    ) -> anyhow::Result<HashSet<String>> {
        let Self {
            server,
            bridge_db,
            login_id,
            owning_agent,
            workspace_rooms,
            ..
        } = self;
        if room.state() != RoomState::Joined {
            return Ok(HashSet::new());
        }
        // Workspace rooms never get a bootstrapped session: the Space and Lobby
        // have none, and each chat's session is provisioned by its operation.
        if workspace_rooms.get(room.room_id().as_str()).is_some() {
            return Ok(HashSet::new());
        }
        let room_id = room.room_id().to_string();
        let done = &mut state.backfilled;
        let agent = owning_agent_entry(server, owning_agent)
            .ok_or_else(|| anyhow::anyhow!("owning agent {owning_agent} not hosted"))?;
        let client = room.client();
        let user_id = client
            .user_id()
            .ok_or_else(|| anyhow::anyhow!("not logged in"))?;
        let Some(join_id) = current_join(room, user_id).await? else {
            return Ok(HashSet::new());
        };
        if let Some(value) = done.as_ref().filter(|value| value.join_id == join_id) {
            return Ok(value.prejoin_ids.clone());
        }
        // Binding recovery must remain reachable when ordinary routing is
        // ambiguous, without creating a session just to run attach/detach. Still
        // apply the join cutoff so delayed historical commands cannot mutate it.
        if !import || clear.is_some_and(clear::Record::is_pending) {
            let (_, prejoin_ids) =
                read_room_history(room, &join_id, None, user_id.as_str(), login_id, false).await?;
            confirm_join(room, user_id, &join_id).await?;
            return Ok(prejoin_ids);
        }
        // A `threaded-sessions` room deliberately has no room-wide session: each
        // thread's session starts from its own root. Keep the join cutoff (delayed
        // pre-join events must not open threads or run commands), but do not
        // create or import into a room-wide session the mode detached.
        if read_room_mode(bridge_db, login_id, &room_id).await? == RoomMode::ThreadedSessions {
            let (_history, prejoin_ids) =
                read_room_history(room, &join_id, None, user_id.as_str(), login_id, false).await?;
            confirm_join(room, user_id, &join_id).await?;
            *done = Some(BackfilledRoom {
                join_id,
                prejoin_ids: prejoin_ids.clone(),
            });
            return Ok(prejoin_ids);
        }
        // The session is published with no newly imported entries. A transaction
        // below makes the history, consumed baseline and join checkpoint visible
        // together, even if this is a rejoin after a previous run.
        let (conv, db) = server
            .registry()
            .get_or_create_conversational_channel_session(
                &agent, login_id, "matrix", login_id, &room_id,
            )
            .await
            .context(ResolveBinding)?;
        // On a cache miss the service SDK can fetch the entire transcript in a
        // single response. A withheld response can strand the whole FIFO, not
        // just this future. Keep this read (and the ensuing import) off the
        // generation's live routing connection. Direct owners reuse their DB.
        let (_connection, mut session, previous) =
            tokio::time::timeout(HISTORY_READ_TIMEOUT, self.open_history(conv, db, &room_id))
                .await
                .context("timed out opening Matrix join history")??;
        // Reconstruct the cutoff even after restart: the checkpoint alone cannot
        // distinguish a delayed pre-join command or a message before !chaz clear.
        let already_imported = previous.as_deref() == Some(join_id.as_str());
        let (mut history, prejoin_ids) = read_room_history(
            room,
            &join_id,
            if already_imported {
                None
            } else {
                previous.as_deref()
            },
            user_id.as_str(),
            login_id,
            clear.is_none(),
        )
        .await?;
        if !already_imported && let Some(record) = clear {
            // A restart can find the current join before the clear event. A
            // rejoin after clear can import only the now-proven newer entries.
            if state.cutoff.allows(room, record, &join_id).await? {
                history.retain(|entry| {
                    entry
                        .routing
                        .as_ref()
                        .and_then(|r| r.source.as_ref())
                        .and_then(|source| source.message_id.as_deref())
                        .is_some_and(|id| state.cutoff.includes(id))
                });
            } else {
                history.clear();
            }
        }
        confirm_join(room, user_id, &join_id).await?;
        if !already_imported {
            session.backfill(history, (&room_id, &join_id)).await?;
        }
        *done = Some(BackfilledRoom {
            join_id,
            prejoin_ids: prejoin_ids.clone(),
        });
        Ok(prejoin_ids)
    }

    async fn open_history(
        &self,
        conv: ConversationId,
        db: eidetica::Database,
        room_id: &str,
    ) -> anyhow::Result<(Option<ConnectedInstance>, Session, Option<String>)> {
        let isolated = if db.instance()?.remote_connection().is_some() {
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
            Some((connection, opened))
        } else {
            None
        };
        let (connection, db) = match isolated {
            Some((connection, opened)) => (Some(connection), opened),
            None => (None, db),
        };
        let session = Session::try_new(conv, db).await?;
        let previous = session.last_backfilled_join(room_id).await?;
        Ok((connection, session, previous))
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
    // Sync can observe a leave or rejoin while a cold startup job is paging.
    // Never publish the older cutoff as ready for that new membership.
    anyhow::ensure!(
        room.state() == RoomState::Joined
            && current_join(room, user_id).await?.as_deref() == Some(expected),
        "Matrix membership changed during join history backfill"
    );
    Ok(())
}
