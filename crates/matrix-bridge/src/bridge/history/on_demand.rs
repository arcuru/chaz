//! Bounded fixed-room history reads. Keep the credential and cursor tokens
//! here; the shared carrier accepts only a screened page and signed window.

use super::{Room, history_body, is_clear_marker, read_batch};
use anyhow::{Context as _, Result, ensure};
use chaz_core::session::{
    fixed_call::{Answer, FixedCall},
    matrix_join::Checkpoint,
};
use eidetica::entry::ID;
use matrix_sdk::{
    RoomState,
    room::Messages,
    ruma::events::{
        SyncStateEvent,
        room::{
            member::{MembershipState, RoomMemberEventContent},
            message::{MessageType, RoomMessageEventContent},
        },
    },
};
use matrix_sdk_base::deserialized_responses::SyncOrStrippedState;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Mutex as LocalMutex,
    time::Duration,
};
use tokio::sync::{Mutex, Notify};

const DEFAULT_LIMIT: u32 = 8;
const MAX_LIMIT: u32 = 12;
const HEAD_LIMIT: u32 = 100;
const RECENT_CURSORS: usize = 16;
const ROW_BYTES: usize = 1200;
const REPLY_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    limit: Option<u32>,
    cursor: Option<String>,
    query: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Page {
    Complete {
        messages: Vec<Message>,
    },
    Truncated {
        messages: Vec<Message>,
        cursor: String,
    },
    Unavailable {
        reason: &'static str,
    },
}

#[derive(Debug, Serialize)]
struct Message {
    event_id: String,
    sender: String,
    body: String,
    matched: bool,
    clipped: bool,
}

#[derive(Clone)]
struct Position {
    token: String,
    head: String,
    join: String,
    previous_join: Option<String>,
    cut: u64,
}

struct Window {
    join: String,
    previous_join: Option<String>,
    cut: u64,
    /// No history or cursor was released when an intervening clear closed the window.
    anchor: Option<String>,
}

/// One instance per authorized session, resource, and operator binding. An
/// untrusted caller can only echo a cursor from this instance; raw tokens and
/// position metadata are never responses. Restart invalidates the cursor.
struct Reader {
    room: Room,
    cursors: VecDeque<(String, Position)>,
    /// Ephemeral on purpose: a reopened journal is not evidence that the
    /// original Matrix membership and clear interval can still be checked.
    candidate: Option<(ID, Window)>,
}

#[derive(Default)]
struct LocalWindow {
    observed: u64,
    signed: u64,
    failed: bool,
}

impl LocalWindow {
    fn current(&self) -> Option<u64> {
        (!self.failed && self.observed == self.signed).then_some(self.signed)
    }
}

pub(crate) struct Service {
    endpoint: FixedCall,
    journal: PathBuf,
    login: matrix_sdk::ruma::OwnedUserId,
    room: matrix_sdk::ruma::OwnedRoomId,
    invalidate_lock: Mutex<()>,
    window: LocalMutex<LocalWindow>,
    window_changed: Notify,
}

impl Service {
    pub(crate) fn new(endpoint: FixedCall, journal: PathBuf, login: &str) -> Result<Self> {
        let resource = endpoint
            .matrix_history_resource()
            .context("not a Matrix history binding")?;
        ensure!(
            login == resource.login && journal.is_absolute(),
            "history needs the pinned login and absolute original journal path"
        );
        let room = matrix_sdk::ruma::RoomId::parse(&resource.channel)?;
        let login = matrix_sdk::ruma::UserId::parse(login)?;
        Ok(Self {
            endpoint,
            journal,
            login,
            room,
            invalidate_lock: Mutex::new(()),
            window: LocalMutex::default(),
            window_changed: Notify::new(),
        })
    }

    pub(crate) fn matches(&self, room: &Room) -> bool {
        room.room_id() == self.room && room.own_user_id() == self.login
    }

    /// Keep the close independent of reader/network completion. A concurrent
    /// page prepared at the old cut can never be adopted at the new cut.
    pub(crate) async fn invalidate(&self) {
        // Observe the close before waiting on Eidetica. A failed or pending
        // signed close must not leave a bridge-local cursor usable.
        self.window.lock().unwrap().observed += 1;
        let _guard = self.invalidate_lock.lock().await;
        let observed = {
            let window = self.window.lock().unwrap();
            if window.failed || window.current().is_some() {
                return;
            }
            window.observed
        };
        match self.endpoint.invalidate_matrix_history_window().await {
            Ok(()) => self.window.lock().unwrap().signed = observed,
            Err(error) => {
                self.window.lock().unwrap().failed = true;
                tracing::warn!(%error, "Matrix history unavailable: cannot publish window close");
            }
        }
        // The native on-write callback can run before `signed` is updated.
        self.window_changed.notify_one();
    }

    pub(crate) async fn run(&self, client: matrix_sdk::Client) {
        if client.user_id() != Some(self.login.as_ref()) {
            tracing::warn!(
                "Matrix history unavailable: authenticated account does not match the binding"
            );
            return;
        }
        // A process restart loses cursor and membership witnesses. No
        // saved reply from the previous bridge generation is still fresh.
        self.invalidate().await;
        let (_callback, mut wake) = match self.endpoint.matrix_history_wakes().await {
            Ok(watch) => watch,
            Err(error) => {
                tracing::warn!(%error, "Matrix history unavailable: cannot watch fixed binding");
                return;
            }
        };
        let mut reader = None;
        while !self.window.lock().unwrap().failed {
            wake.borrow_and_update();
            if let Some(room) = client.get_room(&self.room) {
                let reader = reader.get_or_insert_with(|| Mutex::new(Reader::for_room(room)));
                let result =
                    Reader::reconcile(reader, &self.endpoint, &self.journal, &self.window).await;
                if let Err(error) = result {
                    // No fallback to another account or journal generation.
                    // The requester owns its timeout.
                    tracing::warn!(%error, "Matrix history unavailable: bridge reconciliation held");
                    break;
                }
            }
            tokio::select! {
                changed = wake.changed() => if changed.is_err() { break; },
                _ = self.window_changed.notified() => {},
            }
        }
    }
}

impl Reader {
    fn for_room(room: Room) -> Self {
        Self {
            room,
            cursors: VecDeque::new(),
            candidate: None,
        }
    }

    #[cfg(test)]
    async fn query(&mut self, query: Query) -> Page {
        self.fetch(query, 0, None).await.0
    }

    async fn reconcile(
        reader: &Mutex<Self>,
        endpoint: &FixedCall,
        journal: &Path,
        local: &LocalMutex<LocalWindow>,
    ) -> Result<Option<Answer>> {
        let resource = endpoint
            .matrix_history_resource()
            .context("not a Matrix history binding")?;
        {
            let reader = reader.lock().await;
            ensure!(
                resource.login == reader.room.own_user_id().as_str()
                    && resource.channel == reader.room.room_id().as_str(),
                "Matrix history reader does not own the pinned login and room"
            );
        }
        let Some(cut) = local.lock().unwrap().current() else {
            return Ok(None);
        };
        let current = || local.lock().unwrap().current() == Some(cut);
        endpoint
            .fulfill_matrix_history(
                journal,
                |id, args| async move {
                    let mut reader = reader.lock().await;
                    reader.candidate = None;
                    if !current() {
                        return Answer::Unavailable;
                    }
                    let Ok(query) = serde_json::from_str(&args) else {
                        tracing::warn!("Matrix history unavailable: invalid query");
                        return Answer::Unavailable;
                    };
                    let (page, window) = reader.fetch(query, cut, Some(endpoint)).await;
                    let (Some(window), Ok(output)) = (window, serde_json::to_string(&page)) else {
                        return Answer::Unavailable;
                    };
                    reader.candidate = Some((id, window));
                    Answer::Reply(output)
                },
                |id| async move {
                    let reader = reader.lock().await;
                    let Some((candidate, window)) = &reader.candidate else {
                        return false;
                    };
                    *candidate == id
                        && window.cut == cut
                        && current()
                        && reader.check_window(window).await.unwrap_or(false)
                        && endpoint
                            .matrix_history_join_checkpoint()
                            .await
                            .is_ok_and(|checkpoint| {
                                checkpoint.previous_before(&window.join)
                                    == window.previous_join.as_deref()
                            })
                },
                current,
            )
            .await
    }

    async fn check_window(&self, window: &Window) -> Result<bool> {
        if current_join(&self.room).await? != window.join {
            return Ok(false);
        }
        if let Some(anchor) = &window.anchor
            && self
                .check_head(
                    anchor,
                    self.room.own_user_id().as_str(),
                    window.previous_join.as_deref(),
                )
                .await?
                .is_none()
        {
            return Ok(false);
        }
        Ok(current_join(&self.room).await? == window.join)
    }

    async fn fetch(
        &mut self,
        query: Query,
        cut: u64,
        endpoint: Option<&FixedCall>,
    ) -> (Page, Option<Window>) {
        match tokio::time::timeout(Duration::from_secs(20), async {
            let checkpoint = match endpoint {
                Some(endpoint) => endpoint.matrix_history_join_checkpoint().await?,
                None => Checkpoint::default(),
            };
            self.read(query, cut, &checkpoint).await
        })
        .await
        {
            Ok(Ok((page, window))) => (page, Some(window)),
            failure => {
                let reason = if failure.is_err() {
                    "History fetch timed out"
                } else {
                    "History or cursor could not be verified"
                };
                // Avoid logging server errors with raw pagination tokens or body text.
                tracing::warn!(reason, "Matrix history unavailable");
                (Page::Unavailable { reason }, None)
            }
        }
    }

    async fn read(
        &mut self,
        query: Query,
        cut: u64,
        checkpoint: &Checkpoint,
    ) -> Result<(Page, Window)> {
        let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
        ensure!((1..=MAX_LIMIT).contains(&limit), "bad event limit");
        ensure!(
            query
                .query
                .as_ref()
                .is_none_or(|q| !q.trim().is_empty() && q.len() <= 256),
            "bad query"
        );
        let position = query
            .cursor
            .as_ref()
            .map(|raw| {
                self.cursors
                    .iter()
                    .find(|(id, pos)| id == raw && pos.cut == cut)
                    .map(|(_, pos)| pos.clone())
                    .context("unknown cursor")
            })
            .transpose()?;
        let bot = self.room.own_user_id().to_owned();
        let join = current_join(&self.room).await?;
        let previous_join = checkpoint.previous_before(&join).map(str::to_owned);
        let mut head = None;
        let token = if let Some(pos) = &position {
            ensure!(
                pos.join == join && pos.previous_join == previous_join,
                "changed membership interval"
            );
            head = self
                .check_head(&pos.head, bot.as_str(), previous_join.as_deref())
                .await?;
            if head.is_none() {
                return Ok((
                    Page::Complete {
                        messages: Vec::new(),
                    },
                    Window {
                        join,
                        previous_join,
                        cut,
                        anchor: None,
                    },
                ));
            }
            Some(pos.token.as_str())
        } else {
            None
        };
        let batch = read_batch(&self.room, token, limit).await?;
        ensure_count(&batch, limit)?;
        let mut messages = Vec::new();
        let mut boundary = false;
        for event in &batch.chunk {
            let id = event.event_id().context("missing event ID")?;
            head.get_or_insert_with(|| id.to_string());
            if previous_join.as_deref() == Some(id.as_str()) {
                boundary = true;
                break;
            }
            match classify(event.raw().json().get(), bot.as_str())? {
                Event::Boundary => {
                    boundary = true;
                    break;
                }
                Event::Other => (),
                Event::Text(body) => {
                    let sender = event.sender().context("missing sender")?.to_string();
                    messages.push(message(
                        id.to_string(),
                        sender,
                        body,
                        query.query.as_deref(),
                    )?);
                }
            }
        }
        let head = head.context("no visible history")?;
        // Check again after fetching: a clear or leave can arrive while the
        // requested older page is still in flight. An unexplained gap holds.
        let latest = self
            .check_head(&head, bot.as_str(), previous_join.as_deref())
            .await?;
        ensure!(
            current_join(&self.room).await? == join,
            "changed membership interval"
        );
        let Some(latest) = latest else {
            return Ok((
                Page::Complete {
                    messages: Vec::new(),
                },
                Window {
                    join,
                    previous_join,
                    cut,
                    anchor: None,
                },
            ));
        };
        messages.reverse();
        if query.query.is_some() && !messages.iter().any(|m| m.matched) {
            messages.clear();
        }
        let page = if boundary {
            Page::Complete { messages }
        } else {
            // Empty or terminal server output can be withholding. Only a
            // visible boundary is proof of complete history.
            let end = batch.end.context("no visible boundary at exhaustion")?;
            ensure!(
                !batch.chunk.is_empty() && end != batch.start && token != Some(end.as_str()),
                "history pagination did not advance"
            );
            if limit == MAX_LIMIT {
                tracing::warn!(limit, "Matrix history query hit the per-call ceiling");
            }
            let mut bytes = [0u8; 16];
            getrandom::fill(&mut bytes)
                .map_err(|_| anyhow::anyhow!("cursor randomness unavailable"))?;
            let cursor = u128::from_ne_bytes(bytes).to_string();
            let page = Page::Truncated {
                messages,
                cursor: cursor.clone(),
            };
            ensure!(
                serde_json::to_vec(&page)?.len() <= REPLY_BYTES,
                "oversized history result"
            );
            if self.cursors.len() >= RECENT_CURSORS {
                self.cursors.pop_front();
            }
            self.cursors.push_back((
                cursor,
                Position {
                    token: end,
                    head: latest.clone(),
                    join: join.clone(),
                    previous_join: previous_join.clone(),
                    cut,
                },
            ));
            page
        };
        Ok((
            page,
            Window {
                join,
                previous_join,
                cut,
                anchor: Some(latest),
            },
        ))
    }

    // Returns the new head anchor (refresh it at each call), or None if an
    // intervening visible boundary has closed the cursor's window.
    async fn check_head(
        &self,
        anchor: &str,
        bot: &str,
        previous_join: Option<&str>,
    ) -> Result<Option<String>> {
        let batch = read_batch(&self.room, None, HEAD_LIMIT).await?;
        ensure_count(&batch, HEAD_LIMIT)?;
        let mut head = None;
        for event in &batch.chunk {
            let id = event.event_id().context("missing head event ID")?;
            head.get_or_insert_with(|| id.to_string());
            let kind = if previous_join == Some(id.as_str()) {
                Event::Boundary
            } else {
                classify(event.raw().json().get(), bot)?
            };
            if id.as_str() == anchor {
                // The first page may itself have started at a visible boundary.
                return Ok(head);
            }
            if matches!(kind, Event::Boundary) {
                return Ok(None);
            }
        }
        anyhow::bail!("cursor anchor not found in the bounded visible head")
    }
}

async fn current_join(room: &Room) -> Result<String> {
    ensure!(room.state() == RoomState::Joined, "not joined");
    let event = room
        .get_state_event_static_for_key::<RoomMemberEventContent, _>(room.own_user_id())
        .await?
        .context("missing own membership")?
        .deserialize()?;
    match event {
        SyncOrStrippedState::Sync(SyncStateEvent::Original(event))
            if event.content.membership == MembershipState::Join =>
        {
            Ok(event.event_id.to_string())
        }
        _ => anyhow::bail!("unverifiable join event"),
    }
}

fn ensure_count(batch: &Messages, limit: u32) -> Result<()> {
    ensure!(
        batch.chunk.len() <= limit as usize,
        "server exceeded event limit"
    );
    Ok(())
}

enum Event {
    Boundary,
    Other,
    Text(String),
}

fn classify(raw: &str, bot: &str) -> Result<Event> {
    let event: serde_json::Value = serde_json::from_str(raw)?;
    match event["type"].as_str().context("missing event type")? {
        "m.room.create" => Ok(Event::Boundary),
        "m.room.member" if event["state_key"] == bot => {
            let member = event["content"]["membership"]
                .as_str()
                .context("withheld membership")?;
            Ok(if member == "leave" || member == "ban" {
                Event::Boundary
            } else {
                Event::Other
            })
        }
        "m.room.encrypted" => anyhow::bail!("encrypted history not readable"),
        "m.room.message" => {
            // A missing body could hide a clear marker; don't move past it.
            let msg: RoomMessageEventContent = serde_json::from_value(event["content"].clone())?;
            match &msg.msgtype {
                MessageType::Text(text) if is_clear_marker(&msg, &text.body) => Ok(Event::Boundary),
                MessageType::Text(text) => {
                    Ok(history_body(&text.body)
                        .map_or(Event::Other, |body| Event::Text(body.into())))
                }
                _ => Ok(Event::Other),
            }
        }
        _ => Ok(Event::Other),
    }
}

fn message(event_id: String, sender: String, body: String, query: Option<&str>) -> Result<Message> {
    let match_at = query.and_then(|q| body.find(q));
    let mut row = Message {
        event_id,
        sender,
        body,
        matched: match_at.is_some(),
        clipped: false,
    };
    // Fail closed before writing a reply into the shared carrier. Scan full
    // text before clipping; a synthetic secret must never reach the journal.
    let scanner = chaz_core::security::LeakDetector::new(chaz_core::security::LeakPolicy::Block);
    scanner.scan(&row.body).map_err(anyhow::Error::msg)?;
    if serde_json::to_vec(&row)?.len() > ROW_BYTES {
        let center = match_at.unwrap_or(0);
        let start = row.body.floor_char_boundary(center.saturating_sub(40));
        let end = row
            .body
            .floor_char_boundary((start + 800).min(row.body.len()));
        row.body = row.body[start..end].to_owned();
        row.clipped = true;
        while serde_json::to_vec(&row)?.len() > ROW_BYTES && !row.body.is_empty() {
            row.body
                .truncate(row.body.floor_char_boundary(row.body.len() / 2));
        }
        ensure!(
            serde_json::to_vec(&row)?.len() <= ROW_BYTES,
            "oversized message metadata"
        );
    }
    Ok(row)
}

#[cfg(test)]
mod tests;
