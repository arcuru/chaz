//! Durable outbound delivery for transport bridges.
//!
//! Reply-capable bridges deliver only addressed `BridgeEvent` outbound rows
//! for their own login and channel (including already-written `MatrixSend`
//! rows). Legacy Discord fanout of ordinary agent messages remains until its
//! adapter migrates, but never publishes a final paired with an outbox event.
//! After a transport acknowledgement, a generic receipt enters shared history.
//! Progress is persisted per [`DeliveryBinding`] — the transport,
//! login, channel, and session a bridge routes on — in the peer-local
//! `chaz_peer` database. Two frontends sharing one Eidetica login therefore
//! keep independent progress, and a restarted or reconnected bridge resumes
//! at its last acknowledged send instead of treating existing history as
//! delivered.
//!
//! [`DeliveryProgress`] has two parts. `delivered_through` is an Eidetica
//! snapshot of the session at which every agent message then present had been
//! delivered; rows committed after it are pending unless `entries` marks them.
//! `entries` holds per-row marks (the acknowledged chunk prefix, or complete)
//! for rows delivered since that snapshot. When a pass ends with nothing
//! pending the snapshot advances and the marks are cleared, so the record
//! stays bounded by in-flight work rather than session length.
//!
//! A mark is written only after the transport acknowledged the send. A crash
//! between the send and the mark repeats that chunk on the next pass. Every
//! chunk carries a stable idempotency key derived from its binding, row, and
//! index, so a transport that deduplicates (Matrix transaction IDs, Discord
//! enforced nonces) collapses the repeat; one that cannot may show it twice.
//! Delivery is at-least-once and never claims exactly-once.
//!
//! A failed send stops the pass in order and schedules a bounded-backoff retry
//! that does not wait for unrelated session activity. Session writes still
//! trigger a pass, so whichever arrives first resumes delivery.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use eidetica::store::DocStore;
use eidetica::{Database, Snapshot};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use tracing::{debug, error, warn};

use super::matrix_image::{ImageReference, ImageRefused};
use super::{process::OutboundScope, render_outbound};
use crate::agent::AgentRegistry;
use crate::session::{
    BridgeEventRole, EntryRouting, EntryType, Session, SessionEntry, TurnRequestId,
};
#[cfg(test)]
use chrono::Utc;

/// `chaz_peer` store holding one [`DeliveryProgress`] document per binding.
const DELIVERY_STORE: &str = "transport_delivery";
const DURABLE_RETRY_BASE: Duration = Duration::from_secs(1);
const DURABLE_RETRY_MAX: Duration = Duration::from_secs(60);
/// Discord caps a message nonce at 25 characters; Matrix transaction IDs are
/// opaque. One length serves both.
const IDEMPOTENCY_KEY_LEN: usize = 24;

/// The stable frontend identity delivery progress is scoped to.
///
/// A login belongs to one bridge process, a channel is bound to one session,
/// and different transports have independent delivery semantics, so the full
/// tuple scopes progress to one frontend.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeliveryBinding {
    pub transport: String,
    pub login_id: String,
    pub channel: String,
    pub session_db_id: String,
}

impl DeliveryBinding {
    pub fn new(
        transport: impl Into<String>,
        login_id: impl Into<String>,
        channel: impl Into<String>,
        session_db_id: impl Into<String>,
    ) -> Self {
        Self {
            transport: transport.into(),
            login_id: login_id.into(),
            channel: channel.into(),
            session_db_id: session_db_id.into(),
        }
    }

    fn hash_input(&self) -> Vec<u8> {
        let mut input = Vec::new();
        for part in [
            &self.transport,
            &self.login_id,
            &self.channel,
            &self.session_db_id,
        ] {
            input.extend_from_slice(&(part.len() as u64).to_le_bytes());
            input.extend_from_slice(part.as_bytes());
        }
        input
    }

    /// Persisted document key for this binding.
    pub fn key(&self) -> String {
        blake3::hash(&self.hash_input()).to_hex().to_string()
    }

    /// Stable transport idempotency key for one chunk of one row. Identical
    /// across retries, restarts, and reconnects, so a deduplicating transport
    /// suppresses a repeat sent after a lost acknowledgement.
    pub fn idempotency_key(&self, entry_id: &str, chunk_index: usize) -> String {
        let mut input = self.hash_input();
        input.extend_from_slice(&(entry_id.len() as u64).to_le_bytes());
        input.extend_from_slice(entry_id.as_bytes());
        input.extend_from_slice(&(chunk_index as u64).to_le_bytes());
        blake3::hash(&input).to_hex()[..IDEMPOTENCY_KEY_LEN].to_string()
    }
}

/// Acknowledged progress on one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryMark {
    /// This many leading chunks were acknowledged by the transport.
    Chunks(usize),
    /// Every chunk was acknowledged.
    Complete,
}

/// Persisted delivery progress for one [`DeliveryBinding`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeliveryProgress {
    /// Session snapshot at which every agent message then present had been
    /// delivered. `None` means no history has been acknowledged.
    #[serde(default)]
    pub delivered_through: Option<Snapshot>,
    /// Marks for rows delivered after `delivered_through`, keyed by row id.
    #[serde(default)]
    pub entries: BTreeMap<String, DeliveryMark>,
}

/// Reads and writes [`DeliveryProgress`] records in the peer-local database.
#[derive(Clone)]
pub struct DeliveryStore {
    db: Database,
}

impl DeliveryStore {
    /// `db` is the peer-local `chaz_peer` database; it never syncs, which is
    /// what keeps one peer's transport progress from leaking to another.
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub async fn load(
        &self,
        binding: &DeliveryBinding,
    ) -> anyhow::Result<Option<DeliveryProgress>> {
        let txn = self.db.new_transaction().await?;
        let store = txn.get_store::<DocStore>(DELIVERY_STORE).await?;
        match store.get_string(binding.key()).await {
            Ok(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            Err(_) => Ok(None),
        }
    }

    pub async fn save(
        &self,
        binding: &DeliveryBinding,
        progress: &DeliveryProgress,
    ) -> anyhow::Result<()> {
        let txn = self.db.new_transaction().await?;
        let store = txn.get_store::<DocStore>(DELIVERY_STORE).await?;
        store
            .set_string(binding.key(), serde_json::to_string(progress)?)
            .await?;
        txn.commit().await?;
        Ok(())
    }
}

/// One rendered chunk handed to a transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundChunk {
    pub body: String,
    pub image: Option<ImageReference>,
    /// See [`DeliveryBinding::idempotency_key`].
    pub idempotency_key: String,
    /// Optional correlation with the uniquely paired Matrix final. It does
    /// not affect delivery, idempotency or generic receipt identity.
    pub matrix_reply: Option<MatrixReplyChunk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixReplyChunk {
    pub final_id: TurnRequestId,
    pub outbound_id: String,
    pub request_id: TurnRequestId,
    pub index: usize,
    pub total: usize,
}

fn is_addressed(entry: &SessionEntry) -> bool {
    matches!(
        entry.bridge_role(),
        Some(BridgeEventRole::Outbound | BridgeEventRole::MatrixImage)
    )
}

fn image_reference(
    binding: &DeliveryBinding,
    entry: &SessionEntry,
    rows: &[(TurnRequestId, SessionEntry)],
) -> Option<ImageReference> {
    let routing = entry.routing.as_ref()?;
    let artifact =
        uuid::Uuid::parse_str(routing.destinations.first()?.message_id.as_deref()?).ok()?;
    let request = routing.reply_to.as_deref()?;
    let (_, origin) = rows
        .iter()
        .find(|(id, row)| id.as_str() == request && row.entry_type == EntryType::Message)?;
    let origin = origin.routing.as_ref()?;
    let source = origin.source.as_ref()?;
    if source.transport != "matrix"
        || source.login_id != binding.login_id
        || source.channel != binding.channel
    {
        return None;
    }
    Some(ImageReference {
        artifact,
        binding: binding.key(),
        request: request.to_owned(),
        origin_event: source.message_id.clone()?,
        route: origin.matrix_image_route?,
    })
}

type SendFuture = std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>;
type SendFn = dyn Fn(OutboundChunk) -> SendFuture + Send + Sync;
type ChunkFn = dyn Fn(&str) -> Vec<String> + Send + Sync;
type BackoffFn = dyn Fn(u32) -> Duration + Send + Sync;

fn paired_matrix_final<'a>(
    outbound: &'a SessionEntry,
    rows: &'a [(TurnRequestId, SessionEntry)],
) -> Option<(&'a TurnRequestId, &'a str, &'a str)> {
    if outbound.bridge_role() != Some(BridgeEventRole::Outbound) {
        return None;
    }
    let outbound_id = outbound
        .routing
        .as_ref()?
        .destinations
        .first()?
        .message_id
        .as_deref()?;
    let mut finals = rows.iter().filter(|(_, row)| {
        row.entry_type == EntryType::Message
            && row
                .routing
                .as_ref()
                .is_some_and(|r| r.outbound_id.as_deref() == Some(outbound_id))
    });
    let (id, final_row) = finals.next()?;
    if finals.next().is_some()
        || final_row.sender != outbound.sender
        || final_row.content != outbound.bridge_body()?
        || final_row.routing.as_ref()?.source.is_some()
        || rows
            .iter()
            .filter(|(_, row)| {
                row.bridge_role() == Some(BridgeEventRole::Outbound)
                    && row.routing.as_ref().is_some_and(|r| {
                        r.destinations
                            .iter()
                            .any(|d| d.message_id.as_deref() == Some(outbound_id))
                    })
            })
            .count()
            != 1
        || rows.iter().any(|(_, row)| {
            row.bridge_role() == Some(BridgeEventRole::Receipt)
                && row.routing.as_ref().and_then(|r| r.reply_to.as_deref()) == Some(outbound_id)
        })
    {
        return None;
    }
    Some((
        id,
        outbound_id,
        final_row.routing.as_ref()?.reply_to.as_deref()?,
    ))
}

/// Exponential durable-retry delay, bounded so a transport returning after a
/// long outage is noticed promptly. `attempt` is zero-based.
pub fn durable_retry_delay(attempt: u32) -> Duration {
    let factor = 1u32.checked_shl(attempt.min(31)).unwrap_or(u32::MAX);
    DURABLE_RETRY_BASE
        .saturating_mul(factor)
        .min(DURABLE_RETRY_MAX)
}

struct ReconcileState {
    progress: DeliveryProgress,
    /// Row ids present at `progress.delivered_through`, cached so a pass does
    /// not reread the historical view.
    baseline: Option<(Snapshot, HashSet<String>)>,
    retry_attempt: u32,
    retry_scheduled: bool,
}

/// Converges one transport channel to its session's committed agent messages.
///
/// Passes are serialized per binding; concurrent session writes and retry
/// timers cannot interleave sends or double-emit a chunk.
pub struct DeliveryReconciler {
    binding: DeliveryBinding,
    session_db: Database,
    store: DeliveryStore,
    agents: Arc<AgentRegistry>,
    owning_agent: String,
    chunk: Box<ChunkFn>,
    send: Box<SendFn>,
    backoff: Box<BackoffFn>,
    state: Mutex<ReconcileState>,
    scope: Option<OutboundScope>,
    stop: watch::Sender<bool>,
    shutdown: watch::Sender<bool>,
}

impl DeliveryReconciler {
    /// Load persisted progress, subscribe to session writes, and run
    /// the first pass so responses committed while this frontend was offline
    /// deliver without waiting for new activity.
    ///
    /// A binding with no record starts with no acknowledged progress. This can
    /// repeat history when upgrading a pre-progress bridge, but it cannot
    /// silently discard a response committed while that bridge was offline.
    pub async fn attach(
        session_db: Database,
        store: DeliveryStore,
        binding: DeliveryBinding,
        agents: Arc<AgentRegistry>,
        owning_agent: String,
        chunk: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
        send: impl Fn(OutboundChunk) -> SendFuture + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        Self::attach_with_backoff(
            session_db,
            store,
            binding,
            agents,
            owning_agent,
            chunk,
            send,
            durable_retry_delay,
        )
        .await
    }

    /// Install inside [`OutboundScope::register`]. Shutdown cancels the
    /// transport future, never the receipt or progress following success.
    #[allow(clippy::too_many_arguments)]
    pub async fn attach_scoped(
        scope: OutboundScope,
        session_db: Database,
        store: DeliveryStore,
        binding: DeliveryBinding,
        agents: Arc<AgentRegistry>,
        owning_agent: String,
        chunk: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
        send: impl Fn(OutboundChunk) -> SendFuture + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        let _permit = scope.enter()?;
        Self::attach_inner(
            Some(scope),
            session_db,
            store,
            binding,
            agents,
            owning_agent,
            chunk,
            send,
            durable_retry_delay,
        )
        .await
    }

    /// [`Self::attach`] with an explicit retry schedule; tests shorten it.
    #[allow(clippy::too_many_arguments)]
    pub async fn attach_with_backoff(
        session_db: Database,
        store: DeliveryStore,
        binding: DeliveryBinding,
        agents: Arc<AgentRegistry>,
        owning_agent: String,
        chunk: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
        send: impl Fn(OutboundChunk) -> SendFuture + Send + Sync + 'static,
        backoff: impl Fn(u32) -> Duration + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        Self::attach_inner(
            None,
            session_db,
            store,
            binding,
            agents,
            owning_agent,
            chunk,
            send,
            backoff,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn attach_inner(
        scope: Option<OutboundScope>,
        session_db: Database,
        store: DeliveryStore,
        binding: DeliveryBinding,
        agents: Arc<AgentRegistry>,
        owning_agent: String,
        chunk: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
        send: impl Fn(OutboundChunk) -> SendFuture + Send + Sync + 'static,
        backoff: impl Fn(u32) -> Duration + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        let progress = match store.load(&binding).await? {
            Some(progress) => progress,
            None => {
                let progress = DeliveryProgress::default();
                store.save(&binding, &progress).await?;
                progress
            }
        };
        let (stop, _) = watch::channel(false);
        let this = Arc::new(Self {
            binding,
            session_db: session_db.clone(),
            store,
            agents,
            owning_agent,
            chunk: Box::new(chunk),
            send: Box::new(send),
            backoff: Box::new(backoff),
            state: Mutex::new(ReconcileState {
                progress,
                baseline: None,
                retry_attempt: 0,
                retry_scheduled: false,
            }),
            scope,
            stop,
            shutdown: watch::channel(false).0,
        });

        // The explicit first pass handles existing state. Don't schedule it
        // twice on a quiet tree, but keep a wake if setup raced a write.
        let baseline = session_db.snapshot().await?;
        let weak: Weak<Self> = Arc::downgrade(&this);
        session_db
            .on_write(move |latest, _| {
                if latest != &baseline
                    && let Some(reconciler) = weak.upgrade()
                    && !reconciler.is_stopped()
                {
                    // Reconciliation can itself write a Matrix confirmation.
                    tokio::spawn(async move { reconciler.run_pass().await });
                }
                std::future::ready(Ok(()))
            })
            .await?
            .detach();
        this.run_pass().await;
        Ok(this)
    }

    pub fn binding(&self) -> &DeliveryBinding {
        &self.binding
    }

    /// Stop delivery and cancel durable retries. Later session callbacks or
    /// explicit passes cannot restart this reconciler.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    fn is_stopped(&self) -> bool {
        *self.stop.borrow() || self.scope.as_ref().is_some_and(OutboundScope::is_stopped)
    }

    async fn scope_stopped(&self) {
        match &self.scope {
            Some(scope) => scope.stopped().await,
            None => std::future::pending().await,
        }
    }

    /// Stop delivery for a torn-down transport generation and await the end
    /// of its active send. Future session writes do no work.
    pub async fn shutdown(&self) {
        self.shutdown.send_replace(true);
        self.stop();
        // reconcile_once holds this lock through the send and durable writes.
        drop(self.state.lock().await);
    }

    /// Run one pass and, if anything is still undelivered, schedule a retry.
    pub async fn run_pass(self: &Arc<Self>) {
        let mut shutdown = self.shutdown.subscribe();
        if *shutdown.borrow() || self.is_stopped() {
            return;
        }
        let Ok(_permit) = self.scope.as_ref().map(OutboundScope::enter).transpose() else {
            return;
        };
        let outcome = if self.scope.is_some() {
            self.reconcile_once().await
        } else {
            tokio::select! {
                biased;
                _ = shutdown.changed() => return,
                outcome = self.reconcile_once() => outcome,
            }
        };
        let mut state = self.state.lock().await;
        match outcome {
            Ok(true) => state.retry_attempt = 0,
            Ok(false) => self.schedule_retry(&mut state),
            Err(error) => {
                error!(
                    session_db_id = %self.binding.session_db_id,
                    channel = %self.binding.channel,
                    %error,
                    "Delivery pass failed"
                );
                self.schedule_retry(&mut state);
            }
        }
    }

    fn schedule_retry(self: &Arc<Self>, state: &mut ReconcileState) {
        if state.retry_scheduled || self.is_stopped() {
            return;
        }
        // A torn-down connection takes its subscriptions with it; the
        // replacement generation attaches afresh, so this one stops here.
        if self.session_db.instance().is_err() {
            debug!(
                session_db_id = %self.binding.session_db_id,
                "Instance gone; not scheduling a delivery retry"
            );
            return;
        }
        let Ok(permit) = self.scope.as_ref().map(OutboundScope::enter).transpose() else {
            return;
        };
        state.retry_scheduled = true;
        let delay = (self.backoff)(state.retry_attempt);
        state.retry_attempt = state.retry_attempt.saturating_add(1);
        let this = self.clone();
        let mut stop = self.stop.subscribe();
        tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => return,
                _ = this.scope_stopped() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            this.state.lock().await.retry_scheduled = false;
            this.run_pass().await;
        });
    }

    /// Deliver every pending row in order. `Ok(true)` when the channel is
    /// converged; `Ok(false)` when a send failed and the tail remains.
    async fn reconcile_once(&self) -> anyhow::Result<bool> {
        let mut state = self.state.lock().await;
        if self.is_stopped() {
            return Ok(true);
        }
        anyhow::ensure!(
            crate::session::transport_bindings(&self.session_db)
                .await?
                .len()
                <= 1,
            "session has multiple external bindings; delivery requires explicit migration"
        );
        // A detached room or an ambiguous legacy session must never receive a
        // pending request even if the bridge is still watching its old DB.
        if self.binding.transport == "matrix"
            && !crate::session::is_bound(
                &self.session_db,
                "matrix",
                &self.binding.login_id,
                &self.binding.channel,
            )
            .await?
        {
            anyhow::bail!("Matrix room is detached");
        }
        let snapshot = self.session_db.snapshot().await?;
        let rows = Session::entries_with_ids_at_snapshot(&self.session_db, &snapshot).await?;
        let baseline = self.baseline_ids(&mut state).await?;
        let legacy_fanout = if self.binding.transport == "matrix" {
            false
        } else {
            !crate::session::session_attachment(&self.session_db)
                .await
                .ok()
                .flatten()
                .is_some_and(|a| {
                    a.conversational_replies
                        && a.transport == self.binding.transport
                        && a.login_id == self.binding.login_id
                        && a.channel == self.binding.channel
                })
        };

        // A future outbound role addressed here is not safely understood by
        // this reader. Do not fold it into delivered_through: a newer reader
        // must still be able to act on it after an upgrade.
        let unsupported_addressed = rows.iter().any(|(id, entry)| {
            entry.routing.as_ref().is_some_and(|r| {
                r.destinations.iter().any(|d| {
                    d.transport == self.binding.transport
                        && d.login_id == self.binding.login_id
                        && d.channel == self.binding.channel
                })
            }) && entry.bridge_role().is_none()
                && (entry.entry_type == EntryType::BridgeEvent
                    || matches!(entry.entry_type, EntryType::Unknown { .. }))
                && !baseline.contains(id.as_str())
        });
        let pending: Vec<&(TurnRequestId, SessionEntry)> = rows
            .iter()
            .filter(|(id, entry)| {
                (if is_addressed(entry) {
                    (entry.bridge_role() != Some(BridgeEventRole::MatrixImage)
                        || self.binding.transport == "matrix")
                        && entry.sender == self.owning_agent
                        && self.agents.get(&entry.sender).is_some()
                        && entry.routing.as_ref().is_some_and(|routing| {
                            routing.source.is_none()
                                && routing.destinations.len() == 1
                                && routing.destinations[0].transport == self.binding.transport
                                && routing.destinations[0].login_id == self.binding.login_id
                                && routing.destinations[0].channel == self.binding.channel
                                && routing.destinations[0]
                                    .message_id
                                    .as_deref()
                                    .is_some_and(|id| !id.is_empty())
                        })
                } else {
                    // Existing Discord sessions still publish normal agent
                    // messages; other adapters use addressed outbox rows.
                    legacy_fanout
                        && entry.entry_type == EntryType::Message
                        && entry
                            .routing
                            .as_ref()
                            .and_then(|r| r.outbound_id.as_ref())
                            .is_none()
                        && self.agents.get(&entry.sender).is_some()
                }) && !baseline.contains(id.as_str())
                    && state.progress.entries.get(id.as_str()) != Some(&DeliveryMark::Complete)
            })
            .collect();

        for (id, entry) in pending {
            let is_image = entry.bridge_role() == Some(BridgeEventRole::MatrixImage);
            if is_addressed(entry) {
                let attachment = crate::session::session_attachment(&self.session_db).await?;
                anyhow::ensure!(
                    attachment
                        .as_ref()
                        .is_some_and(|a| a.transport == self.binding.transport
                            && a.login_id == self.binding.login_id
                            && a.channel == self.binding.channel),
                    "external attachment changed before delivery"
                );
            }
            let image = is_image
                .then(|| image_reference(&self.binding, entry, &rows))
                .flatten();
            let body = if is_addressed(entry) {
                // Bound destination, owning agent, and supported role were
                // checked above; never render the JSON envelope as a message.
                entry.bridge_body().expect("supported outbound has a body")
            } else {
                render_outbound(&self.owning_agent, &entry.sender, &entry.content)
            };
            let chunks = match (&image, is_image) {
                (Some(_), _) => vec![String::new()],
                (None, true) => {
                    warn!(entry = %id, "Refused Matrix image with no matching origin");
                    Vec::new()
                }
                (None, false) => (self.chunk)(&body),
            };
            let start = match state.progress.entries.get(id.as_str()) {
                Some(DeliveryMark::Chunks(count)) => *count,
                _ => 0,
            };
            let total = chunks.len();
            let matrix_reply = (self.binding.transport == "matrix")
                .then(|| paired_matrix_final(entry, &rows))
                .flatten();
            for (index, body) in chunks.into_iter().enumerate().skip(start) {
                if self.is_stopped() {
                    return Ok(true);
                }
                let chunk = OutboundChunk {
                    body,
                    matrix_reply: matrix_reply.map(|(final_id, outbound_id, request_id)| {
                        MatrixReplyChunk {
                            final_id: final_id.clone(),
                            outbound_id: outbound_id.to_owned(),
                            request_id: TurnRequestId::parse(request_id),
                            index,
                            total,
                        }
                    }),
                    // Copies of a local artifact reference must not acquire a
                    // second transport identity from a different outbox row.
                    idempotency_key: self.binding.idempotency_key(
                        image
                            .as_ref()
                            .map(|r| r.artifact.to_string())
                            .as_deref()
                            .unwrap_or(id.as_str()),
                        index,
                    ),
                    image: image.clone(),
                };
                debug!(entry_id = %id, transport = %self.binding.transport,
                    outbound_id = ?entry.routing.as_ref().and_then(|r| r.destinations.first())
                        .and_then(|d| d.message_id.as_deref()),
                    channel = %self.binding.channel, idempotency_key = %chunk.idempotency_key,
                    "Delivering addressed row chunk");
                let result = if let Some(scope) = &self.scope {
                    let mut shutdown = self.shutdown.subscribe();
                    tokio::select! {
                        biased;
                        _ = scope.stopped() => return Ok(true),
                        _ = shutdown.wait_for(|stop| *stop) => return Ok(true),
                        result = async { (self.send)(chunk).await } => result,
                    }
                } else {
                    (self.send)(chunk).await
                };
                if let Err(error) = result {
                    if is_image && error.is::<ImageRefused>() {
                        warn!(entry = %id, %error, "Refused Matrix image; no delivery receipt");
                        state
                            .progress
                            .entries
                            .insert(id.as_str().to_string(), DeliveryMark::Complete);
                        self.store.save(&self.binding, &state.progress).await?;
                        break;
                    }
                    warn!(
                        session_db_id = %self.binding.session_db_id,
                        channel = %self.binding.channel,
                        entry = %id,
                        chunk = index,
                        %error,
                        "Transport send failed; leaving this entry and its tail for a retry"
                    );
                    return Ok(false);
                }
                let mark = if index + 1 == total {
                    DeliveryMark::Complete
                } else {
                    DeliveryMark::Chunks(index + 1)
                };
                // Write the shared confirmation before marking the final chunk
                // complete. If this commit fails the same transport transaction
                // ID safely retries. A second pass sees the confirmation and
                // doesn't append another acknowledgement.
                if mark == DeliveryMark::Complete && is_addressed(entry) {
                    self.confirm_bridge_send(entry, &rows).await?;
                }
                state.progress.entries.insert(id.as_str().to_string(), mark);
                self.store.save(&self.binding, &state.progress).await?;
            }
            if total == 0 {
                state
                    .progress
                    .entries
                    .insert(id.as_str().to_string(), DeliveryMark::Complete);
                self.store.save(&self.binding, &state.progress).await?;
            }
        }

        if unsupported_addressed {
            warn!(session_db_id = %self.binding.session_db_id, "Unsupported addressed event left pending for a newer reader");
            return Ok(false);
        }
        // Everything actionable at `snapshot` is delivered. Fold the marks
        // into the snapshot so the record stays small.
        if !state.progress.entries.is_empty() {
            state.progress = DeliveryProgress {
                delivered_through: Some(snapshot.clone()),
                entries: BTreeMap::new(),
            };
            self.store.save(&self.binding, &state.progress).await?;
            state.baseline = Some((
                snapshot,
                rows.iter().map(|(id, _)| id.as_str().to_string()).collect(),
            ));
        }
        Ok(true)
    }

    async fn confirm_bridge_send(
        &self,
        entry: &SessionEntry,
        rows: &[(TurnRequestId, SessionEntry)],
    ) -> anyhow::Result<()> {
        let id = entry
            .routing
            .as_ref()
            .and_then(|r| r.destinations.first())
            .and_then(|d| d.message_id.as_deref())
            .ok_or_else(|| anyhow::anyhow!("bridge outbound missing durable message identity"))?;
        if rows.iter().any(|(_, row)| {
            row.bridge_role() == Some(BridgeEventRole::Receipt)
                && row.routing.as_ref().and_then(|r| r.reply_to.as_deref()) == Some(id)
        }) {
            return Ok(());
        }
        let mut session = Session::new(
            crate::types::ConversationId(self.binding.session_db_id.clone()),
            self.session_db.clone(),
        )
        .await;
        // Re-read after a retry or concurrent peer write; this is an audit
        // projection, not another request or external send.
        if session.entries().iter().any(|row| {
            row.bridge_role() == Some(BridgeEventRole::Receipt)
                && row.routing.as_ref().and_then(|r| r.reply_to.as_deref()) == Some(id)
        }) {
            return Ok(());
        }
        session
            .add_entry(SessionEntry::new_bridge_event(
                &self.owning_agent,
                BridgeEventRole::Receipt,
                "",
                Some(EntryRouting {
                    reply_to: Some(id.to_owned()),
                    ..Default::default()
                }),
            ))
            .await?;
        Ok(())
    }

    async fn baseline_ids(&self, state: &mut ReconcileState) -> anyhow::Result<HashSet<String>> {
        let Some(through) = state.progress.delivered_through.clone() else {
            return Ok(HashSet::new());
        };
        if let Some((cached, ids)) = &state.baseline
            && *cached == through
        {
            return Ok(ids.clone());
        }
        let ids: HashSet<String> =
            Session::entries_with_ids_at_snapshot(&self.session_db, &through)
                .await?
                .into_iter()
                .map(|(id, _)| id.as_str().to_string())
                .collect();
        state.baseline = Some((through, ids.clone()));
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::EntryType;
    use crate::types::ConversationId;
    use eidetica::backend::database::InMemory;
    use eidetica::crdt::Doc;
    use eidetica::{Instance, NewAccount};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        _instance: Instance,
        session_db: Database,
        store: DeliveryStore,
        agents: Arc<AgentRegistry>,
    }

    async fn fixture() -> Fixture {
        let (instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("peer", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let session_db = user.create_database(Doc::new(), &key).await.unwrap();
        let peer_db = user.create_database(Doc::new(), &key).await.unwrap();
        Fixture {
            _instance: instance,
            session_db,
            store: DeliveryStore::new(peer_db),
            agents: Arc::new(AgentRegistry::with_default_agent()),
        }
    }

    async fn write(db: &Database, sender: &str, content: &str) -> TurnRequestId {
        let mut session = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
        session
            .add_entry(SessionEntry {
                sender: sender.into(),
                content: content.into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap()
    }

    fn binding(channel: &str, db: &Database) -> DeliveryBinding {
        DeliveryBinding::new("test", "login", channel, db.root_id().to_string())
    }

    /// A transport that records acknowledged bodies and fails the bodies
    /// named in `fail` until they are removed from it.
    #[derive(Default)]
    struct Transport {
        sent: Mutex<Vec<OutboundChunk>>,
        fail: Mutex<HashSet<String>>,
        attempts: AtomicUsize,
    }

    impl Transport {
        fn send_fn(
            self: &Arc<Self>,
        ) -> impl Fn(OutboundChunk) -> SendFuture + Send + Sync + 'static {
            let this = self.clone();
            move |chunk| {
                let this = this.clone();
                Box::pin(async move {
                    this.attempts.fetch_add(1, Ordering::SeqCst);
                    if this.fail.lock().await.contains(&chunk.body) {
                        anyhow::bail!("simulated transport failure for {:?}", chunk.body);
                    }
                    this.sent.lock().await.push(chunk);
                    Ok(())
                })
            }
        }

        async fn bodies(&self) -> Vec<String> {
            self.sent
                .lock()
                .await
                .iter()
                .map(|c| c.body.clone())
                .collect()
        }
    }

    fn one_chunk(body: &str) -> Vec<String> {
        vec![body.to_string()]
    }

    fn pipe_chunks(body: &str) -> Vec<String> {
        body.split('|').map(str::to_string).collect()
    }

    async fn attach(
        fx: &Fixture,
        channel: &str,
        transport: &Arc<Transport>,
        chunk: fn(&str) -> Vec<String>,
    ) -> Arc<DeliveryReconciler> {
        DeliveryReconciler::attach_with_backoff(
            fx.session_db.clone(),
            fx.store.clone(),
            binding(channel, &fx.session_db),
            fx.agents.clone(),
            "default".into(),
            chunk,
            transport.send_fn(),
            |_| Duration::from_millis(20),
        )
        .await
        .unwrap()
    }

    async fn wait_until(what: &str, check: impl AsyncFn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !check().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    #[tokio::test]
    async fn matrix_delivers_only_owned_addressed_rows_with_ack_and_restart_dedupe() {
        let fx = fixture().await;
        crate::session::bind_transport(&fx.session_db, "matrix", "@default:s", "!room:s")
            .await
            .unwrap();
        let binding = DeliveryBinding::new(
            "matrix",
            "@default:s",
            "!room:s",
            fx.session_db.root_id().to_string(),
        );
        write(&fx.session_db, "default", "local final @friend").await;
        let mut session = Session::new(
            ConversationId(fx.session_db.root_id().to_string()),
            fx.session_db.clone(),
        )
        .await;
        let send = |sender: &str, login: &str, room: &str, id: &str| SessionEntry {
            sender: sender.into(),
            content: "addressed".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::MatrixSend,
            metadata: None,
            routing: Some(EntryRouting {
                destinations: vec![crate::session::TransportRef {
                    transport: "matrix".into(),
                    login_id: login.into(),
                    channel: room.into(),
                    sender: None,
                    sender_display: None,
                    message_id: Some(id.into()),
                }],
                ..Default::default()
            }),
        };
        session
            .add_entry(send("other", "@default:s", "!room:s", "wrong-agent"))
            .await
            .unwrap();
        session
            .add_entry(send("default", "@other:s", "!room:s", "wrong-login"))
            .await
            .unwrap();
        session
            .add_entry(send("default", "@default:s", "!other:s", "wrong-room"))
            .await
            .unwrap();
        session
            .add_entry(send("default", "@default:s", "!room:s", "the-send"))
            .await
            .unwrap();
        let wire = Arc::new(Transport::default());
        let attach = || {
            DeliveryReconciler::attach_with_backoff(
                fx.session_db.clone(),
                fx.store.clone(),
                binding.clone(),
                fx.agents.clone(),
                "default".into(),
                one_chunk,
                wire.send_fn(),
                |_| Duration::from_millis(20),
            )
        };
        let first = attach().await.unwrap();
        assert_eq!(wire.bodies().await, ["addressed"]);
        let entries = Session::new(
            ConversationId(fx.session_db.root_id().to_string()),
            fx.session_db.clone(),
        )
        .await;
        assert_eq!(
            entries
                .entries()
                .iter()
                .filter(|e| e.bridge_role() == Some(BridgeEventRole::Receipt))
                .count(),
            1
        );
        assert!(
            entries
                .entries()
                .iter()
                .any(|e| e.bridge_role() == Some(BridgeEventRole::Receipt)
                    && e.routing.as_ref().unwrap().reply_to.as_deref() == Some("the-send"))
        );
        assert_eq!(
            fx.store
                .load(&binding)
                .await
                .unwrap()
                .unwrap()
                .entries
                .len(),
            0
        );
        first.stop();
        drop(first);
        let restarted = attach().await.unwrap();
        restarted.run_pass().await;
        assert_eq!(
            wire.attempts.load(Ordering::SeqCst),
            1,
            "restart must not repeat acknowledged sends"
        );
        crate::session::unbind_transport(&fx.session_db, "matrix", "@default:s", "!room:s")
            .await
            .unwrap();
        session
            .add_entry(send("default", "@default:s", "!room:s", "after-detach"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            wire.attempts.load(Ordering::SeqCst),
            1,
            "detached rooms must receive nothing"
        );
        restarted.stop();
    }

    #[tokio::test]
    async fn refused_matrix_image_releases_next_reply_without_image_receipt() {
        exercise_matrix_image_failure(true).await;
    }

    #[tokio::test]
    async fn transient_matrix_image_failure_retries_before_next_reply() {
        exercise_matrix_image_failure(false).await;
    }

    async fn exercise_matrix_image_failure(refuse: bool) {
        use std::sync::atomic::AtomicBool;

        let fx = fixture().await;
        let mut session = Session::new(
            ConversationId(fx.session_db.root_id().to_string()),
            fx.session_db.clone(),
        )
        .await;
        let (login, channel) = ("@default:s", "!room:s");
        crate::session::bind_transport(&fx.session_db, "matrix", login, channel)
            .await
            .unwrap();
        let binding = DeliveryBinding::new(
            "matrix",
            login,
            channel,
            fx.session_db.root_id().to_string(),
        );
        let address = |id: &str| crate::session::TransportRef {
            transport: "matrix".into(),
            login_id: login.into(),
            channel: channel.into(),
            sender: None,
            sender_display: None,
            message_id: Some(id.into()),
        };
        let ingress = SessionEntry {
            sender: "user".into(),
            content: "draw an image".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: Some(EntryRouting {
                source: Some(address("$origin")),
                matrix_image_route: Some(uuid::Uuid::new_v4()),
                ..Default::default()
            }),
        };
        let request = session.add_entry(ingress).await.unwrap();
        let artifact = uuid::Uuid::new_v4().to_string();
        for (role, body, id) in [
            (
                BridgeEventRole::MatrixImage,
                "generated PNG",
                artifact.as_str(),
            ),
            (BridgeEventRole::Outbound, "next reply", "reply-id"),
        ] {
            session
                .add_entry(SessionEntry::new_bridge_event(
                    "default",
                    role,
                    body,
                    Some(EntryRouting {
                        reply_to: Some(request.to_string()),
                        destinations: vec![address(id)],
                        ..Default::default()
                    }),
                ))
                .await
                .unwrap();
        }

        let attempts = Arc::new(Mutex::new(Vec::<OutboundChunk>::new()));
        let recovered = Arc::new(AtomicBool::new(false));
        let reconciler = DeliveryReconciler::attach_with_backoff(
            fx.session_db.clone(),
            fx.store,
            binding,
            fx.agents,
            "default".into(),
            one_chunk,
            {
                let (attempts, recovered) = (attempts.clone(), recovered.clone());
                move |chunk| {
                    let (attempts, recovered) = (attempts.clone(), recovered.clone());
                    Box::pin(async move {
                        let is_image = chunk.image.is_some();
                        attempts.lock().await.push(chunk);
                        if is_image && refuse {
                            return Err(ImageRefused("upload rejected".into()).into());
                        }
                        if is_image && !recovered.load(Ordering::SeqCst) {
                            anyhow::bail!("temporary upload failure");
                        }
                        Ok(())
                    })
                }
            },
            |_| Duration::from_millis(20),
        )
        .await
        .unwrap();
        if !refuse {
            {
                let attempts = attempts.lock().await;
                assert!(!attempts.is_empty());
                assert!(attempts.iter().all(|chunk| chunk.image.is_some()));
                recovered.store(true, Ordering::SeqCst);
            }
            // No session write or manual pass until the timer has sent the tail.
            wait_until(
                "timer retry delivers the reply after the image",
                async || {
                    attempts
                        .lock()
                        .await
                        .iter()
                        .any(|chunk| chunk.body == "next reply")
                },
            )
            .await;
        }
        // Join the active pass before inspecting receipts and check the image
        // does not reappear on another pass after refusal or success.
        reconciler.run_pass().await;
        reconciler.stop();
        let attempts = attempts.lock().await;
        let (reply, images) = attempts.split_last().unwrap();
        assert_eq!(reply.body, "next reply");
        assert!(reply.image.is_none());
        if refuse {
            assert_eq!(images.len(), 1);
        } else {
            assert!(images.len() >= 2);
        }
        for image in images {
            assert_eq!(image.image.as_ref().unwrap().artifact.to_string(), artifact);
            assert_eq!(image.idempotency_key, images[0].idempotency_key);
        }
        let session = Session::new(
            ConversationId(fx.session_db.root_id().to_string()),
            fx.session_db.clone(),
        )
        .await;
        let receipts: HashSet<_> = session
            .entries()
            .iter()
            .filter(|row| row.bridge_role() == Some(BridgeEventRole::Receipt))
            .map(|row| row.routing.as_ref().unwrap().reply_to.as_deref().unwrap())
            .collect();
        let expected = if refuse {
            HashSet::from(["reply-id"])
        } else {
            HashSet::from([artifact.as_str(), "reply-id"])
        };
        assert_eq!(receipts, expected);
    }

    #[tokio::test]
    async fn generic_test_transport_is_addressed_receipted_and_future_safe() {
        let fx = fixture().await;
        crate::session::bind_conversational_transport(&fx.session_db, "test", "login", "room")
            .await
            .unwrap();
        write(&fx.session_db, "default", "local final stays here").await;
        let mut session = Session::new(
            ConversationId(fx.session_db.root_id().to_string()),
            fx.session_db.clone(),
        )
        .await;
        let route = |id: &str| {
            Some(EntryRouting {
                destinations: vec![crate::session::TransportRef {
                    transport: "test".into(),
                    login_id: "login".into(),
                    channel: "room".into(),
                    sender: None,
                    sender_display: None,
                    message_id: Some(id.into()),
                }],
                ..Default::default()
            })
        };
        session
            .add_entry(SessionEntry::new_bridge_event(
                "default",
                BridgeEventRole::Outbound,
                "only outbound",
                route("generic-id"),
            ))
            .await
            .unwrap();
        let wire = Arc::new(Transport::default());
        let (fence, scope) = OutboundScope::new();
        let send = wire.send_fn();
        // A successful transport can be the last event of the generation.
        // Its receipt and progress must still survive reattachment.
        let reconciler = DeliveryReconciler::attach_scoped(
            scope.clone(),
            fx.session_db.clone(),
            fx.store.clone(),
            binding("room", &fx.session_db),
            fx.agents.clone(),
            "default".into(),
            one_chunk,
            move |chunk| {
                let send = send(chunk);
                let fence = fence.clone();
                Box::pin(async move {
                    send.await?;
                    fence.send_replace(true);
                    Ok(())
                })
            },
        )
        .await
        .unwrap();
        scope.drain().await;
        assert_eq!(wire.bodies().await, ["only outbound"]);
        let receipt = Session::new(
            ConversationId(fx.session_db.root_id().to_string()),
            fx.session_db.clone(),
        )
        .await;
        assert!(receipt.entries().iter().any(|entry| entry.bridge_role()
            == Some(BridgeEventRole::Receipt)
            && entry.routing.as_ref().and_then(|r| r.reply_to.as_deref()) == Some("generic-id")));
        reconciler.stop();
        let newer = Arc::new(Transport::default());
        let restarted = attach(&fx, "room", &newer, one_chunk).await;
        assert!(newer.bodies().await.is_empty());
        restarted.stop();

        let mut future = SessionEntry::new_bridge_event(
            "default",
            BridgeEventRole::Outbound,
            "future effect",
            route("future-id"),
        );
        future.content = r#"{"version":9,"role":"outbound","body":"future effect"}"#.into();
        let future_id = session.add_entry(future).await.unwrap();
        let future_snapshot = fx.session_db.snapshot().await.unwrap();
        let future_wire = Arc::new(Transport::default());
        let holding = attach(&fx, "room", &future_wire, one_chunk).await;
        assert!(future_wire.bodies().await.is_empty());
        let progress = fx.store.load(holding.binding()).await.unwrap().unwrap();
        assert_ne!(
            progress.delivered_through,
            Some(future_snapshot),
            "an unsupported addressed event must remain outside the delivered snapshot"
        );
        assert!(
            !progress.entries.contains_key(future_id.as_str()),
            "an unsupported addressed event must not be marked delivered"
        );
        holding.stop();
    }

    #[tokio::test]
    async fn scoped_registration_outlives_caller_and_drains_acknowledged_progress() {
        let fx = fixture().await;
        let id = write(&fx.session_db, "default", "first|tail").await;
        let binding = binding("room", &fx.session_db);
        let (fence, scope) = OutboundScope::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let registration = DeliveryReconciler::attach_scoped(
            scope.clone(),
            fx.session_db.clone(),
            fx.store.clone(),
            binding.clone(),
            fx.agents.clone(),
            "default".into(),
            pipe_chunks,
            {
                let (started, release) = (started.clone(), release.clone());
                move |chunk| {
                    let (started, release, fence) =
                        (started.clone(), release.clone(), fence.clone());
                    Box::pin(async move {
                        assert_eq!(chunk.body, "first");
                        started.notify_one();
                        release.notified().await;
                        // Shutdown races the successful return, not the send.
                        fence.send_replace(true);
                        Ok(())
                    })
                }
            },
        );
        let deadline = Duration::from_secs(5);
        {
            let caller = scope.register(registration);
            tokio::pin!(caller);
            tokio::select! {
                _ = &mut caller => panic!("registration ended before acknowledgement"),
                result = tokio::time::timeout(deadline, started.notified()) => result.unwrap(),
            }
        } // The transport drops its registration future while the send is pending.
        release.notify_one();
        tokio::time::timeout(deadline, scope.stopped())
            .await
            .unwrap();
        tokio::time::timeout(deadline, scope.drain()).await.unwrap();
        let progress = fx.store.load(&binding).await.unwrap().unwrap();
        assert_eq!(
            progress.entries.get(id.as_str()),
            Some(&DeliveryMark::Chunks(1))
        );
        assert!(scope.register(async { Ok(()) }).await.is_err());
    }

    #[tokio::test]
    async fn scoped_shutdown_cancels_blocked_callback_and_retry() {
        let fx = fixture().await;
        write(&fx.session_db, "default", "pending").await;
        let (fence, scope) = OutboundScope::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let reconciler = DeliveryReconciler::attach_inner(
            Some(scope.clone()),
            fx.session_db.clone(),
            fx.store.clone(),
            binding("room", &fx.session_db),
            fx.agents.clone(),
            "default".into(),
            one_chunk,
            {
                let (started, attempts) = (started.clone(), attempts.clone());
                move |_| {
                    let (started, attempts) = (started.clone(), attempts.clone());
                    Box::pin(async move {
                        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                            anyhow::bail!("offline");
                        }
                        started.notify_one();
                        std::future::pending().await
                    })
                }
            },
            |_| Duration::from_secs(300),
        )
        .await
        .unwrap();
        assert!(reconciler.state.lock().await.retry_scheduled);
        write(&fx.session_db, "user", "wake subscription").await;
        let deadline = Duration::from_secs(5);
        tokio::time::timeout(deadline, started.notified())
            .await
            .unwrap();
        fence.send_replace(true);
        tokio::time::timeout(deadline, scope.drain()).await.unwrap();
        write(&fx.session_db, "default", "late").await;
        reconciler.run_pass().await;
        let weak = Arc::downgrade(&reconciler);
        drop(reconciler);
        wait_until("retry releases reconciler", async || {
            weak.upgrade().is_none()
        })
        .await;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stopped_reconciler_cannot_be_revived_by_writes_or_manual_passes() {
        let fx = fixture().await;
        let wire = Arc::new(Transport::default());
        let reconciler = attach(&fx, "room", &wire, one_chunk).await;
        reconciler.stop();
        write(&fx.session_db, "default", "after stop").await;
        reconciler.run_pass().await;
        assert_eq!(wire.attempts.load(Ordering::SeqCst), 0);
        let replacement = attach(&fx, "room", &wire, one_chunk).await;
        assert_eq!(wire.bodies().await, ["after stop"]);
        replacement.stop();
    }

    #[tokio::test]
    async fn shutdown_cancels_an_active_send_and_ignores_later_writes() {
        let fx = fixture().await;
        let started = Arc::new(tokio::sync::Notify::new());
        let sends = Arc::new(AtomicUsize::new(0));
        let transport = Arc::new(());
        let retained = transport.clone();
        let wake = started.clone();
        let count = sends.clone();
        let reconciler = DeliveryReconciler::attach(
            fx.session_db.clone(),
            fx.store.clone(),
            binding("room", &fx.session_db),
            fx.agents.clone(),
            "default".into(),
            one_chunk,
            move |_| {
                let retained = retained.clone();
                let wake = wake.clone();
                let count = count.clone();
                Box::pin(async move {
                    let _transport = retained;
                    count.fetch_add(1, Ordering::SeqCst);
                    wake.notify_one();
                    std::future::pending().await
                })
            },
        )
        .await
        .unwrap();
        let db = fx.session_db.clone();
        let writer = tokio::spawn(async move { write(&db, "default", "blocked").await });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        assert_eq!(
            Arc::strong_count(&transport),
            3,
            "active send holds the transport"
        );
        tokio::time::timeout(Duration::from_secs(5), reconciler.shutdown())
            .await
            .unwrap();
        assert_eq!(
            Arc::strong_count(&transport),
            2,
            "shutdown awaits the cancelled send's drop"
        );
        writer.await.unwrap();
        write(&fx.session_db, "default", "after shutdown").await;
        reconciler.run_pass().await;
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert_eq!(
            fx.store.load(reconciler.binding()).await.unwrap().unwrap(),
            DeliveryProgress::default(),
            "a cancelled send must not be acknowledged"
        );
    }

    #[tokio::test]
    async fn a_response_committed_while_offline_delivers_on_reattach() {
        let fx = fixture().await;
        write(&fx.session_db, "user", "hello").await;

        // Establish acknowledged progress before the frontend goes offline.
        let transport = Arc::new(Transport::default());
        let reconciler = attach(&fx, "room", &transport, one_chunk).await;
        assert!(transport.bodies().await.is_empty());
        reconciler.stop();
        drop(reconciler);

        // The executor answers while this frontend is gone.
        write(&fx.session_db, "default", "answered offline").await;
        write(&fx.session_db, "user", "still there?").await;

        // Reattach: persisted progress says the answer is undelivered.
        let transport = Arc::new(Transport::default());
        let reconciler = attach(&fx, "room", &transport, one_chunk).await;
        assert_eq!(transport.bodies().await, vec!["answered offline"]);

        // Nothing repeats on a further pass, and later writes still deliver.
        reconciler.run_pass().await;
        assert_eq!(transport.bodies().await, vec!["answered offline"]);
        write(&fx.session_db, "default", "and again").await;
        wait_until("second delivery", async || {
            transport.bodies().await.len() == 2
        })
        .await;
        assert_eq!(
            transport.bodies().await,
            vec!["answered offline", "and again"]
        );
        reconciler.stop();
    }

    #[tokio::test]
    async fn non_matrix_bridge_skips_final_already_addressed_to_matrix() {
        let fx = fixture().await;
        write(&fx.session_db, "default", "local reply").await;
        let mut session = Session::new(
            ConversationId(fx.session_db.root_id().to_string()),
            fx.session_db.clone(),
        )
        .await;
        session
            .add_entry(SessionEntry {
                sender: "default".into(),
                content: "Matrix room reply".into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: Some(EntryRouting {
                    outbound_id: Some("room-send-id".into()),
                    ..Default::default()
                }),
            })
            .await
            .unwrap();
        let transport = Arc::new(Transport::default());
        let reconciler = attach(&fx, "other-transport-room", &transport, one_chunk).await;
        assert_eq!(transport.bodies().await, vec!["local reply"]);
        reconciler.stop();
    }
    #[tokio::test]
    async fn a_missing_progress_record_never_discards_existing_responses() {
        let fx = fixture().await;
        write(&fx.session_db, "user", "hello").await;
        write(
            &fx.session_db,
            "default",
            "possibly committed while offline",
        )
        .await;

        let transport = Arc::new(Transport::default());
        let reconciler = attach(&fx, "room", &transport, one_chunk).await;

        assert_eq!(
            transport.bodies().await,
            vec!["possibly committed while offline"]
        );
        reconciler.stop();
    }

    #[tokio::test]
    async fn a_failed_send_retries_on_the_timer_without_a_database_write() {
        let fx = fixture().await;
        let transport = Arc::new(Transport::default());
        let reconciler = attach(&fx, "room", &transport, one_chunk).await;
        transport.fail.lock().await.insert("blocked".into());
        write(&fx.session_db, "default", "blocked").await;
        wait_until("first failed attempt", async || {
            transport.attempts.load(Ordering::SeqCst) >= 1
        })
        .await;
        assert!(transport.bodies().await.is_empty());
        let progress = fx.store.load(reconciler.binding()).await.unwrap().unwrap();
        assert!(progress.entries.is_empty(), "a failed send is never marked");

        // No further session write: the durable retry alone must deliver.
        transport.fail.lock().await.clear();
        wait_until("timer retry", async || !transport.bodies().await.is_empty()).await;
        assert_eq!(transport.bodies().await, vec!["blocked"]);
        assert!(transport.attempts.load(Ordering::SeqCst) >= 2);
        reconciler.stop();
    }

    #[tokio::test]
    async fn a_partial_chunk_prefix_survives_restart() {
        let fx = fixture().await;
        let transport = Arc::new(Transport::default());
        transport.fail.lock().await.insert("second".into());
        let reconciler = attach(&fx, "room", &transport, pipe_chunks).await;
        let id = write(&fx.session_db, "default", "first|second|third").await;
        wait_until("first chunk", async || !transport.bodies().await.is_empty()).await;
        // Let the failing second chunk settle before inspecting the record.
        wait_until("second chunk attempted", async || {
            transport.attempts.load(Ordering::SeqCst) >= 2
        })
        .await;
        assert_eq!(transport.bodies().await, vec!["first"]);
        let progress = fx.store.load(reconciler.binding()).await.unwrap().unwrap();
        assert_eq!(
            progress.entries.get(id.as_str()),
            Some(&DeliveryMark::Chunks(1))
        );
        let first_key = transport.sent.lock().await[0].idempotency_key.clone();
        reconciler.stop();
        drop(reconciler);

        // A fresh process resumes at the failed chunk, never the prefix.
        let transport = Arc::new(Transport::default());
        let reconciler = attach(&fx, "room", &transport, pipe_chunks).await;
        assert_eq!(transport.bodies().await, vec!["second", "third"]);
        let progress = fx.store.load(reconciler.binding()).await.unwrap().unwrap();
        assert!(
            progress.entries.is_empty(),
            "a converged pass folds marks into the snapshot"
        );
        assert!(progress.delivered_through.is_some());
        assert_ne!(
            transport.sent.lock().await[0].idempotency_key,
            first_key,
            "each chunk carries its own key"
        );
        reconciler.stop();
    }

    #[tokio::test]
    async fn a_crash_between_send_and_acknowledgement_repeats_with_the_same_key() {
        let fx = fixture().await;
        let transport = Arc::new(Transport::default());
        let reconciler = attach(&fx, "room", &transport, one_chunk).await;
        let before = fx.store.load(reconciler.binding()).await.unwrap().unwrap();
        write(&fx.session_db, "default", "sent then crashed").await;
        wait_until("send", async || !transport.bodies().await.is_empty()).await;
        let first_key = transport.sent.lock().await[0].idempotency_key.clone();
        reconciler.stop();
        drop(reconciler);

        // Simulate the crash window: the transport saw the chunk, but the
        // acknowledgement never reached the record.
        fx.store
            .save(&binding("room", &fx.session_db), &before)
            .await
            .unwrap();

        let reconciler = attach(&fx, "room", &transport, one_chunk).await;
        let keys: Vec<String> = transport
            .sent
            .lock()
            .await
            .iter()
            .map(|c| c.idempotency_key.clone())
            .collect();
        assert_eq!(
            keys,
            vec![first_key.clone(), first_key],
            "the repeat is the documented duplicate window and carries the same key for the transport to collapse"
        );
        reconciler.stop();
    }

    #[tokio::test]
    async fn frontends_sharing_a_login_keep_independent_progress() {
        let fx = fixture().await;
        let matrix = Arc::new(Transport::default());
        let discord = Arc::new(Transport::default());
        let matrix_side = attach(&fx, "matrix-room", &matrix, one_chunk).await;
        let discord_side = attach(&fx, "discord-channel", &discord, one_chunk).await;
        discord.fail.lock().await.insert("fan out".into());

        write(&fx.session_db, "default", "fan out").await;
        wait_until("matrix delivery", async || {
            !matrix.bodies().await.is_empty()
        })
        .await;
        wait_until("discord attempt", async || {
            discord.attempts.load(Ordering::SeqCst) >= 1
        })
        .await;
        assert_eq!(matrix.bodies().await, vec!["fan out"]);
        assert!(discord.bodies().await.is_empty());

        let matrix_progress = fx.store.load(matrix_side.binding()).await.unwrap().unwrap();
        let discord_progress = fx
            .store
            .load(discord_side.binding())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(matrix_progress, discord_progress);
        assert!(discord_progress.entries.is_empty());

        // The Discord side recovers on its own once its transport does.
        discord_side.stop();
        discord.fail.lock().await.clear();
        drop(discord_side);
        let discord_side = attach(&fx, "discord-channel", &discord, one_chunk).await;
        assert_eq!(discord.bodies().await, vec!["fan out"]);
        assert_eq!(matrix.bodies().await, vec!["fan out"]);
        matrix_side.stop();
        discord_side.stop();
    }

    #[tokio::test]
    async fn guest_agents_are_prefixed_and_humans_are_never_echoed() {
        let fx = fixture().await;
        let transport = Arc::new(Transport::default());
        let reconciler = attach(&fx, "room", &transport, one_chunk).await;
        write(&fx.session_db, "user", "question").await;
        write(&fx.session_db, "default", "answer").await;
        wait_until("delivery", async || transport.bodies().await.len() == 1).await;
        assert_eq!(transport.bodies().await, vec!["answer"]);
        reconciler.stop();
    }

    #[test]
    fn idempotency_keys_are_stable_and_transport_safe() {
        let binding = DeliveryBinding::new("matrix", "@chaz:example", "!room:example", "sha256:x");
        let key = binding.idempotency_key("row-1", 0);
        assert_eq!(key, binding.idempotency_key("row-1", 0));
        assert_ne!(key, binding.idempotency_key("row-1", 1));
        assert_ne!(key, binding.idempotency_key("row-2", 0));
        assert_ne!(
            key,
            DeliveryBinding::new("discord", "@chaz:example", "!room:example", "sha256:x")
                .idempotency_key("row-1", 0)
        );
        assert_eq!(key.len(), IDEMPOTENCY_KEY_LEN);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn durable_retry_is_bounded() {
        assert_eq!(durable_retry_delay(0), Duration::from_secs(1));
        assert_eq!(durable_retry_delay(3), Duration::from_secs(8));
        assert_eq!(durable_retry_delay(40), DURABLE_RETRY_MAX);
    }

    #[test]
    fn progress_round_trips_through_json() {
        let progress = DeliveryProgress {
            delivered_through: Some(Snapshot::EMPTY),
            entries: BTreeMap::from([
                ("a".to_string(), DeliveryMark::Chunks(2)),
                ("b".to_string(), DeliveryMark::Complete),
            ]),
        };
        let raw = serde_json::to_string(&progress).unwrap();
        assert_eq!(
            serde_json::from_str::<DeliveryProgress>(&raw).unwrap(),
            progress
        );
    }
}
