//! A room-local reset, with a durable replay boundary and a retryable binding change.
use std::{collections::HashSet, sync::Arc, time::Duration};

use anyhow::{Context, ensure};
use chaz_core::{bridge_db::BridgeDb, server::Server};
use eidetica::Database;
use matrix_sdk::{
    Room,
    ruma::{
        EventId, OwnedEventId,
        api::client::{context::get_context, message::get_message_events},
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    AttachedChannels, LiveWorkspace, PendingApprovals, RoomTarget, attach_once,
    detach_room_binding, finish_detached_route, owning_agent_entry,
};

#[derive(Deserialize, Serialize)]
pub(super) struct Record {
    pub event_id: OwnedEventId,
    after: String,
    pending: Option<Pending>,
}

#[derive(Deserialize, Serialize)]
struct Pending {
    agent_id: String,
    managed: bool,
    old_session: Option<String>,
}

impl Record {
    pub(super) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

/// Kept on the bridge peer, not in a shared session or on the Matrix timeline.
pub(super) struct Store {
    local: BridgeDb,
    login: String,
}

impl Store {
    pub(super) fn new(server: &Server, login: String) -> Self {
        Self {
            local: BridgeDb::from_database(server.registry().chaz_peer().clone()),
            login,
        }
    }

    fn key(&self, room: &str) -> String {
        format!("matrix-clear-{}", digest((&self.login, room)))
    }

    pub(super) async fn read(&self, room: &str) -> anyhow::Result<Option<Record>> {
        self.local
            .get_setting(&self.key(room))
            .await?
            .map(|json| serde_json::from_str(&json).context("invalid Matrix clear record"))
            .transpose()
    }

    async fn write(&self, room: &str, record: &Record) -> anyhow::Result<()> {
        self.local
            .set_setting(&self.key(room), &serde_json::to_string(record)?)
            .await
    }
}

fn digest(coordinates: impl Serialize) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&coordinates).expect("string coordinates"))
    )
}

/// Cache positive proofs of timeline events after the exact clear event. Do
/// not use origin_server_ts as an ordering or replay boundary. The cursor is
/// disposable; on restart it starts at the durable /context token again.
#[derive(Default)]
pub(super) struct Cutoff {
    boundary: Option<OwnedEventId>,
    cursor: String,
    after: HashSet<String>,
}

impl Cutoff {
    fn includes(&self, event_id: &str) -> bool {
        self.after.contains(event_id)
    }

    pub(super) async fn allows(
        &mut self,
        room: &Room,
        record: &Record,
        event_id: &str,
    ) -> anyhow::Result<bool> {
        if self.boundary.as_ref() != Some(&record.event_id) {
            self.boundary = Some(record.event_id.clone());
            self.cursor.clone_from(&record.after);
            self.after.clear();
        }
        if event_id == record.event_id.as_str() {
            return Ok(false);
        }
        tokio::time::timeout(Duration::from_secs(20), async {
            while !self.includes(event_id) {
                let mut request =
                    get_message_events::v3::Request::forward(room.room_id().to_owned())
                        .from(self.cursor.clone());
                request.limit = 100u32.into();
                let page = room.client().send(request).await?;
                for raw in page.chunk {
                    let id = raw
                        .get_field::<String>("event_id")?
                        .context("timeline event has no ID")?;
                    self.after.insert(id);
                }
                // Continue across empty pages that advance (e.g. hidden events).
                match page.end {
                    Some(end) if end != self.cursor => self.cursor = end,
                    _ => break,
                }
            }
            Ok(self.includes(event_id))
        })
        .await
        .context("timed out checking Matrix clear boundary")?
    }
}

pub(super) struct Clear<'a> {
    pub store: &'a Store,
    pub server: &'a Arc<Server>,
    pub owning_agent: &'a str,
    pub attached: &'a AttachedChannels,
    pub approvals: &'a PendingApprovals,
}

impl Clear<'_> {
    /// The caller holds the room lock shared with message routing and join
    /// bootstrap. Interrupted clears only resume through this command.
    pub(super) async fn run(
        &self,
        target: &RoomTarget,
        workspace: Option<&LiveWorkspace>,
        sender: &str,
        event: &EventId,
        mut record: Option<Record>,
    ) -> anyhow::Result<String> {
        let room = target.room();
        let room_id = room.room_id().as_str();
        let db = if let Some(workspace) = workspace {
            // Hold the workspace write lock across the binding change so a
            // concurrent workspace operation cannot update the old chat record.
            workspace
                .clear_chat(sender, room_id, |expected| {
                    self.replace(room, event, &mut record, Some(expected))
                })
                .await?
        } else {
            self.replace(room, event, &mut record, None).await?
        };
        attach_once(
            self.attached,
            &db,
            target.clone(),
            self.server,
            &self.store.login,
            self.owning_agent,
            self.approvals.clone(),
        )
        .await?;
        let mut completed = record.context("missing clear record after replacement")?;
        completed.pending = None;
        self.store.write(room_id, &completed).await?;
        Ok(db.root_id().to_string())
    }

    async fn replace(
        &self,
        room: &Room,
        event: &EventId,
        record: &mut Option<Record>,
        expected: Option<String>,
    ) -> anyhow::Result<Database> {
        let room_id = room.room_id().as_str();
        let login = &self.store.login;
        let registry = self.server.registry();
        let agent = owning_agent_entry(self.server, self.owning_agent)
            .context("owning agent not available")?;
        let bound = registry
            .find_channel_session(&agent, login, "matrix", login, room_id)
            .await?
            .map(|(_, db)| db);
        let bound_id = bound.as_ref().map(|db| db.root_id().to_string());
        let agent_id = agent.db_id.to_string();
        let managed = expected.is_some();
        if !record.as_ref().is_some_and(Record::is_pending) {
            if let Some(id) = expected.as_ref() {
                // Starting a clear isn't a way to repair an already missing,
                // ambiguous or non-conversational workspace binding.
                super::resolve_workspace_session(self.server, &agent, login, room_id, id).await?;
            }
            let mut request =
                get_context::v3::Request::new(room.room_id().to_owned(), event.to_owned());
            request.limit = 0u32.into();
            let context = room.client().send(request).await?;
            ensure!(
                context
                    .event
                    .and_then(|raw| raw.get_field::<String>("event_id").ok().flatten())
                    .as_deref()
                    == Some(event.as_str()),
                "Matrix did not return the clear event"
            );
            let start = Record {
                event_id: event.to_owned(),
                after: context
                    .end
                    .context("Matrix did not return a clear boundary")?,
                pending: Some(Pending {
                    agent_id: agent_id.clone(),
                    managed,
                    old_session: bound_id.clone(),
                }),
            };
            // Journal first: a crash after detach must not allow ordinary
            // attach/get-or-create or join bootstrap to fill the vacant route.
            self.store.write(room_id, &start).await?;
            *record = Some(start);
        }
        let record = record.as_ref().context("missing clear journal")?;
        let pending = record.pending.as_ref().context("missing pending clear")?;
        ensure!(
            pending.agent_id == agent_id && pending.managed == managed,
            "room ownership changed during clear; refusing replacement"
        );
        let source = format!(
            "matrix:clear:{}",
            digest((login, room_id, record.event_id.as_str()))
        );
        let same_binding = bound_id == pending.old_session;
        if let Some(db) = bound.as_ref().filter(|_| !same_binding) {
            ensure!(
                db.get_name().await? == format!("session:{source}"),
                "unexpected room binding during clear; refusing to replace it"
            );
        }
        ensure!(
            !managed
                || expected == pending.old_session
                || (bound_id.is_some() && expected == bound_id),
            "workspace chat identity changed during clear"
        );
        if let Some(old) = pending.old_session.as_deref() {
            if same_binding {
                detach_room_binding(
                    self.server,
                    login,
                    self.owning_agent,
                    room_id,
                    Some(old),
                    self.attached,
                    self.approvals,
                )
                .await?;
            } else {
                // A previous detach may have committed the unbind but failed
                // before draining local observers. Do that before rebinding.
                finish_detached_route(
                    &mut *self.attached.bindings.lock().await,
                    room_id,
                    old,
                    self.approvals,
                )
                .await;
                if managed {
                    // Unbind and unexpose commit in different databases.
                    registry
                        .finish_channel_detach(&agent, login, "matrix", login, room_id, old)
                        .await?;
                }
            }
        }
        // The marker is written in the DB's creation transaction. Recover that
        // one DB even if a prior attempt failed before publishing the binding.
        let (_, db) = registry
            .provision_marked_conversational_channel_session(
                &agent, login, "matrix", login, room_id, &source, true,
            )
            .await?;
        Ok(db)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ApprovalRelay, Channels, attachment_tests::*};
    use super::*;

    #[tokio::test]
    async fn managed_clear_retry_finishes_unexposing_the_old_session() {
        retry_after_unbind(false).await;
    }

    #[tokio::test]
    async fn managed_clear_retry_preserves_a_same_login_sibling() {
        retry_after_unbind(true).await;
    }

    async fn retry_after_unbind(sibling: bool) {
        let fx = Fixture::new().await;
        let old = fx.bound().await;
        let id = old.root_id().to_string();
        let agent = fx
            .registry
            .open_agent_db(&fx.agent.db_id, None)
            .await
            .unwrap()
            .unwrap();
        agent.expose_session_on(&id, "other").await.unwrap();
        let server = fx.server().await;
        let store = Store::new(&server, LOGIN.into());
        let mut record = Some(Record {
            event_id: EventId::parse("$clear").unwrap(),
            after: "after-clear".into(),
            pending: Some(Pending {
                agent_id: fx.agent.db_id.to_string(),
                managed: true,
                old_session: Some(id.clone()),
            }),
        });
        // Recreate the gap between the session DB and agent DB commits.
        assert!(
            chaz_core::session::unbind_transport(&old, "matrix", LOGIN, ROOM)
                .await
                .unwrap()
        );
        if sibling {
            fx.legacy_bind(&old, OTHER_ROOM).await;
        }
        let (_http, room) = mock_room().await;
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let clear = Clear {
            store: &store,
            server: &server,
            owning_agent: "default",
            attached: &Arc::new(Channels {
                bindings: Default::default(),
                stopped,
                observer_tasks: Default::default(),
                feedback: Default::default(),
            }),
            approvals: &Arc::new(ApprovalRelay {
                slots: Default::default(),
            }),
        };
        let retry = EventId::parse("$retry").unwrap();
        let replacement = clear
            .replace(&room, &retry, &mut record, Some(id.clone()))
            .await
            .unwrap();
        assert_ne!(replacement.root_id(), old.root_id());
        let exposure = agent
            .find_session_ref(&id)
            .await
            .unwrap()
            .unwrap()
            .exposed_on;
        assert!(exposure.iter().any(|label| label == "other"));
        assert_eq!(exposure.iter().any(|label| label == LOGIN), sibling);
    }
}
