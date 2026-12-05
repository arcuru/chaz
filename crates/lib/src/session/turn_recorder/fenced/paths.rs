//! Admit path turns only in a fresh disposable local Session. No descriptor,
//! config switch, catch-up or CLI command can construct this writer.
use super::*;
use crate::session::{
    ConversationPathId, ConversationPoint,
    conversation::paths,
    transport_bindings,
    wait_resume::{JOB_WAIT_CHECKPOINTS_STORE, JobWaitCheckpoint},
};
use tokio::sync::Semaphore;
use uuid::Uuid;

#[cfg(feature = "tui-path-fixture")]
mod tui_fixture;
#[cfg(feature = "tui-path-fixture")]
pub use tui_fixture::PathFixture;

/// Bind a send to the Store, exact point, and view the caller actually showed.
/// The point's owning Store can differ from the Store displaying it.
pub(in crate::session) struct PathSelection {
    pub path: ConversationPathId,
    pub point: Option<ConversationPoint>,
    pub displayed_at: Snapshot,
}

pub(in crate::session) enum PathSubmit {
    Started(Box<TurnRecorder>),
    AlreadyAccepted(TurnRequestId),
}

pub(in crate::session) struct PathWriter {
    session: Arc<Mutex<Session>>,
    agent: String,
    tool: Option<String>,
    slot: Arc<Semaphore>,
}

impl PathWriter {
    pub async fn fresh(
        session: Session,
        agent: String,
        tool: Option<String>,
    ) -> anyhow::Result<Self> {
        let db = session.database();
        let at = db.snapshot().await?;
        ensure!(
            db.backend()?.local_engine().is_some()
                && at == Snapshot::from([db.root_id().clone()])
                && db.current_permission().await?.can_write()
                && !agent.trim().is_empty(),
            "path fixture requires a fresh writable local Session and one Agent"
        );
        paths::stage_descriptor(db, &at).await?;
        let txn = db.new_transaction().await?;
        paths::stage_genesis(&txn, paths::ROOT, None).await?;
        txn.commit().await?;
        Ok(Self {
            session: Arc::new(Mutex::new(session)),
            agent,
            tool,
            slot: Arc::new(Semaphore::new(1)),
        })
    }

    pub fn session(&self) -> Arc<Mutex<Session>> {
        self.session.clone()
    }

    pub async fn submit(
        &self,
        id: Uuid,
        selection: &PathSelection,
        entry: SessionEntry,
        cancel: TurnCancel,
    ) -> anyhow::Result<PathSubmit> {
        let mut session = self.session.lock().await;
        session.refresh_writer().await?;
        let db = session.database();
        ensure!(
            db.current_permission().await?.can_write() && transport_bindings(db).await?.is_empty(),
            "path submission requires current local write authority and no bridge"
        );
        let branch = format!("conversation:{id}");
        let request_id = TurnRequestId::parse(&branch);
        ensure_fixture_message(&branch, &self.agent, &entry)?;
        ensure!(
            entry.sender != self.agent,
            "cannot submit the Agent's own reply"
        );
        let attempt_id = id.to_string();
        if let Some(existing) = session.read_turn_attempt(&attempt_id).await? {
            ensure!(
                existing.request_id == request_id,
                "submission identity collision"
            );
            // No second acceptance, even if the first ack was lost and the
            // caller's view is now stale. The ID doesn't authorize a retry.
            return Ok(PathSubmit::AlreadyAccepted(request_id));
        }
        let permit = self
            .slot
            .clone()
            .try_acquire_owned()
            .context("path Session is busy")?;
        let history = Session::history(db).await?;
        let at = history.snapshot();
        ensure!(
            at == &selection.displayed_at,
            "stale path selection; refresh and reselect"
        );
        ensure!(
            db.snapshot().await? == *at,
            "Session has writes outside the verified view"
        );
        let txn = db.new_transaction_at(at).await?;
        // The permit, not TurnActivity's timestamp fallback, proves local
        // liveness. A Started row without it may be dormant immediately.
        // An actual legacy heartbeat shows another execution path was used.
        ensure!(
            txn.get_store::<Table<chrono::DateTime<Utc>>>(crate::session::TURN_ACTIVITY_STORE)
                .await?
                .search(|_| true)
                .await?
                .is_empty(),
            "legacy turn activity is not supported on a path Session"
        );
        let interrupted: std::collections::HashSet<_> = session
            .read_turn_attempts_at(at)
            .await?
            .into_iter()
            .filter(|(_, row)| row.status == TurnAttemptStatus::Started)
            .map(|(_, row)| row.attempt_id)
            .collect();
        ensure!(
            txn.get_store::<Table<JobWaitCheckpoint>>(JOB_WAIT_CHECKPOINTS_STORE)
                .await?
                .search(|wait| !wait.observation_finished && interrupted.contains(&wait.attempt_id))
                .await?
                .is_empty(),
            "unsettled wait checkpoint: path execution cannot take over resumable work"
        );
        let selected = history.conversation_path(&selection.path).await?;
        let (store, read) = match &selection.point {
            None => {
                ensure!(
                    selection.path.store == paths::ROOT
                        && selected.settled_turns().is_empty()
                        && !selected.unsettled,
                    "select an exact settled reply before sending"
                );
                (selection.path.store.clone(), selected)
            }
            Some(point) => {
                ensure!(
                    selected.settled_turns().contains(point),
                    "selected reply is not on the displayed path; reselect"
                );
                if selected.settled_turns().last() == Some(point) && !selected.unsettled {
                    (selection.path.store.clone(), selected)
                } else {
                    // Observing newer main history does not make it context.
                    // The origin and the first request will commit together.
                    let store = format!("{}{id}", paths::PREFIX);
                    let frozen = history.conversation_path_at(point).await?;
                    paths::stage_genesis(&txn, &store, Some(point)).await?;
                    (store, frozen)
                }
            }
        };
        let path = ConversationPathId {
            database: db.root_id().clone(),
            store,
        };
        let staged = Staging::for_path_input(db, at, &txn, &branch, &path.store, read);
        let started_at = entry.timestamp;
        let input = staged.accept_path_input(id, entry).await?;
        let attempt = TurnAttempt {
            attempt_id,
            request_id,
            started_at,
            generation: 1,
            status: TurnAttemptStatus::Started,
            completed_at: None,
        };
        stage_attempt(&txn, &attempt).await?;
        ensure!(
            db.current_permission().await?.can_write()
                && db.snapshot().await? == *at
                && !cancel.is_cancelled(),
            "path submission lost current authority or frontier"
        );
        let accepted = Snapshot::from([txn.commit().await?]);
        drop(session);
        let mut recorder = Session::fenced_recorder(
            self.session(),
            (accepted, input.representation(), attempt),
            branch,
            self.agent.clone(),
            false,
            Some(cancel),
        );
        let state = recorder.fenced.as_mut().expect("fenced recorder").get_mut();
        state
            .legacy
            .as_mut()
            .expect("fixed lineage")
            .require_current = true;
        state.path_permit = Some(permit);
        recorder.path = Some(PathExecution {
            id: path,
            tool: self.tool.clone(),
        });
        Ok(PathSubmit::Started(Box::new(recorder)))
    }
}

impl TurnRecorder {
    /// Initial context for the runtime is a path view at acceptance. Later
    /// model calls validate that view plus native attempt-local work, never
    /// take a new, unselected Session transcript.
    pub(in crate::session) async fn path_context(
        &self,
    ) -> anyhow::Result<crate::session::SessionContextView> {
        let session = self.session.lock().await;
        let state = self
            .fenced
            .as_ref()
            .context("path requires a fenced recorder")?
            .lock()
            .await;
        state.require_active(&session, &self.attempt).await?;
        let history = Session::history_at(session.database(), state.frontier()).await?;
        Ok(history
            .conversation_path(&self.path.as_ref().context("no selected path")?.id)
            .await?
            .context()?)
    }
}
